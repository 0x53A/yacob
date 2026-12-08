//! Application hook surface (`NodeHooks`, `ResetCause`, `ResetCtx`, `ResetError`,
//! `LocalWriteError`) — RFC §5.2, §6.2, §10.4.

use crate::cobid::NodeId;
use crate::od::{Chunk, OdError};
use crate::pdo::PdoNumber;
use crate::sdo::SdoAbort;

/// Object dictionary `(index, subindex)` address (RFC §5.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct ObjectId {
    pub index: u16,
    pub sub: u8,
}

impl ObjectId {
    pub const fn new(index: u16, sub: u8) -> Self {
        Self { index, sub }
    }
}

/// SDO server channel index (`0` = default `0x1200` server, `1..` = `0x1201+` servers).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct SdoCh(pub u8);

/// Disposition returned by [`NodeHooks::on_sdo_write`] (RFC §5.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteDisposition {
    /// Commit the value to the OD and send a normal SDO download response.
    Commit,
    /// Hook handled the write itself; skip `od.write` and send a normal SDO response.
    Handled,
    /// Reject the write and send the given SDO abort code.
    Abort(SdoAbort),
    /// Defer completion to an asynchronous worker (`Node::take_deferred` / `complete_sdo`).
    Defer,
}

/// Disposition returned by [`NodeHooks::on_sdo_read`] (RFC §5.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadDisposition {
    /// Serve the read from the OD (or external provider).
    Serve,
    /// Reject the read and send the given SDO abort code.
    Abort(SdoAbort),
    /// Defer completion until an asynchronous worker refreshes the OD and calls `complete_sdo`.
    Defer,
}

/// Disposition returned by [`NodeHooks::on_rpdo_write`] (RFC §5.2, §5.3).
///
/// `Defer` is intentionally unrepresentable for RPDO fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RpdoDisposition {
    /// Write this mapped field into the OD.
    Commit,
    /// Reject this mapped field (other fields in the same RPDO remain writable).
    Reject,
}

/// Disposition returned by [`NodeHooks::external_end`] (RFC §7.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndDisposition {
    /// Commit the external write and send a normal SDO download response.
    Commit,
    /// Reject the write (delivers `external_abort(AbortReason::Rejected)` and aborts to client).
    Abort(SdoAbort),
    /// Defer completion to a worker (`Node::take_deferred` / `complete_sdo`).
    Defer,
}

/// Why an open external write transaction was aborted (RFC §7.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum AbortReason {
    /// Client sent an SDO abort frame.
    ClientAbort,
    /// Client started a new transfer on the same channel before the old one finished.
    Superseded,
    /// SDO inactivity timeout expired.
    Timeout,
    /// Node entered NMT Stopped state.
    NmtStop,
    /// Node reset (`apply_reset`).
    Reset,
    /// `external_data`, `external_end`, or deferred `complete_sdo(Err)` / `release` rejected it.
    Rejected,
}

/// SDO write request passed to [`NodeHooks::on_sdo_write`] (RFC §5.2).
#[derive(Clone, Copy, Debug)]
pub struct SdoWriteReq<'a> {
    pub obj: ObjectId,
    pub data: &'a [u8],
}

/// Single mapped RPDO field passed to [`NodeHooks::on_rpdo_write`] (RFC §5.2, §5.3).
#[derive(Clone, Copy, Debug)]
pub struct RpdoFieldReq<'a> {
    pub pdo: PdoNumber,
    pub obj: ObjectId,
    pub data: &'a [u8],
}

/// Why a CANopen reset is running (RFC §10.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum ResetCause {
    /// Initial reset after `Node::new`, before the first boot-up.
    PowerOn,
    /// Full reset (NMT Reset Node or `request_reset(ResetType::Application)`).
    Application,
    /// Communication-only reset (NMT Reset Communication or
    /// `request_reset(ResetType::Communication)`).
    Communication,
}

/// Errors returned by [`Node::write_local`](crate::node::Node::write_local) and
/// [`ResetCtx::write_local`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalWriteError {
    /// Object or subindex does not exist in the composed OD.
    NotFound,
    /// Stack object is read-only; use the dedicated API (`set_error`, `NodeConfig.identity`, …).
    ReadOnlyStackObject(&'static str),
    /// Application OD write failed (type mismatch, length, etc.).
    Od(OdError),
    /// Stack commissioning/validation check rejected the write with an SDO abort code.
    Abort(SdoAbort),
}

impl From<OdError> for LocalWriteError {
    fn from(e: OdError) -> Self {
        match e {
            OdError::NotFound => Self::NotFound,
            OdError::Abort(a) => Self::Abort(a),
            other => Self::Od(other),
        }
    }
}

impl From<SdoAbort> for LocalWriteError {
    fn from(a: SdoAbort) -> Self {
        Self::Abort(a)
    }
}

/// Error returned by [`NodeHooks::on_reset`] or the post-reset COB-ID plan check.
///
/// While `Node::config_fault()` is `Some(_)`, the node stays in `Initialising`,
/// withholds boot-up, and serves only LSS and NMT reset commands (RFC §10.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResetError {
    /// A `ResetCtx::write_local` call in the deployment plan failed.
    LocalWrite(LocalWriteError),
    /// The final post-reset COB-ID plan check detected a collision or invalid configuration.
    PlanCollision,
    /// Application-defined reset failure code.
    Custom(u32),
}

impl From<LocalWriteError> for ResetError {
    fn from(e: LocalWriteError) -> Self {
        Self::LocalWrite(e)
    }
}

/// Internal callback target allowing [`ResetCtx`] to stay independent of `Node`'s
/// const generics (`TPDO`, `RPDO`, `SDO`, `EVT_QUEUE`).
pub(crate) trait ResetWriter<OD> {
    fn write_local(&mut self, od: &mut OD, index: u16, sub: u8, data: &[u8]) -> Result<(), LocalWriteError>;
}

/// Context passed to [`NodeHooks::on_reset`] (RFC §10.4).
pub struct ResetCtx<'a, OD> {
    cause: ResetCause,
    node_id: NodeId,
    od: &'a mut OD,
    writer: &'a mut dyn ResetWriter<OD>,
}

impl<'a, OD> ResetCtx<'a, OD> {
    pub(crate) fn new(
        cause: ResetCause,
        node_id: NodeId,
        od: &'a mut OD,
        writer: &'a mut dyn ResetWriter<OD>,
    ) -> Self {
        Self {
            cause,
            node_id,
            od,
            writer,
        }
    }

    /// Which reset triggered this hook.
    pub fn cause(&self) -> ResetCause {
        self.cause
    }

    /// Effective node ID for this reset (after applying any pending LSS node-ID change).
    pub fn node_id(&self) -> NodeId {
        self.node_id
    }

    /// Apply a local write (application or configurable stack object) as part of the
    /// deployment replay. Stack writes run the full commissioning validation (§7.2).
    pub fn write_local(&mut self, index: u16, sub: u8, data: &[u8]) -> Result<(), LocalWriteError> {
        self.writer.write_local(self.od, index, sub, data)
    }

    /// Mutable access to the application OD (e.g., to reset application state on
    /// `ResetCause::Application` / `ResetCause::PowerOn`).
    pub fn od_mut(&mut self) -> &mut OD {
        self.od
    }
}

/// Synchronous application callbacks invoked by [`Node`](crate::node::Node) (RFC §5.2).
///
/// All methods have default implementations so an application overrides only what it needs.
pub trait NodeHooks<OD> {
    /// Called on SDO downloads to application objects after existence, access, and
    /// `OD::validate_write` succeed, and before `od.write` (RFC §5.3).
    fn on_sdo_write(
        &mut self,
        _od: &OD,
        _ch: SdoCh,
        _req: &SdoWriteReq<'_>,
    ) -> WriteDisposition {
        WriteDisposition::Commit
    }

    /// Called on SDO uploads from application objects after existence and access checks
    /// succeed, and before reading from the OD (RFC §5.3).
    fn on_sdo_read(&mut self, _od: &OD, _ch: SdoCh, _obj: ObjectId) -> ReadDisposition {
        ReadDisposition::Serve
    }

    /// Called per mapped field when an RPDO commits to application objects (RFC §5.3).
    ///
    /// Rejecting one field skips only that field; other fields in the same RPDO remain
    /// writable.
    fn on_rpdo_write(&mut self, _od: &OD, _req: &RpdoFieldReq<'_>) -> RpdoDisposition {
        RpdoDisposition::Commit
    }

    /// External object read (RFC §7.4). Only called for objects declared `external`.
    fn external_read(
        &mut self,
        _ch: SdoCh,
        _obj: ObjectId,
        _offset: u32,
        _buf: &mut [u8],
    ) -> Result<Chunk, SdoAbort> {
        Err(SdoAbort::OBJECT_DOES_NOT_EXIST)
    }

    /// Begin an external object write transaction (RFC §7.4). Returning `Err` opens no
    /// transaction (no `external_abort` follows).
    fn external_begin(
        &mut self,
        _ch: SdoCh,
        _obj: ObjectId,
        _total: Option<u32>,
    ) -> Result<(), SdoAbort> {
        Err(SdoAbort::UNSUPPORTED_ACCESS)
    }

    /// Deliver data for an open external write transaction (RFC §7.4).
    fn external_data(
        &mut self,
        _ch: SdoCh,
        _obj: ObjectId,
        _offset: u32,
        _data: &[u8],
    ) -> Result<(), SdoAbort> {
        Err(SdoAbort::UNSUPPORTED_ACCESS)
    }

    /// Finish an open external write transaction (RFC §7.4).
    fn external_end(
        &mut self,
        _ch: SdoCh,
        _obj: ObjectId,
        _crc_ok: bool,
    ) -> EndDisposition {
        EndDisposition::Abort(SdoAbort::UNSUPPORTED_ACCESS)
    }

    /// Abort notification for an open external write transaction (RFC §7.4).
    ///
    /// Guaranteed to be delivered at most once per accepted `external_begin`.
    fn external_abort(&mut self, _ch: SdoCh, _obj: ObjectId, _why: AbortReason) {}

    /// Runs synchronously during power-on and every CANopen reset, after the stack has
    /// restored `OD::COMM_DEFAULTS` and applied any pending LSS node ID, and before
    /// boot-up is sent (RFC §10.4).
    ///
    /// Returning `Err` withholds boot-up and sets `node.config_fault()`.
    fn on_reset(
        &mut self,
        _cause: ResetCause,
        _ctx: &mut ResetCtx<'_, OD>,
    ) -> Result<(), ResetError> {
        Ok(())
    }
}

impl<OD> NodeHooks<OD> for () {}
