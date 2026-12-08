//! Pure inverted SDO server codec, streaming upload, and deferred SDO state machine
//! (RFC §7.1, §7.3, §7.4, §8).
//!
//! `SdoServer` has no knowledge of `ObjectDictionary`, `NmtState`, or `CobIdPlan`.
//! It parses CiA 301 SDO frames, manages one transfer buffer (`DL_BUF = 889` bytes,
//! shared between buffered downloads and `Snapshot` uploads), streams `Const`/`Versioned`/
//! `External` uploads chunk-by-chunk with version-mismatch protection, and implements
//! the orthogonal §8.3 deferred-operation and reply-slot state machine.

use crate::hooks::{AbortReason, ObjectId, SdoCh};
use crate::od::Chunk;
use crate::sdo::protocol::*;

/// SDO server inactivity timeout for active segmented/block transfers, in microseconds.
pub(crate) const SDO_TIMEOUT_US: u64 = 5_000_000;

/// Maximum block size (segments per sub-block). CiA 301 max is 127.
const MAX_BLKSIZE: u8 = 127;

/// Download / snapshot buffer size in bytes (127 * 7 = 889).
pub const DL_BUF: usize = 889;

const CCS_DOWNLOAD_SEGMENT: u8 = Ccs::DownloadSegment as u8;
const CCS_INITIATE_DOWNLOAD: u8 = Ccs::InitiateDownload as u8;
const CCS_INITIATE_UPLOAD: u8 = Ccs::InitiateUpload as u8;
const CCS_UPLOAD_SEGMENT: u8 = Ccs::UploadSegment as u8;
const CCS_ABORT: u8 = Ccs::AbortTransfer as u8;
const CCS_BLOCK_UPLOAD: u8 = Ccs::BlockUpload as u8;
const CCS_BLOCK_DOWNLOAD: u8 = Ccs::BlockDownload as u8;

const SCS_UPLOAD_SEGMENT: u8 = Scs::UploadSegmentResponse as u8;
const SCS_DOWNLOAD_SEGMENT: u8 = Scs::DownloadSegmentResponse as u8;
const SCS_INITIATE_UPLOAD: u8 = Scs::InitiateUploadResponse as u8;
const SCS_INITIATE_DOWNLOAD: u8 = Scs::InitiateDownloadResponse as u8;
const SCS_BLOCK_DOWNLOAD: u8 = 5;
const SCS_BLOCK_UPLOAD: u8 = 6;

/// Chunk-shaped SDO access yielded by [`SdoServer`] to its host (RFC §7.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SdoAccess<'a> {
    Read { index: u16, sub: u8, offset: u32 },
    WriteBegin { index: u16, sub: u8, total: Option<u32> },
    WriteData { offset: u32, data: &'a [u8] },
    WriteEnd { crc_ok: bool },
    WriteAbort,
}

/// Kind of deferred SDO operation (RFC §8.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeferredKind {
    /// SDO download (write) to an application object.
    Write,
    /// SDO upload (read) from an application object.
    Read,
    /// Deferred `NodeHooks::external_end` for an external object write (RFC §7.4).
    ExternalWriteEnd,
}

/// Request metadata carried inside a [`ClaimedSdo`] handle (RFC §8.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeferredReq {
    pub obj: ObjectId,
    pub kind: DeferredKind,
    /// Inline download bytes when `len <= 4` (for expedited writes).
    pub inline_data: [u8; 4],
    /// Total download length in bytes (`0` for reads).
    pub len: usize,
}

/// Returned when a [`ClaimedSdo`] handle is used after its generation was invalidated
/// (e.g., by a node reset) (RFC §8.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stale;

/// Proof that a worker has claimed a deferred SDO operation on a channel (RFC §8.2).
///
/// `!Clone` and `#[must_use]`: only a `ClaimedSdo` can call `complete_sdo` or `release`.
#[must_use = "a ClaimedSdo must be finished with Node::complete_sdo or Node::release"]
#[derive(Debug, PartialEq, Eq)]
pub struct ClaimedSdo {
    pub(crate) ch: SdoCh,
    pub(crate) generation: u32,
    pub(crate) req: DeferredReq,
}

impl ClaimedSdo {
    /// Channel this deferred operation belongs to.
    pub fn channel(&self) -> SdoCh {
        self.ch
    }

    /// The bound request metadata.
    pub fn request(&self) -> &DeferredReq {
        &self.req
    }
}

/// Orthogonal operation state of an SDO server channel (RFC §8.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SdoOpState {
    Idle,
    Active,
    Unclaimed,
    Claimed,
    ResponseReady,
    Draining,
}

/// Result of resolving an [`SdoAccess::Read`] chunk on the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SdoReadOutcome {
    /// Chunk read into `buf[..chunk.len]`.
    Chunk {
        chunk: Chunk,
        /// If true, subsequent chunks must match `chunk.version` (else abort `0x0800_0020`).
        check_version: bool,
        /// If true, snapshot the entire object into `SdoServer::buf` at initiate.
        snapshot: bool,
        /// If true, this is a <= 4-byte stack value read once at initiate (even for block upload).
        stack_inline: bool,
    },
    /// Reject the upload with this abort code.
    Abort(SdoAbort),
    /// Defer the upload to an asynchronous worker (RFC §8).
    Defer,
}

/// Result of resolving [`SdoAccess::WriteBegin`] / [`SdoAccess::WriteEnd`] on the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SdoWriteOutcome {
    /// Accepted / committed.
    Ok,
    /// Reject with this abort code.
    Abort(SdoAbort),
    /// Defer completion to an asynchronous worker (RFC §7.4, §8).
    Defer {
        /// True when deferred from `external_end` (external write transaction is open).
        external_tx_open: bool,
    },
}

/// Host adapter invoked by [`SdoServer`] to resolve [`SdoAccess`] operations (RFC §7.1).
pub trait SdoHost {
    /// Compile-time hint: whether this host can ever request `Snapshot` uploads.
    const SUPPORTS_SNAPSHOT: bool = true;

    /// Resolve a read at `offset` into `buf`. `is_initiate` is true on the initial
    /// upload request (when `on_sdo_read` runs and `Defer` is permitted).
    fn on_read(
        &mut self,
        index: u16,
        sub: u8,
        offset: u32,
        is_initiate: bool,
        buf: &mut [u8],
    ) -> SdoReadOutcome;

    /// Validate a download initiate (`WriteBegin`).
    fn on_write_begin(
        &mut self,
        index: u16,
        sub: u8,
        total: Option<u32>,
    ) -> SdoWriteOutcome;

    /// Commit (or defer) a completed buffered download (`WriteData` + `WriteEnd`).
    /// `size_indicated` is `false` only for expedited downloads where the client omitted
    /// the size bit (`e=1, s=0`), in which case a fixed-size object uses its declared size.
    fn on_write_end(
        &mut self,
        index: u16,
        sub: u8,
        data: &[u8],
        size_indicated: bool,
        crc_ok: bool,
    ) -> SdoWriteOutcome;

    /// Deliver an abort notification for an open external write transaction (RFC §7.4).
    fn on_external_abort(&mut self, obj: ObjectId, reason: AbortReason);
}

#[derive(Clone, Copy)]
enum UploadKind {
    Normal,
    Block { blksize: u8, crc_supported: bool },
}

#[derive(Clone, Copy)]
struct SegUploadState {
    index: u16,
    subindex: u8,
    toggle: bool,
    offset: u32,
    total_len: Option<u32>,
    version: u32,
    check_version: bool,
    snapshot: bool,
    snapshot_len: usize,
    last_activity_us: u64,
}

#[derive(Clone, Copy)]
struct SegDownloadState {
    index: u16,
    subindex: u8,
    toggle: bool,
    offset: usize,
    total_len: usize,
    size_indicated: bool,
    last_activity_us: u64,
}

#[derive(Clone, Copy)]
struct BlockUploadState {
    index: u16,
    subindex: u8,
    total_len: u32,
    offset: u32,
    subblock_start_offset: u32,
    version: u32,
    check_version: bool,
    snapshot: bool,
    stack_inline: bool,
    inline_data: [u8; 4],
    blksize: u8,
    seqno: u8,
    last_seqno: u8,
    crc: u16,
    crc_at_subblock_start: u16,
    /// Prepared segment awaiting TX admission so a refused offer never re-calls `external_read`.
    cached_seg: Option<[u8; 8]>,
    last_activity_us: u64,
}

#[derive(Clone, Copy)]
struct BlockDownloadState {
    index: u16,
    subindex: u8,
    offset: usize,
    total_len: usize,
    size_indicated: bool,
    blksize: u8,
    seqno: u8,
    awaiting_end: bool,
    crc_enabled: bool,
    last_activity_us: u64,
}

#[derive(Clone, Copy)]
enum ActiveTransfer {
    SegUpload(SegUploadState),
    SegDownload(SegDownloadState),
    BlockUpload(BlockUploadState),
    BlockDownload(BlockDownloadState),
}

impl ActiveTransfer {
    fn last_activity_us(&self) -> u64 {
        match self {
            Self::SegUpload(s) => s.last_activity_us,
            Self::SegDownload(s) => s.last_activity_us,
            Self::BlockUpload(s) => s.last_activity_us,
            Self::BlockDownload(s) => s.last_activity_us,
        }
    }

    fn set_last_activity_us(&mut self, now_us: u64) {
        match self {
            Self::SegUpload(s) => s.last_activity_us = now_us,
            Self::SegDownload(s) => s.last_activity_us = now_us,
            Self::BlockUpload(s) => s.last_activity_us = now_us,
            Self::BlockDownload(s) => s.last_activity_us = now_us,
        }
    }

    fn index_sub(&self) -> (u16, u8) {
        match self {
            Self::SegUpload(s) => (s.index, s.subindex),
            Self::SegDownload(s) => (s.index, s.subindex),
            Self::BlockUpload(s) => (s.index, s.subindex),
            Self::BlockDownload(s) => (s.index, s.subindex),
        }
    }
}

#[derive(Clone, Copy)]
struct DeferredState {
    req: DeferredReq,
    /// Stored initiate frame for byte-identical retry coalescing (expedited download or any upload).
    coalesce_req: Option<[u8; 8]>,
    /// Reply frame to send on `complete_sdo(Ok(()))` for deferred downloads.
    download_ok_reply: [u8; 8],
    /// Upload initiate parameters for deferred reads.
    upload_kind: UploadKind,
    /// True if an external write transaction is currently open and owes an `external_abort` on cancel/reject.
    external_tx_open: bool,
}

/// Pure inverted SDO server state machine (RFC §7.1, §7.3, §7.4, §8).
pub struct SdoServer {
    op: SdoOpState,
    transfer: Option<ActiveTransfer>,
    deferred: Option<DeferredState>,
    /// Orthogonal reply slot (at most one frame awaiting TX admission, RFC §8.3).
    reply_slot: Option<[u8; 8]>,
    /// Timestamp when `reply_slot` was populated (for expiry of stale unaccepted replies).
    reply_since_us: u64,
    /// True if `reply_slot` holds an inactivity-timeout abort (replaceable by a fresh initiate, K49).
    reply_is_timeout: bool,
    /// Shared buffer for buffered downloads and `Snapshot` uploads.
    buf: [u8; DL_BUF],
    /// Monotonic generation bumped on reset; invalidates stale `ClaimedSdo` handles.
    generation: u32,
    /// Sticky flags for deferred-op notifications (RFC §8.2, §8.3).
    sticky_retried: bool,
    sticky_cancelled: bool,
    /// External abort queued by hook-free `complete_sdo(Err)` / `release` (RFC §7.4).
    pending_external_abort: Option<(ObjectId, AbortReason)>,
    /// Legacy compatibility signal for standalone tests (`take_committed_write`).
    pub(crate) committed_write: Option<(u16, u8)>,
}

impl SdoServer {
    pub const fn new() -> Self {
        Self {
            op: SdoOpState::Idle,
            transfer: None,
            deferred: None,
            reply_slot: None,
            reply_since_us: 0,
            reply_is_timeout: false,
            buf: [0u8; DL_BUF],
            generation: 0,
            sticky_retried: false,
            sticky_cancelled: false,
            pending_external_abort: None,
            committed_write: None,
        }
    }

    /// Current orthogonal operation state (RFC §8.3).
    pub const fn op_state(&self) -> SdoOpState {
        self.op
    }

    /// Inspect the pending reply slot without consuming it.
    pub const fn peek_reply(&self) -> Option<&[u8; 8]> {
        self.reply_slot.as_ref()
    }

    /// True if a block upload transfer is currently active.
    pub const fn is_block_upload_active(&self) -> bool {
        matches!(self.transfer, Some(ActiveTransfer::BlockUpload(_)))
    }

    /// Consume the reply slot after transport admission, advancing `ResponseReady`
    /// to `Idle` or `Active` (for deferred segmented/block upload initiates, RFC §8.3).
    #[inline(never)]
    pub fn mark_reply_admitted(&mut self, now_us: u64) {
        self.reply_slot = None;
        if self.op == SdoOpState::ResponseReady {
            self.deferred = None;
            if let Some(xfer) = self.transfer.as_mut() {
                xfer.set_last_activity_us(now_us);
                self.op = SdoOpState::Active;
            } else {
                self.op = SdoOpState::Idle;
            }
        }
    }

    /// Take and clear the reply slot immediately (for synchronous/legacy callers).
    pub fn take_reply(&mut self) -> Option<[u8; 8]> {
        let frame = self.reply_slot?;
        self.mark_reply_admitted(0);
        Some(frame)
    }

    /// Take any queued external abort (from hook-free `complete_sdo(Err)` or `release`)
    /// so the caller can deliver it to `NodeHooks::external_abort` (RFC §7.4).
    pub fn take_pending_external_abort(&mut self) -> Option<(ObjectId, AbortReason)> {
        self.pending_external_abort.take()
    }

    /// True if a deferred operation is waiting to be claimed via `take_deferred`.
    pub const fn has_unclaimed_deferred(&self) -> bool {
        matches!(self.op, SdoOpState::Unclaimed)
    }

    /// Take and clear sticky `retried` flag (RFC §8.3).
    pub fn take_sticky_retried(&mut self) -> bool {
        let v = self.sticky_retried;
        self.sticky_retried = false;
        v
    }

    /// Take and clear sticky `cancelled` flag (RFC §8.2, §8.3).
    pub fn take_sticky_cancelled(&mut self) -> bool {
        let v = self.sticky_cancelled;
        self.sticky_cancelled = false;
        v
    }

    /// Claim an `Unclaimed` deferred operation on `ch` (RFC §8.2).
    pub fn take_deferred(&mut self, ch: SdoCh) -> Option<ClaimedSdo> {
        if self.op != SdoOpState::Unclaimed {
            return None;
        }
        let def = self.deferred.as_ref()?;
        self.op = SdoOpState::Claimed;
        Some(ClaimedSdo {
            ch,
            generation: self.generation,
            req: def.req,
        })
    }

    /// Access buffered download bytes for a claimed deferred write (RFC §8.2).
    pub fn claimed_data(&self, claimed: &ClaimedSdo) -> Result<&[u8], Stale> {
        if claimed.generation != self.generation
            || !matches!(self.op, SdoOpState::Claimed | SdoOpState::Draining)
        {
            return Err(Stale);
        }
        let len = claimed.req.len.min(DL_BUF);
        Ok(&self.buf[..len])
    }

    /// True if `claimed` has been cancelled (`Draining`) or invalidated by reset (RFC §8.2).
    pub fn is_cancelled(&self, claimed: &ClaimedSdo) -> bool {
        claimed.generation != self.generation || self.op == SdoOpState::Draining
    }

    /// Complete a claimed deferred operation (RFC §8.2, §8.3).
    ///
    /// For deferred reads (`Ok(())`), `read_fn` is called to read the freshly-prepared
    /// object from the OD (recording its version at completion time).
    pub fn complete_deferred<F>(
        &mut self,
        claimed: ClaimedSdo,
        result: Result<(), SdoAbort>,
        now_us: u64,
        mut read_fn: F,
    ) -> Result<(), Stale>
    where
        F: FnMut(u16, u8, &mut [u8]) -> SdoReadOutcome,
    {
        if claimed.generation != self.generation {
            return Err(Stale);
        }
        match self.op {
            SdoOpState::Draining => {
                // Result dropped; reply_slot preserved (Invariant 9, RFC §8.3)!
                self.op = SdoOpState::Idle;
                self.deferred = None;
                Ok(())
            }
            SdoOpState::Claimed => {
                let mut def = match self.deferred.take() {
                    Some(d) => d,
                    None => {
                        self.op = SdoOpState::Idle;
                        return Err(Stale);
                    }
                };
                match (def.req.kind, result) {
                    (DeferredKind::Write | DeferredKind::ExternalWriteEnd, Ok(())) => {
                        // Committed (irrevocable for external write end).
                        def.external_tx_open = false;
                        self.reply_slot = Some(def.download_ok_reply);
                        self.deferred = Some(def);
                        self.op = SdoOpState::ResponseReady;
                        Ok(())
                    }
                    (DeferredKind::Write | DeferredKind::ExternalWriteEnd, Err(abort)) => {
                        if def.external_tx_open {
                            self.pending_external_abort =
                                Some((def.req.obj, AbortReason::Rejected));
                            def.external_tx_open = false;
                        }
                        self.reply_slot = Some(encode_sdo_abort(def.req.obj.index, def.req.obj.sub, abort));
                        self.deferred = Some(def);
                        self.op = SdoOpState::ResponseReady;
                        Ok(())
                    }
                    (DeferredKind::Read, Err(abort)) => {
                        self.reply_slot = Some(encode_sdo_abort(def.req.obj.index, def.req.obj.sub, abort));
                        self.deferred = Some(def);
                        self.op = SdoOpState::ResponseReady;
                        Ok(())
                    }
                    (DeferredKind::Read, Ok(())) => {
                        let idx = def.req.obj.index;
                        let sub = def.req.obj.sub;
                        let mut scratch = [0u8; 8];
                        let outcome = read_fn(idx, sub, &mut scratch);
                        match outcome {
                            SdoReadOutcome::Abort(abort) => {
                                self.reply_slot = Some(encode_sdo_abort(idx, sub, abort));
                                self.deferred = Some(def);
                                self.op = SdoOpState::ResponseReady;
                            }
                            SdoReadOutcome::Defer => {
                                // Cannot re-defer inside complete_sdo; report general error.
                                self.reply_slot = Some(encode_abort(
                                    idx,
                                    sub,
                                    AbortCode::DataTransferError,
                                ));
                                self.deferred = Some(def);
                                self.op = SdoOpState::ResponseReady;
                            }
                            SdoReadOutcome::Chunk {
                                chunk,
                                check_version,
                                snapshot,
                                stack_inline,
                            } => {
                                let mut snap_host = FnReadHost(&mut read_fn);
                                let (reply, pending_xfer) = self.build_upload_initiate_reply(
                                    idx,
                                    sub,
                                    def.upload_kind,
                                    &scratch[..chunk.len.min(8)],
                                    chunk,
                                    check_version,
                                    snapshot,
                                    stack_inline,
                                    now_us,
                                    Some(&mut snap_host),
                                );
                                self.transfer = pending_xfer;
                                self.reply_slot = Some(reply);
                                self.deferred = Some(def);
                                self.op = SdoOpState::ResponseReady;
                            }
                        }
                        Ok(())
                    }
                }
            }
            _ => Err(Stale),
        }
    }

    /// Release a claimed deferred operation without completing it (aborts `0x0800_0020`, RFC §8.2, §8.3).
    pub fn release_deferred(&mut self, claimed: ClaimedSdo) -> Result<(), Stale> {
        if claimed.generation != self.generation {
            return Err(Stale);
        }
        match self.op {
            SdoOpState::Draining => {
                // Result dropped; reply_slot preserved (Invariant 9).
                self.op = SdoOpState::Idle;
                self.deferred = None;
                Ok(())
            }
            SdoOpState::Claimed => {
                let mut def = match self.deferred.take() {
                    Some(d) => d,
                    None => {
                        self.op = SdoOpState::Idle;
                        return Err(Stale);
                    }
                };
                if def.external_tx_open {
                    self.pending_external_abort = Some((def.req.obj, AbortReason::Rejected));
                    def.external_tx_open = false;
                }
                self.reply_slot = Some(encode_abort(
                    def.req.obj.index,
                    def.req.obj.sub,
                    AbortCode::DataTransferError,
                ));
                self.deferred = Some(def);
                self.op = SdoOpState::ResponseReady;
                Ok(())
            }
            _ => Err(Stale),
        }
    }

    fn cancel_op(&mut self, reason: AbortReason, mut on_ext_abort: impl FnMut(ObjectId, AbortReason)) {
        self.reply_slot = None;
        self.transfer = None;
        match self.op {
            SdoOpState::Idle | SdoOpState::Active | SdoOpState::ResponseReady => {
                self.deferred = None;
                self.op = SdoOpState::Idle;
            }
            SdoOpState::Unclaimed => {
                if let Some(def) = self.deferred.take() {
                    if def.external_tx_open {
                        on_ext_abort(def.req.obj, reason);
                    }
                }
                self.sticky_cancelled = true;
                self.op = SdoOpState::Idle;
            }
            SdoOpState::Claimed => {
                if let Some(def) = self.deferred.as_mut() {
                    if def.external_tx_open {
                        let obj = def.req.obj;
                        def.external_tx_open = false;
                        on_ext_abort(obj, reason);
                    }
                }
                self.sticky_cancelled = true;
                self.op = SdoOpState::Draining;
            }
            SdoOpState::Draining => {}
        }
    }

    /// Apply NMT Stop rows (RFC §8.3). Clears `reply_slot` unconditionally; delivers
    /// `external_abort(NmtStop)` if an external write transaction was open.
    pub fn on_nmt_stop(&mut self, on_ext_abort: impl FnMut(ObjectId, AbortReason)) {
        self.cancel_op(AbortReason::NmtStop, on_ext_abort);
    }

    /// Apply node reset (`apply_reset`, RFC §7.4, §8.3).
    ///
    /// Invalidates all existing `ClaimedSdo` handles by bumping `generation`, clears
    /// all state and reply slots, and delivers at most one `external_abort(Reset)`.
    pub fn on_reset(&mut self, mut on_ext_abort: impl FnMut(ObjectId, AbortReason)) {
        // If a queued Rejected abort is still pending, Reset supersedes it (RFC §7.4).
        if let Some((obj, _)) = self.pending_external_abort.take() {
            on_ext_abort(obj, AbortReason::Reset);
        } else if let Some(def) = self.deferred.as_ref() {
            if def.external_tx_open {
                on_ext_abort(def.req.obj, AbortReason::Reset);
            }
        }
        self.generation = self.generation.wrapping_add(1);
        self.op = SdoOpState::Idle;
        self.transfer = None;
        self.deferred = None;
        self.reply_slot = None;
        self.sticky_cancelled = false;
        self.sticky_retried = false;
        self.committed_write = None;
    }

    /// Abort any active transfer (legacy convenience).
    pub fn abort_transfer(&mut self) {
        self.transfer = None;
        if self.op == SdoOpState::Active {
            self.op = SdoOpState::Idle;
        }
    }

    /// Legacy compatibility signal for standalone tests.
    pub fn take_committed_write(&mut self) -> Option<(u16, u8)> {
        self.committed_write.take()
    }

    /// Check inactivity timeout (suspended while `Unclaimed`, `Claimed`, or `Draining`, RFC §8.3).
    /// Also expires stale unaccepted replies sitting in `reply_slot` beyond `SDO_TIMEOUT_US`.
    pub fn check_timeout(&mut self, now_us: u64) -> Option<[u8; 8]> {
        if self.reply_slot.is_some()
            && matches!(self.op, SdoOpState::Idle | SdoOpState::Active)
            && now_us.wrapping_sub(self.reply_since_us) >= SDO_TIMEOUT_US
        {
            self.reply_slot = None;
            self.reply_is_timeout = false;
            self.transfer = None;
            self.op = SdoOpState::Idle;
            return None;
        }
        if self.op != SdoOpState::Active {
            return None;
        }
        let timed_out = match &self.transfer {
            Some(t) => now_us.wrapping_sub(t.last_activity_us()) >= SDO_TIMEOUT_US,
            None => false,
        };
        if timed_out {
            let t = self.transfer.take().unwrap();
            let (idx, sub) = t.index_sub();
            self.op = SdoOpState::Idle;
            let frame = encode_abort(idx, sub, AbortCode::SdoProtocolTimeout);
            self.reply_slot = Some(frame);
            self.reply_since_us = now_us;
            self.reply_is_timeout = true;
            Some(frame)
        } else {
            None
        }
    }

    /// Poll for the next block-upload segment to send, streaming chunks from `host`
    /// with version verification (RFC §7.3, §7.4).
    ///
    /// Caches the prepared frame in `cached_seg` so a refused transport offer never
    /// re-calls `host.on_read` / `external_read`. Call `confirm_block_upload_sent()`
    /// once admitted (or use `poll_block_upload_with_host` which advances immediately
    /// when the caller commits the returned frame).
    fn read_block_bytes<H: SdoHost>(
        &self,
        st: &BlockUploadState,
        offset: u32,
        out: &mut [u8],
        host: &mut H,
    ) -> Result<(), SdoAbort> {
        let n = out.len();
        if n == 0 {
            return Ok(());
        }
        if st.stack_inline {
            let off = offset as usize;
            out.copy_from_slice(&st.inline_data[off..off + n]);
            Ok(())
        } else if H::SUPPORTS_SNAPSHOT && st.snapshot {
            let off = offset as usize;
            if off.checked_add(n).is_none_or(|end| end > self.buf.len()) {
                return Err(AbortCode::OutOfMemory.into());
            }
            out.copy_from_slice(&self.buf[off..off + n]);
            Ok(())
        } else {
            match host.on_read(st.index, st.subindex, offset, false, out) {
                SdoReadOutcome::Chunk { chunk, .. } => {
                    if st.check_version && chunk.version != st.version {
                        Err(AbortCode::DataTransferError.into())
                    } else {
                        Ok(())
                    }
                }
                SdoReadOutcome::Abort(a) => Err(a),
                SdoReadOutcome::Defer => Err(AbortCode::DataTransferError.into()),
            }
        }
    }

    #[inline(never)]
    fn enter_deferred_write(
        &mut self,
        index: u16,
        subindex: u8,
        len: usize,
        coalesce_req: Option<[u8; 8]>,
        download_ok_reply: [u8; 8],
        external_tx_open: bool,
    ) {
        let mut inline_data = [0u8; 4];
        if len <= 4 {
            inline_data[..len].copy_from_slice(&self.buf[..len]);
        }
        self.deferred = Some(DeferredState {
            req: DeferredReq {
                obj: ObjectId::new(index, subindex),
                kind: if external_tx_open {
                    DeferredKind::ExternalWriteEnd
                } else {
                    DeferredKind::Write
                },
                inline_data,
                len,
            },
            coalesce_req,
            download_ok_reply,
            upload_kind: UploadKind::Normal,
            external_tx_open,
        });
        self.op = SdoOpState::Unclaimed;
    }

    pub fn poll_block_upload_with_host(
        &mut self,
        host: &mut impl SdoHost,
        now_us: u64,
    ) -> Option<[u8; 8]> {
        let mut state = match self.transfer {
            Some(ActiveTransfer::BlockUpload(s)) => s,
            _ => return None,
        };
        if state.seqno == 0 {
            return None;
        }
        if let Some(cached) = state.cached_seg.take() {
            self.transfer = Some(ActiveTransfer::BlockUpload(state));
            return Some(cached);
        }

        let remaining = state.total_len.saturating_sub(state.offset);
        let seg_data_len = (remaining as usize).min(7);
        let is_last_segment = remaining <= 7;
        let is_last_in_subblock = state.seqno >= state.blksize || is_last_segment;

        let mut seg_bytes = [0u8; 7];
        if let Err(abort) =
            self.read_block_bytes(&state, state.offset, &mut seg_bytes[..seg_data_len], host)
        {
            self.transfer = None;
            self.op = SdoOpState::Idle;
            return Some(encode_sdo_abort(state.index, state.subindex, abort));
        }

        let mut frame = [0u8; 8];
        frame[0] = state.seqno;
        if is_last_segment && is_last_in_subblock {
            frame[0] |= 0x80;
        }
        frame[1..1 + seg_data_len].copy_from_slice(&seg_bytes[..seg_data_len]);
        state.crc = crc16_ccitt_update(state.crc, &seg_bytes[..seg_data_len]);
        state.offset += seg_data_len as u32;
        state.last_activity_us = now_us;

        if is_last_in_subblock {
            state.last_seqno = state.seqno;
            state.seqno = 0; // wait for client ACK
        } else {
            state.seqno += 1;
        }
        self.transfer = Some(ActiveTransfer::BlockUpload(state));

        Some(frame)
    }

    /// Process an incoming 8-byte SDO client request frame using `host` (RFC §7.1, §8.3).
    ///
    /// Writes any immediate reply into `self.reply_slot` and returns a copy of it if one
    /// is ready to transmit (or `None` when deferred or when a client abort produces no reply).
    pub fn process_frame(
        &mut self,
        frame: &[u8; 8],
        host: &mut impl SdoHost,
        now_us: u64,
    ) -> Option<[u8; 8]> {
        let cmd = frame[0];
        let ccs = cmd >> 5;

        // 0. Block download raw data segments (when Active(BlockDownload) and !awaiting_end).
        //    Raw sub-block segments carry `(c << 7) | seqno` in byte 0 (seqno 1..=127), so
        //    their upper 3 bits can alias any CCS. Byte 0 == 0x80 (c=1, seqno=0) is never a
        //    valid segment and is always a Client Abort (CCS=4).
        if let Some(ActiveTransfer::BlockDownload(ref st)) = self.transfer {
            if !st.awaiting_end && cmd != (CCS_ABORT << 5) {
                let resp = self.handle_block_download_segment(frame, now_us);
                self.reply_slot = resp;
                return resp;
            }
        }

        // 1. Client Abort (CCS = 4) — ANY abort on the channel RX COB-ID cancels, whatever mux (§8.1).
        if ccs == CCS_ABORT {
            self.handle_client_abort(host);
            return None;
        }

        // 2. Check if this frame is a new initiate (download, upload, block download, block upload).
        let is_initiate = matches!(ccs, CCS_INITIATE_DOWNLOAD | CCS_INITIATE_UPLOAD)
            || (ccs == CCS_BLOCK_DOWNLOAD && (cmd & 0x01) == 0)
            || (ccs == CCS_BLOCK_UPLOAD && (cmd & 0x03) == 0);

        if is_initiate {
            let new_idx = u16::from_le_bytes([frame[1], frame[2]]);
            let new_sub = frame[3];

            match self.op {
                SdoOpState::Unclaimed => {
                    if self.is_identical_retry(frame) {
                        self.sticky_retried = true;
                        return None;
                    }
                    // Superseded while unclaimed -> cancel old op, process new initiate normally!
                    if let Some(def) = self.deferred.take() {
                        if def.external_tx_open {
                            host.on_external_abort(def.req.obj, AbortReason::Superseded);
                        }
                    }
                    self.sticky_cancelled = true;
                    self.reply_slot = None;
                    self.op = SdoOpState::Idle;
                }
                SdoOpState::Claimed => {
                    if self.is_identical_retry(frame) {
                        self.sticky_retried = true;
                        return None;
                    }
                    // Superseded while claimed -> Draining + busy abort 0x0800_0022 for new mux!
                    if let Some(def) = self.deferred.as_mut() {
                        if def.external_tx_open {
                            let obj = def.req.obj;
                            def.external_tx_open = false;
                            host.on_external_abort(obj, AbortReason::Superseded);
                        }
                    }
                    self.sticky_cancelled = true;
                    self.op = SdoOpState::Draining;
                    let abort = encode_abort(new_idx, new_sub, AbortCode::DataTransferDeviceState);
                    self.reply_slot = Some(abort);
                    return Some(abort);
                }
                SdoOpState::Draining => {
                    // Any initiate while Draining -> busy abort 0x0800_0022 (replaces unaccepted one).
                    let abort = encode_abort(new_idx, new_sub, AbortCode::DataTransferDeviceState);
                    self.reply_slot = Some(abort);
                    return Some(abort);
                }
                SdoOpState::ResponseReady => {
                    if self.is_identical_retry(frame) {
                        // Coalesce: keep saved reply, no re-execution!
                        return self.reply_slot;
                    }
                    // Other initiate discards unaccepted saved reply and starts fresh.
                    self.deferred = None;
                    self.reply_slot = None;
                    self.op = SdoOpState::Idle;
                }
                SdoOpState::Active | SdoOpState::Idle => {
                    // Backpressure: if an ordinary reply is still unaccepted in the slot
                    // (not a timeout abort), ignore new requests until it drains.
                    if self.reply_slot.is_some() && !self.reply_is_timeout {
                        return None;
                    }
                    // Fresh initiate replaces any active transfer or pending timeout abort (K49).
                    self.transfer = None;
                    self.reply_slot = None;
                    self.reply_is_timeout = false;
                    self.op = SdoOpState::Idle;
                }
            }
        } else {
            // Non-initiate frame while in a deferred/draining state:
            match self.op {
                SdoOpState::Unclaimed | SdoOpState::Claimed | SdoOpState::Draining => {
                    return None;
                }
                SdoOpState::ResponseReady => {
                    // If reply wasn't admitted yet, ignore non-initiate frames.
                    return None;
                }
                SdoOpState::Idle | SdoOpState::Active => {}
            }
        }

        // 3. Normal CCS dispatch
        let resp = match ccs {
            CCS_INITIATE_DOWNLOAD => self.handle_initiate_download(frame, host, now_us),
            CCS_DOWNLOAD_SEGMENT => self.handle_download_segment(frame, host, now_us),
            CCS_INITIATE_UPLOAD => self.handle_initiate_upload(frame, host, now_us),
            CCS_UPLOAD_SEGMENT => self.handle_upload_segment(frame, host, now_us),
            CCS_BLOCK_DOWNLOAD => self.handle_block_download(frame, host, now_us),
            CCS_BLOCK_UPLOAD => self.handle_block_upload(frame, host, now_us),
            _ => self.abort_invalid_cs(),
        };

        if let Some(r) = resp {
            self.reply_slot = Some(r);
            self.reply_since_us = now_us;
            self.reply_is_timeout = false;
        }
        resp
    }

    #[inline(never)]
    fn abort_invalid_cs(&mut self) -> Option<[u8; 8]> {
        let (idx, sub) = self.transfer.take().map(|t| t.index_sub()).unwrap_or((0, 0));
        self.op = SdoOpState::Idle;
        Some(encode_abort(idx, sub, AbortCode::InvalidCommandSpecifier))
    }

    fn is_identical_retry(&self, frame: &[u8; 8]) -> bool {
        self.deferred
            .as_ref()
            .and_then(|d| d.coalesce_req)
            .is_some_and(|stored| stored == *frame)
    }

    fn handle_client_abort(&mut self, host: &mut impl SdoHost) {
        self.cancel_op(AbortReason::ClientAbort, |obj, reason| {
            host.on_external_abort(obj, reason);
        });
    }

    fn handle_initiate_download(
        &mut self,
        frame: &[u8; 8],
        host: &mut impl SdoHost,
        now_us: u64,
    ) -> Option<[u8; 8]> {
        let cmd = frame[0];
        let index = u16::from_le_bytes([frame[1], frame[2]]);
        let subindex = frame[3];
        let expedited = (cmd & 0x02) != 0;
        let size_indicated = (cmd & 0x01) != 0;

        if expedited {
            let n = if size_indicated {
                ((cmd >> 2) & 0x03) as usize
            } else {
                0
            };
            let len = 4 - n;
            let data = &frame[4..4 + len];
            let total_opt = if size_indicated {
                Some(len as u32)
            } else {
                None
            };

            match host.on_write_begin(index, subindex, total_opt) {
                SdoWriteOutcome::Ok => {}
                SdoWriteOutcome::Abort(abort) => return Some(encode_sdo_abort(index, subindex, abort)),
                SdoWriteOutcome::Defer { .. } => {
                    return Some(encode_abort(index, subindex, AbortCode::GeneralError));
                }
            }

            let ok_reply = [
                SCS_INITIATE_DOWNLOAD << 5,
                frame[1],
                frame[2],
                subindex,
                0,
                0,
                0,
                0,
            ];

            match host.on_write_end(index, subindex, data, size_indicated, true) {
                SdoWriteOutcome::Ok => {
                    self.committed_write = Some((index, subindex));
                    self.op = SdoOpState::Idle;
                    Some(ok_reply)
                }
                SdoWriteOutcome::Abort(abort) => {
                    self.op = SdoOpState::Idle;
                    Some(encode_sdo_abort(index, subindex, abort))
                }
                SdoWriteOutcome::Defer { external_tx_open } => {
                    self.buf[..len].copy_from_slice(data);
                    self.enter_deferred_write(
                        index,
                        subindex,
                        len,
                        Some(*frame),
                        ok_reply,
                        external_tx_open,
                    );
                    None
                }
            }
        } else {
            let total_len = if size_indicated {
                u32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]) as usize
            } else {
                0
            };
            if size_indicated && total_len > DL_BUF {
                return Some(encode_abort(index, subindex, AbortCode::LengthTooHigh));
            }
            let total_opt = if size_indicated {
                Some(total_len as u32)
            } else {
                None
            };
            match host.on_write_begin(index, subindex, total_opt) {
                SdoWriteOutcome::Ok => {}
                SdoWriteOutcome::Abort(abort) => return Some(encode_sdo_abort(index, subindex, abort)),
                SdoWriteOutcome::Defer { .. } => {
                    return Some(encode_abort(index, subindex, AbortCode::GeneralError));
                }
            }
            self.transfer = Some(ActiveTransfer::SegDownload(SegDownloadState {
                index,
                subindex,
                toggle: false,
                offset: 0,
                total_len,
                size_indicated,
                last_activity_us: now_us,
            }));
            self.op = SdoOpState::Active;
            Some([
                SCS_INITIATE_DOWNLOAD << 5,
                frame[1],
                frame[2],
                subindex,
                0,
                0,
                0,
                0,
            ])
        }
    }

    fn handle_download_segment(
        &mut self,
        frame: &[u8; 8],
        host: &mut impl SdoHost,
        now_us: u64,
    ) -> Option<[u8; 8]> {
        let mut st = match self.transfer {
            Some(ActiveTransfer::SegDownload(s)) => s,
            _ => return self.abort_invalid_cs(),
        };

        let cmd = frame[0];
        let toggle = (cmd & 0x10) != 0;
        if toggle != st.toggle {
            self.transfer = None;
            self.op = SdoOpState::Idle;
            return Some(encode_abort(
                st.index,
                st.subindex,
                AbortCode::ToggleBitNotAlternated,
            ));
        }

        let n = ((cmd >> 1) & 0x07) as usize;
        let last = (cmd & 0x01) != 0;
        let seg_len = 7 - n;

        if st.offset + seg_len > DL_BUF
            || (st.size_indicated && st.offset + seg_len > st.total_len)
        {
            self.transfer = None;
            self.op = SdoOpState::Idle;
            return Some(encode_abort(st.index, st.subindex, AbortCode::LengthTooHigh));
        }

        self.buf[st.offset..st.offset + seg_len].copy_from_slice(&frame[1..1 + seg_len]);
        st.offset += seg_len;
        let ack_toggle = st.toggle;
        st.toggle = !st.toggle;
        st.last_activity_us = now_us;

        let ack_reply = [
            (SCS_DOWNLOAD_SEGMENT << 5) | if ack_toggle { 0x10 } else { 0 },
            0,
            0,
            0,
            0,
            0,
            0,
            0,
        ];

        if last {
            self.transfer = None;
            if st.size_indicated && st.offset < st.total_len {
                self.op = SdoOpState::Idle;
                return Some(encode_abort(st.index, st.subindex, AbortCode::LengthTooLow));
            }
            let len = st.offset;
            match host.on_write_end(st.index, st.subindex, &self.buf[..len], true, true) {
                SdoWriteOutcome::Ok => {
                    self.committed_write = Some((st.index, st.subindex));
                    self.op = SdoOpState::Idle;
                    Some(ack_reply)
                }
                SdoWriteOutcome::Abort(abort) => {
                    self.op = SdoOpState::Idle;
                    Some(encode_sdo_abort(st.index, st.subindex, abort))
                }
                SdoWriteOutcome::Defer { external_tx_open } => {
                    self.enter_deferred_write(
                        st.index,
                        st.subindex,
                        len,
                        None,
                        ack_reply,
                        external_tx_open,
                    );
                    None
                }
            }
        } else {
            self.transfer = Some(ActiveTransfer::SegDownload(st));
            Some(ack_reply)
        }
    }

    fn start_upload(
        &mut self,
        frame: &[u8; 8],
        kind: UploadKind,
        host: &mut impl SdoHost,
        now_us: u64,
    ) -> Option<[u8; 8]> {
        let index = u16::from_le_bytes([frame[1], frame[2]]);
        let subindex = frame[3];
        let mut scratch = [0u8; 8];
        match host.on_read(index, subindex, 0, true, &mut scratch) {
            SdoReadOutcome::Abort(abort) => {
                self.op = SdoOpState::Idle;
                Some(encode_sdo_abort(index, subindex, abort))
            }
            SdoReadOutcome::Defer => {
                self.deferred = Some(DeferredState {
                    req: DeferredReq {
                        obj: ObjectId::new(index, subindex),
                        kind: DeferredKind::Read,
                        inline_data: [0; 4],
                        len: 0,
                    },
                    coalesce_req: Some(*frame),
                    download_ok_reply: [0; 8],
                    upload_kind: kind,
                    external_tx_open: false,
                });
                self.op = SdoOpState::Unclaimed;
                None
            }
            SdoReadOutcome::Chunk {
                chunk,
                check_version,
                snapshot,
                stack_inline,
            } => {
                let (reply, pending) = self.build_upload_initiate_reply(
                    index,
                    subindex,
                    kind,
                    &scratch[..chunk.len.min(8)],
                    chunk,
                    check_version,
                    snapshot,
                    stack_inline,
                    now_us,
                    Some(host),
                );
                if let Some(xfer) = pending {
                    self.transfer = Some(xfer);
                    self.op = SdoOpState::Active;
                } else {
                    self.op = SdoOpState::Idle;
                }
                Some(reply)
            }
        }
    }

    fn handle_initiate_upload(
        &mut self,
        frame: &[u8; 8],
        host: &mut impl SdoHost,
        now_us: u64,
    ) -> Option<[u8; 8]> {
        self.start_upload(frame, UploadKind::Normal, host, now_us)
    }

    fn capture_snapshot<H: SdoHost>(
        &mut self,
        index: u16,
        subindex: u8,
        expected_total: Option<u32>,
        host: &mut H,
    ) -> Result<usize, SdoAbort> {
        let Some(total) = expected_total else {
            return Err(AbortCode::OutOfMemory.into());
        };
        if (total as usize) > DL_BUF {
            return Err(AbortCode::OutOfMemory.into());
        }
        match host.on_read(index, subindex, 0, false, &mut self.buf) {
            SdoReadOutcome::Chunk { chunk: full, .. } => {
                if full.len < total as usize {
                    Err(AbortCode::OutOfMemory.into())
                } else {
                    Ok(full.len)
                }
            }
            SdoReadOutcome::Abort(a) => Err(a),
            SdoReadOutcome::Defer => Err(AbortCode::DataTransferError.into()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_upload_initiate_reply<H: SdoHost>(
        &mut self,
        index: u16,
        subindex: u8,
        kind: UploadKind,
        initial_bytes: &[u8],
        chunk: Chunk,
        check_version: bool,
        snapshot: bool,
        stack_inline: bool,
        now_us: u64,
        host_for_snapshot: Option<&mut H>,
    ) -> ([u8; 8], Option<ActiveTransfer>) {
        let idx_bytes = index.to_le_bytes();
        match kind {
            UploadKind::Normal => {
                if let Some(total) = chunk.total {
                    if (1..=4).contains(&total) {
                        let len = (total as usize).min(initial_bytes.len());
                        let n = (4 - len) as u8;
                        let mut resp = [0u8; 8];
                        resp[0] = (SCS_INITIATE_UPLOAD << 5) | (n << 2) | 0x03;
                        resp[1] = idx_bytes[0];
                        resp[2] = idx_bytes[1];
                        resp[3] = subindex;
                        resp[4..4 + len].copy_from_slice(&initial_bytes[..len]);
                        return (resp, None);
                    }
                }
                // Segmented upload
                let mut snapshot_len = 0usize;
                let mut use_snapshot = H::SUPPORTS_SNAPSHOT && snapshot;
                if use_snapshot {
                    if let Some(h) = host_for_snapshot {
                        match self.capture_snapshot(index, subindex, chunk.total, h) {
                            Ok(n) => snapshot_len = n,
                            Err(a) => return (encode_sdo_abort(index, subindex, a), None),
                        }
                    } else {
                        use_snapshot = false;
                    }
                }

                let mut resp = [0u8; 8];
                resp[1] = idx_bytes[0];
                resp[2] = idx_bytes[1];
                resp[3] = subindex;
                if let Some(total) = chunk.total {
                    resp[0] = (SCS_INITIATE_UPLOAD << 5) | 0x01; // s=1, e=0
                    resp[4..8].copy_from_slice(&total.to_le_bytes());
                } else {
                    resp[0] = SCS_INITIATE_UPLOAD << 5; // s=0, e=0
                }

                let xfer = ActiveTransfer::SegUpload(SegUploadState {
                    index,
                    subindex,
                    toggle: false,
                    offset: 0,
                    total_len: chunk.total,
                    version: chunk.version,
                    check_version: check_version && !use_snapshot,
                    snapshot: use_snapshot,
                    snapshot_len,
                    last_activity_us: now_us,
                });
                (resp, Some(xfer))
            }
            UploadKind::Block {
                blksize,
                crc_supported,
            } => {
                let Some(total_len) = chunk.total else {
                    return (encode_abort(index, subindex, AbortCode::GeneralError), None);
                };
                let mut inline_data = [0u8; 4];
                if stack_inline {
                    let n = (total_len as usize).min(4).min(initial_bytes.len());
                    inline_data[..n].copy_from_slice(&initial_bytes[..n]);
                }
                let mut use_snapshot = H::SUPPORTS_SNAPSHOT && snapshot && !stack_inline;
                if use_snapshot {
                    if let Some(h) = host_for_snapshot {
                        if let Err(a) =
                            self.capture_snapshot(index, subindex, Some(total_len), h)
                        {
                            return (encode_sdo_abort(index, subindex, a), None);
                        }
                    } else {
                        use_snapshot = false;
                    }
                }

                let mut resp = [0u8; 8];
                // SCS = 6 (0xC0), sc (CRC) = bit 2 if supported, s (size) = bit 1, ss = 0
                resp[0] = (SCS_BLOCK_UPLOAD << 5) | (if crc_supported { 0x04 } else { 0 }) | 0x02;
                resp[1] = idx_bytes[0];
                resp[2] = idx_bytes[1];
                resp[3] = subindex;
                resp[4..8].copy_from_slice(&total_len.to_le_bytes());

                let xfer = ActiveTransfer::BlockUpload(BlockUploadState {
                    index,
                    subindex,
                    total_len,
                    offset: 0,
                    subblock_start_offset: 0,
                    version: chunk.version,
                    check_version: check_version && !use_snapshot && !stack_inline,
                    snapshot: use_snapshot,
                    stack_inline,
                    inline_data,
                    blksize,
                    seqno: 0,
                    last_seqno: 0,
                    crc: 0,
                    crc_at_subblock_start: 0,
                    cached_seg: None,
                    last_activity_us: now_us,
                });
                (resp, Some(xfer))
            }
        }
    }

    fn handle_upload_segment<H: SdoHost>(
        &mut self,
        frame: &[u8; 8],
        host: &mut H,
        now_us: u64,
    ) -> Option<[u8; 8]> {
        let mut st = match self.transfer {
            Some(ActiveTransfer::SegUpload(s)) => s,
            _ => return self.abort_invalid_cs(),
        };

        let cmd = frame[0];
        let toggle = (cmd & 0x10) != 0;
        if toggle != st.toggle {
            self.transfer = None;
            self.op = SdoOpState::Idle;
            return Some(encode_abort(
                st.index,
                st.subindex,
                AbortCode::ToggleBitNotAlternated,
            ));
        }

        let mut seg = [0u8; 7];
        let seg_len: usize;
        let is_last: bool;

        if H::SUPPORTS_SNAPSHOT && st.snapshot {
            let off = (st.offset as usize).min(st.snapshot_len);
            let rem = st.snapshot_len - off;
            seg_len = rem.min(7);
            seg[..seg_len].copy_from_slice(&self.buf[off..off + seg_len]);
            is_last = rem <= 7;
        } else {
            match host.on_read(st.index, st.subindex, st.offset, false, &mut seg) {
                SdoReadOutcome::Chunk { chunk, .. } => {
                    if st.check_version && chunk.version != st.version {
                        self.transfer = None;
                        self.op = SdoOpState::Idle;
                        return Some(encode_abort(
                            st.index,
                            st.subindex,
                            AbortCode::DataTransferError,
                        ));
                    }
                    seg_len = chunk.len.min(7);
                    let total = chunk.total.or(st.total_len);
                    is_last = match total {
                        Some(t) => st.offset + (seg_len as u32) >= t,
                        None => seg_len < 7,
                    };
                }
                SdoReadOutcome::Abort(abort) => {
                    self.transfer = None;
                    self.op = SdoOpState::Idle;
                    return Some(encode_sdo_abort(st.index, st.subindex, abort));
                }
                SdoReadOutcome::Defer => {
                    self.transfer = None;
                    self.op = SdoOpState::Idle;
                    return Some(encode_abort(
                        st.index,
                        st.subindex,
                        AbortCode::DataTransferError,
                    ));
                }
            }
        }

        let n = (7 - seg_len) as u8;
        let mut resp = [0u8; 8];
        resp[0] = (SCS_UPLOAD_SEGMENT << 5)
            | if st.toggle { 0x10 } else { 0 }
            | (n << 1)
            | if is_last { 0x01 } else { 0 };
        resp[1..1 + seg_len].copy_from_slice(&seg[..seg_len]);

        st.offset += seg_len as u32;
        st.toggle = !st.toggle;
        st.last_activity_us = now_us;

        if is_last {
            self.transfer = None;
            self.op = SdoOpState::Idle;
        } else {
            self.transfer = Some(ActiveTransfer::SegUpload(st));
        }

        Some(resp)
    }

    fn handle_block_download(
        &mut self,
        frame: &[u8; 8],
        host: &mut impl SdoHost,
        now_us: u64,
    ) -> Option<[u8; 8]> {
        let cmd = frame[0];
        let cs = cmd & 0x01; // 0 = initiate, 1 = end

        if cs == 0 {
            let index = u16::from_le_bytes([frame[1], frame[2]]);
            let subindex = frame[3];
            let crc_enabled = (cmd & 0x04) != 0;
            let size_indicated = (cmd & 0x02) != 0;
            let total_len = if size_indicated {
                u32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]) as usize
            } else {
                0
            };
            if size_indicated && total_len > DL_BUF {
                return Some(encode_abort(index, subindex, AbortCode::LengthTooHigh));
            }
            let total_opt = if size_indicated {
                Some(total_len as u32)
            } else {
                None
            };
            match host.on_write_begin(index, subindex, total_opt) {
                SdoWriteOutcome::Ok => {}
                SdoWriteOutcome::Abort(abort) => return Some(encode_sdo_abort(index, subindex, abort)),
                SdoWriteOutcome::Defer { .. } => {
                    return Some(encode_abort(index, subindex, AbortCode::GeneralError));
                }
            }

            self.transfer = Some(ActiveTransfer::BlockDownload(BlockDownloadState {
                index,
                subindex,
                offset: 0,
                total_len,
                size_indicated,
                blksize: MAX_BLKSIZE,
                seqno: 0,
                awaiting_end: false,
                crc_enabled,
                last_activity_us: now_us,
            }));
            self.op = SdoOpState::Active;
            Some([
                (SCS_BLOCK_DOWNLOAD << 5) | 0x04, // sc=1 (CRC supported), ss=0
                frame[1],
                frame[2],
                subindex,
                MAX_BLKSIZE,
                0,
                0,
                0,
            ])
        } else {
            // End block download
            let st = match self.transfer.take() {
                Some(ActiveTransfer::BlockDownload(s)) if s.awaiting_end => s,
                other => {
                    let (idx, sub) = other.as_ref().map(|t| t.index_sub()).unwrap_or((0, 0));
                    self.op = SdoOpState::Idle;
                    return Some(encode_abort(idx, sub, AbortCode::InvalidCommandSpecifier));
                }
            };

            let n = ((cmd >> 2) & 0x07) as usize; // unused bytes in last segment
            if n == 7 && st.offset > 7 {
                self.op = SdoOpState::Idle;
                return Some(encode_abort(
                    st.index,
                    st.subindex,
                    AbortCode::DataTransferError,
                ));
            }
            let actual_len = st.offset.saturating_sub(n);
            if st.size_indicated && actual_len != st.total_len {
                self.op = SdoOpState::Idle;
                let code = if actual_len < st.total_len {
                    AbortCode::LengthTooLow
                } else {
                    AbortCode::LengthTooHigh
                };
                return Some(encode_abort(st.index, st.subindex, code));
            }

            let crc_ok = if st.crc_enabled {
                let expected = u16::from_le_bytes([frame[1], frame[2]]);
                let actual = crc16_ccitt_update(0, &self.buf[..actual_len]);
                expected == actual
            } else {
                true
            };
            if !crc_ok {
                self.op = SdoOpState::Idle;
                return Some(encode_abort(st.index, st.subindex, AbortCode::CrcError));
            }

            let end_reply = [(SCS_BLOCK_DOWNLOAD << 5) | 0x01, 0, 0, 0, 0, 0, 0, 0];
            match host.on_write_end(st.index, st.subindex, &self.buf[..actual_len], true, crc_ok) {
                SdoWriteOutcome::Ok => {
                    self.committed_write = Some((st.index, st.subindex));
                    self.op = SdoOpState::Idle;
                    Some(end_reply)
                }
                SdoWriteOutcome::Abort(abort) => {
                    self.op = SdoOpState::Idle;
                    Some(encode_sdo_abort(st.index, st.subindex, abort))
                }
                SdoWriteOutcome::Defer { external_tx_open } => {
                    self.enter_deferred_write(
                        st.index,
                        st.subindex,
                        actual_len,
                        None,
                        end_reply,
                        external_tx_open,
                    );
                    None
                }
            }
        }
    }

    fn handle_block_download_segment(
        &mut self,
        frame: &[u8; 8],
        now_us: u64,
    ) -> Option<[u8; 8]> {
        let mut st = match self.transfer {
            Some(ActiveTransfer::BlockDownload(s)) => s,
            _ => return None,
        };

        let last = (frame[0] & 0x80) != 0;
        let seqno = frame[0] & 0x7F;
        if seqno == 0 || seqno > st.blksize || seqno != st.seqno + 1 {
            self.transfer = None;
            self.op = SdoOpState::Idle;
            return Some(encode_abort(
                st.index,
                st.subindex,
                AbortCode::InvalidSequenceNumber,
            ));
        }

        if st.offset + 7 > DL_BUF {
            self.transfer = None;
            self.op = SdoOpState::Idle;
            return Some(encode_abort(st.index, st.subindex, AbortCode::OutOfMemory));
        }
        self.buf[st.offset..st.offset + 7].copy_from_slice(&frame[1..8]);
        st.offset += 7;
        st.seqno = seqno;
        st.last_activity_us = now_us;

        if last || seqno >= st.blksize {
            let ackseq = st.seqno;
            st.seqno = 0;
            if last && ackseq == seqno {
                st.awaiting_end = true;
            }
            self.transfer = Some(ActiveTransfer::BlockDownload(st));
            Some([
                (SCS_BLOCK_DOWNLOAD << 5) | 0x02, // ss=2 (sub-block response)
                ackseq,
                st.blksize,
                0,
                0,
                0,
                0,
                0,
            ])
        } else {
            self.transfer = Some(ActiveTransfer::BlockDownload(st));
            None
        }
    }

    fn handle_block_upload(
        &mut self,
        frame: &[u8; 8],
        host: &mut impl SdoHost,
        now_us: u64,
    ) -> Option<[u8; 8]> {
        let cmd = frame[0];
        let cs = cmd & 0x03;

        match cs {
            0 => {
                // Initiate block upload
                let index = u16::from_le_bytes([frame[1], frame[2]]);
                let subindex = frame[3];
                let blksize = frame[4];
                if blksize == 0 || blksize > MAX_BLKSIZE {
                    return Some(encode_abort(index, subindex, AbortCode::InvalidBlockSize));
                }
                let crc_supported = (cmd & 0x04) != 0;
                self.start_upload(
                    frame,
                    UploadKind::Block {
                        blksize,
                        crc_supported,
                    },
                    host,
                    now_us,
                )
            }
            3 => {
                // Start block upload
                let mut st = match self.transfer {
                    Some(ActiveTransfer::BlockUpload(s)) => s,
                    _ => return self.abort_invalid_cs(),
                };
                st.seqno = 1;
                st.subblock_start_offset = 0;
                st.crc_at_subblock_start = 0;
                st.last_activity_us = now_us;
                self.transfer = Some(ActiveTransfer::BlockUpload(st));
                None // segments sent via poll_block_upload_with_host
            }
            2 => {
                // Sub-block ACK
                let mut st = match self.transfer {
                    Some(ActiveTransfer::BlockUpload(s)) => s,
                    _ => return self.abort_invalid_cs(),
                };
                let ackseq = frame[1];
                let new_blksize = frame[2];
                if ackseq > st.last_seqno {
                    self.transfer = None;
                    self.op = SdoOpState::Idle;
                    return Some(encode_abort(
                        st.index,
                        st.subindex,
                        AbortCode::InvalidSequenceNumber,
                    ));
                }

                if ackseq < st.last_seqno {
                    let mut crc = st.crc_at_subblock_start;
                    let mut off = st.subblock_start_offset;
                    for _ in 0..ackseq {
                        let rem = st.total_len.saturating_sub(off);
                        let n = (rem as usize).min(7);
                        let mut seg = [0u8; 7];
                        if let Err(abort) = self.read_block_bytes(&st, off, &mut seg[..n], host) {
                            self.transfer = None;
                            self.op = SdoOpState::Idle;
                            return Some(encode_sdo_abort(st.index, st.subindex, abort));
                        }
                        crc = crc16_ccitt_update(crc, &seg[..n]);
                        off += n as u32;
                    }
                    st.offset = off;
                    st.crc = crc;
                }

                st.subblock_start_offset = st.offset;
                st.crc_at_subblock_start = st.crc;
                st.cached_seg = None;
                st.last_activity_us = now_us;

                if st.offset >= st.total_len && (st.total_len > 0 || ackseq == st.last_seqno) {
                    // All bytes acknowledged -> send End Block Upload
                    let n = if st.total_len == 0 {
                        7
                    } else {
                        let rem = (st.total_len % 7) as u8;
                        if rem == 0 { 0 } else { 7 - rem }
                    };
                    let crc_bytes = st.crc.to_le_bytes();
                    self.transfer = Some(ActiveTransfer::BlockUpload(st));
                    Some([
                        (SCS_BLOCK_UPLOAD << 5) | (n << 2) | 0x01,
                        crc_bytes[0],
                        crc_bytes[1],
                        0,
                        0,
                        0,
                        0,
                        0,
                    ])
                } else {
                    if new_blksize == 0 || new_blksize > MAX_BLKSIZE {
                        self.transfer = None;
                        self.op = SdoOpState::Idle;
                        return Some(encode_abort(
                            st.index,
                            st.subindex,
                            AbortCode::InvalidBlockSize,
                        ));
                    }
                    st.blksize = new_blksize;
                    st.seqno = 1;
                    self.transfer = Some(ActiveTransfer::BlockUpload(st));
                    None
                }
            }
            1 => {
                // End block upload confirmation from client
                self.transfer = None;
                self.op = SdoOpState::Idle;
                None
            }
            _ => self.abort_invalid_cs(),
        }
    }
}

struct FnReadHost<'a, F>(&'a mut F);
impl<F> SdoHost for FnReadHost<'_, F>
where
    F: FnMut(u16, u8, &mut [u8]) -> SdoReadOutcome,
{
    fn on_read(
        &mut self,
        index: u16,
        sub: u8,
        _offset: u32,
        _is_initiate: bool,
        buf: &mut [u8],
    ) -> SdoReadOutcome {
        (self.0)(index, sub, buf)
    }
    fn on_write_begin(&mut self, _: u16, _: u8, _: Option<u32>) -> SdoWriteOutcome {
        SdoWriteOutcome::Abort(AbortCode::GeneralError.into())
    }
    fn on_write_end(&mut self, _: u16, _: u8, _: &[u8], _: bool, _: bool) -> SdoWriteOutcome {
        SdoWriteOutcome::Abort(AbortCode::GeneralError.into())
    }
    fn on_external_abort(&mut self, _: ObjectId, _: AbortReason) {}
}

/// Incremental CRC-16/CCITT (XMODEM: poly 0x1021, init 0x0000).
#[inline(never)]
pub(crate) fn crc16_ccitt_update(mut crc: u16, data: &[u8]) -> u16 {
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            if (crc & 0x8000) != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}
