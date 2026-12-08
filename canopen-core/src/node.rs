use crate::cobid::{CobId, NodeId};
use crate::comm::{CobIdSource, CommStorage, PdoDir};
use crate::composed::{
    validate_cob_id_plan, validate_lss_candidate_node_id, ComposedOdMut, ComposedOdRef,
    ScalarSyncConfig, WriteMode,
};
use crate::emcy::EmcyProducer;
use crate::heartbeat::{
    HeartbeatEvent, HeartbeatEventBuf, HeartbeatMonitor, HeartbeatMonitorState, HeartbeatProducer,
};
use crate::hooks::{
    AbortReason, EndDisposition, LocalWriteError, NodeHooks, ObjectId, ReadDisposition, ResetCause,
    ResetCtx, ResetError, ResetWriter, SdoCh, SdoWriteReq, WriteDisposition,
};
use crate::lss::{LssIdentity, LssSlave};
use crate::nmt::{NmtCommand, NmtHandler, NmtSession, NmtState, NmtTransition};
use crate::od::{AccessType, ObjectDictionary, OdError, OdEvent, OdEventSource, UploadPolicy};
#[cfg(feature = "embassy")]
use crate::od::OdEventSignal;
use crate::pdo::{is_stack_index, PdoNumber, RpdoEngine, TpdoEngine};
use crate::sdo::server::{is_pdo_config_index, od_error_to_abort, od_read_abort, od_write_abort};
use crate::sdo::{
    AbortCode, ClaimedSdo, SdoAbort, SdoHost, SdoOpState, SdoReadOutcome, SdoServer,
    SdoWriteOutcome, Stale,
};
use crate::sync::{SyncCobId, SyncConsumer, SyncProducer, SyncWindow};
use crate::time::Clock;
use crate::transport::CanFrame;
use heapless::{Deque, Vec};

/// Type of reset requested via [`Node::request_reset`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResetType {
    /// Full reset: re-initialize all application and communication parameters.
    Application,
    /// Communication-only reset: re-initialize PDO config, heartbeat, etc.
    /// Application data in the OD is preserved.
    Communication,
}

/// Configuration for creating a [`Node`].
///
/// Communication objects (PDOs, SDO servers, heartbeat consumers, SYNC, EMCY) are
/// initialized from `OD::COMM_DEFAULTS` and owned by `Node`. Deployment overrides
/// belong in [`NodeHooks::on_reset`].
#[derive(Clone, Copy, Debug)]
pub struct NodeConfig {
    pub node_id: NodeId,
    /// Fallback producer heartbeat interval in ms (0 = disabled) used ONLY when
    /// `OD::COMM_DEFAULTS.hb_producer` is `None` (device does not declare `0x1017`).
    /// When `0x1017` is declared, its value in `COMM_DEFAULTS` is the single source.
    pub heartbeat_interval_ms: u16,
    /// If true, the node transitions directly to Operational after boot,
    /// without waiting for an NMT Start command from a master.
    pub auto_start: bool,
    /// Single-source identity for both LSS and `0x1018` SDO reads (RFC §6.4).
    /// [`from_od`](Self::from_od) fills it from `OD::COMM_DEFAULTS.identity`;
    /// override before [`Node::new`] to provision runtime fields such as a serial number.
    pub identity: LssIdentity,
}

impl NodeConfig {
    /// Build a config from `OD::COMM_DEFAULTS` and `node_id`.
    pub fn from_od<OD: ObjectDictionary>(_od: &OD, node_id: NodeId) -> Self {
        Self::for_od::<OD>(node_id)
    }

    /// Const-friendly constructor pulling identity and heartbeat defaults from
    /// `OD::COMM_DEFAULTS`.
    pub const fn for_od<OD: ObjectDictionary>(node_id: NodeId) -> Self {
        Self {
            node_id,
            heartbeat_interval_ms: match OD::COMM_DEFAULTS.hb_producer {
                Some((ms, _)) => ms,
                None => 1000,
            },
            auto_start: false,
            identity: match OD::COMM_DEFAULTS.identity {
                Some(id) => id.identity,
                None => LssIdentity {
                    vendor_id: 0,
                    product_code: 0,
                    revision: 0,
                    serial: 0,
                },
            },
        }
    }
}

/// A CANopen node. Ties together NMT, SDO server, PDO engines, heartbeat, EMCY,
/// SYNC, LSS, and the stack-owned communication store (`OD::Comm`).
pub struct Node<
    OD: ObjectDictionary,
    const TPDO: usize = 4,
    const RPDO: usize = 4,
    const SDO: usize = 0,
    const EVT_QUEUE: usize = 16,
> {
    node_id: NodeId,
    od: OD,
    comm: OD::Comm,
    sync_cfg: ScalarSyncConfig,
    fallback_heartbeat_ms: u16,
    nmt: NmtHandler,
    sdo_server: SdoServer,
    sdo_tx: PendingSdoTx,
    /// Additional SDO servers (0x1201+), each an independent transfer state machine.
    extra_sdo: [SdoServer; SDO],
    extra_sdo_pending_tx: [PendingSdoTx; SDO],
    tpdo: TpdoEngine<TPDO>,
    rpdo: RpdoEngine<RPDO>,
    /// SYNC consumer on the configured 0x1005 COB-ID (0x080 unless relocated).
    sync: SyncConsumer,
    /// SYNC producer, active only when 0x1005 bit 30 and 0x1006 say so.
    sync_producer: SyncProducer,
    /// OD 0x1007 synchronous-PDO transmission window.
    sync_window: SyncWindow,
    /// Synchronous TPDOs refused by a full transport, retained only until the
    /// current window closes or the next SYNC supersedes them.
    pending_sync_tpdo: Vec<CanFrame, TPDO>,
    /// Avoid retrying a refused TPDO twice at the same clock instant.
    sync_tpdo_last_attempt_us: Option<u64>,
    heartbeat: HeartbeatProducer,
    hb_monitors: [Option<HeartbeatMonitor>; MAX_HEARTBEAT_MONITORS],
    hb_event_queue: Deque<HeartbeatEvent, HB_EVENT_QUEUE>,
    emcy: EmcyProducer,
    lss: LssSlave,
    booted: bool,
    auto_start: bool,
    pending_reset: Option<ResetCause>,
    config_fault: Option<ResetError>,
    /// Monotonic OD mutation counter for torn-read detection on `Versioned` uploads (RFC §7.3).
    od_version: u32,
    event_queue: Deque<OdEvent, EVT_QUEUE>,
    event_overflow_count: u32,
    reset_event: Option<ResetType>,
    #[cfg(feature = "embassy")]
    event_signal: Option<&'static OdEventSignal>,
}

/// Maximum number of 0x1016 consumer heartbeat entries a [`Node`] monitors.
pub const MAX_HEARTBEAT_MONITORS: usize = 8;

/// Size of the typed heartbeat-consumer event queue.
const HB_EVENT_QUEUE: usize = 8;

/// Selects which SDO server an incoming request is dispatched to.
#[derive(Clone, Copy)]
enum SdoServerSel {
    Default,
    Extra(usize),
}

/// One protocol-owned block-upload segment waiting for TX admission, plus per-poll
/// backpressure flag. Normal/deferred/timeout SDO replies live in `SdoServer::reply_slot`.
#[derive(Clone, Copy, Default)]
struct PendingSdoTx {
    /// Refused block-upload segment awaiting retry (not stored in `reply_slot`).
    block_frame: Option<(CanFrame, u64)>,
    refused_this_poll: bool,
}

impl PendingSdoTx {
    fn begin_poll(&mut self, server: &mut SdoServer, now: u64) {
        self.refused_this_poll = false;
        if self
            .block_frame
            .is_some_and(|(_, since)| now.wrapping_sub(since) >= crate::sdo::server::SDO_TIMEOUT_US)
        {
            self.block_frame = None;
            server.abort_transfer();
        } else {
            let _ = server.check_timeout(now);
        }
    }

    #[inline(never)]
    fn flush_reply_slot(
        &mut self,
        server: &mut SdoServer,
        cob: u16,
        transport: &mut impl embedded_can::nb::Can<Frame = CanFrame>,
        now: u64,
    ) {
        if self.refused_this_poll {
            return;
        }
        if let Some(bytes) = server.peek_reply().copied() {
            if let Some(frame) = CanFrame::new(cob, &bytes) {
                match transport.transmit(&frame) {
                    Ok(_) => server.mark_reply_admitted(now),
                    Err(_) => self.refused_this_poll = true,
                }
            }
        }
    }

    fn try_send_block(&mut self, transport: &mut impl embedded_can::nb::Can<Frame = CanFrame>) {
        if self.refused_this_poll {
            return;
        }
        if let Some((frame, _)) = self.block_frame {
            match transport.transmit(&frame) {
                Ok(_) => self.block_frame = None,
                Err(_) => self.refused_this_poll = true,
            }
        }
    }

    fn service<H: SdoHost>(
        &mut self,
        server: &mut SdoServer,
        host: &mut H,
        cob: u16,
        transport: &mut impl embedded_can::nb::Can<Frame = CanFrame>,
        now: u64,
    ) {
        self.flush_reply_slot(server, cob, transport, now);
        self.try_send_block(transport);
        for _ in 0..127 {
            if self.refused_this_poll || self.block_frame.is_some() || server.peek_reply().is_some()
            {
                break;
            }
            let Some(data) = server.poll_block_upload_with_host(host, now) else {
                break;
            };
            if let Some(frame) = CanFrame::new(cob, &data) {
                if transport.transmit(&frame).is_err() {
                    self.block_frame = Some((frame, now));
                    self.refused_this_poll = true;
                    break;
                }
            }
        }
    }
}

/// Split-field SDO host adapter connecting `SdoServer` to `Node`'s OD, comm store,
/// hooks, and version counter (RFC §7.1, §7.3, §7.4, §8).
struct NodeSdoHost<
    'a,
    OD: ObjectDictionary,
    H: NodeHooks<OD>,
    const TPDO: usize,
    const RPDO: usize,
    const EVT_QUEUE: usize,
> {
    ch: SdoCh,
    od: &'a mut OD,
    comm: &'a mut OD::Comm,
    emcy: &'a mut EmcyProducer,
    sync_cfg: &'a mut ScalarSyncConfig,
    hb: &'a mut HeartbeatProducer,
    tpdo: &'a mut TpdoEngine<TPDO>,
    rpdo: &'a mut RpdoEngine<RPDO>,
    identity: LssIdentity,
    node_id: NodeId,
    nmt_state: NmtState,
    od_version: &'a mut u32,
    event_queue: &'a mut Deque<OdEvent, EVT_QUEUE>,
    event_overflow_count: &'a mut u32,
    hooks: &'a mut H,
    disabled_tpdo_cob: Option<u16>,
    sync_dirty: bool,
    hb_dirty: bool,
}

impl<
    OD: ObjectDictionary,
    H: NodeHooks<OD>,
    const TPDO: usize,
    const RPDO: usize,
    const EVT_QUEUE: usize,
> NodeSdoHost<'_, OD, H, TPDO, RPDO, EVT_QUEUE>
{
    fn composed_ref(&self) -> ComposedOdRef<'_, OD> {
        ComposedOdRef {
            od: self.od,
            comm: self.comm,
            emcy: self.emcy,
            sync: self.sync_cfg,
            hb: self.hb,
            identity: self.identity,
            node_id: self.node_id,
        }
    }
}

impl<
    OD: ObjectDictionary,
    H: NodeHooks<OD>,
    const TPDO: usize,
    const RPDO: usize,
    const EVT_QUEUE: usize,
> SdoHost for NodeSdoHost<'_, OD, H, TPDO, RPDO, EVT_QUEUE>
{
    const SUPPORTS_SNAPSHOT: bool = OD::HAS_SNAPSHOT_UPLOADS;

    fn on_read(
        &mut self,
        index: u16,
        sub: u8,
        offset: u32,
        is_initiate: bool,
        buf: &mut [u8],
    ) -> SdoReadOutcome {
        let view = self.composed_ref();
        let Some(meta) = view.lookup(index, sub) else {
            let has_index = view.lookup(index, 0).is_some();
            return SdoReadOutcome::Abort(od_error_to_abort(has_index, OdError::NotFound));
        };
        if meta.access == AccessType::Wo {
            return SdoReadOutcome::Abort(AbortCode::WriteOnlyObject.into());
        }

        // 1. Stack objects: resolved synchronously, never call hooks, never defer (RFC §5.3).
        if is_stack_index(index) {
            return match view.read_chunk(index, sub, offset, buf) {
                Ok(chunk) => SdoReadOutcome::Chunk {
                    chunk,
                    check_version: false,
                    snapshot: false,
                    stack_inline: index != 0x1021,
                },
                Err(e) => {
                    let has_index = view.lookup(index, 0).is_some();
                    let code = if e == OdError::ValueTooLong {
                        AbortCode::OutOfMemory.into()
                    } else {
                        od_error_to_abort(has_index, e)
                    };
                    SdoReadOutcome::Abort(code)
                }
            };
        }

        // 2. External objects (RFC §7.4): routed directly to hooks.external_read.
        if OD::HAS_EXTERNAL_OBJECTS && self.od.is_external(index, sub) {
            let obj = ObjectId::new(index, sub);
            return match self.hooks.external_read(self.ch, obj, offset, buf) {
                Ok(chunk) => SdoReadOutcome::Chunk {
                    chunk,
                    check_version: true,
                    snapshot: false,
                    stack_inline: false,
                },
                Err(abort) => SdoReadOutcome::Abort(abort),
            };
        }

        // 3. Application objects: on_sdo_read (on initiate) -> od.read_chunk.
        if is_initiate {
            match self
                .hooks
                .on_sdo_read(self.od, self.ch, ObjectId::new(index, sub))
            {
                ReadDisposition::Serve => {}
                ReadDisposition::Abort(abort) => return SdoReadOutcome::Abort(abort),
                ReadDisposition::Defer => return SdoReadOutcome::Defer,
            }
        }
        let policy = self.od.upload_policy(index, sub);
        match self.od.read_chunk(index, sub, offset, buf) {
            Ok(mut chunk) => {
                let (check_version, snapshot) = match policy {
                    UploadPolicy::Const => {
                        chunk.version = 0;
                        (false, false)
                    }
                    UploadPolicy::Versioned => {
                        if chunk.version == 0 {
                            chunk.version = *self.od_version;
                        }
                        (true, false)
                    }
                    UploadPolicy::Snapshot if OD::HAS_SNAPSHOT_UPLOADS => (false, true),
                    UploadPolicy::Snapshot => (false, false),
                };
                SdoReadOutcome::Chunk {
                    chunk,
                    check_version,
                    snapshot,
                    stack_inline: false,
                }
            }
            Err(e) => SdoReadOutcome::Abort(od_read_abort(self.od, index, e)),
        }
    }

    fn on_write_begin(
        &mut self,
        index: u16,
        sub: u8,
        total: Option<u32>,
    ) -> SdoWriteOutcome {
        if is_pdo_config_index(index) && self.nmt_state == NmtState::Operational {
            return SdoWriteOutcome::Abort(AbortCode::DataTransferDeviceState.into());
        }
        let view = self.composed_ref();
        let Some(meta) = view.lookup(index, sub) else {
            let has_index = view.lookup(index, 0).is_some();
            return SdoWriteOutcome::Abort(od_error_to_abort(has_index, OdError::NotFound));
        };
        if matches!(meta.access, AccessType::Ro | AccessType::Const) {
            return SdoWriteOutcome::Abort(AbortCode::ReadOnlyObject.into());
        }
        if let Some(len) = total {
            let len = len as usize;
            if let Some(expected) = meta.data_type.size() {
                if len > expected {
                    return SdoWriteOutcome::Abort(AbortCode::LengthTooHigh.into());
                }
                if len < expected {
                    return SdoWriteOutcome::Abort(AbortCode::LengthTooLow.into());
                }
            } else if let Some(max) = meta.max_size {
                if len > max as usize {
                    return SdoWriteOutcome::Abort(AbortCode::LengthTooHigh.into());
                }
            }
        }
        SdoWriteOutcome::Ok
    }

    fn on_write_end(
        &mut self,
        index: u16,
        sub: u8,
        data: &[u8],
        size_indicated: bool,
        crc_ok: bool,
    ) -> SdoWriteOutcome {
        let data = if !size_indicated {
            if let Some(expected) = self
                .composed_ref()
                .lookup(index, sub)
                .and_then(|m| m.data_type.size())
            {
                &data[..expected.min(data.len())]
            } else {
                data
            }
        } else {
            data
        };

        // 1. Stack objects: resolved synchronously through ComposedOdMut (never hooks/defer).
        let outcome = if is_stack_index(index) {
            let mut composed = ComposedOdMut {
                od: self.od,
                comm: self.comm,
                emcy: self.emcy,
                sync: self.sync_cfg,
                hb: self.hb,
                tpdo: self.tpdo,
                rpdo: self.rpdo,
                identity: self.identity,
                node_id: self.node_id,
                max_hb_monitors: MAX_HEARTBEAT_MONITORS,
                mode: WriteMode::Sdo {
                    nmt_state: self.nmt_state,
                },
                disabled_tpdo_cob: self.disabled_tpdo_cob,
                sync_dirty: self.sync_dirty,
                hb_dirty: self.hb_dirty,
            };
            let res = composed.write_entry(index, sub, data);
            self.disabled_tpdo_cob = composed.disabled_tpdo_cob;
            self.sync_dirty = composed.sync_dirty;
            self.hb_dirty = composed.hb_dirty;
            match res {
                Ok(()) => SdoWriteOutcome::Ok,
                Err(LocalWriteError::Abort(a)) => return SdoWriteOutcome::Abort(a),
                Err(LocalWriteError::NotFound) => {
                    let has_index = self.composed_ref().lookup(index, 0).is_some();
                    return SdoWriteOutcome::Abort(od_error_to_abort(has_index, OdError::NotFound));
                }
                Err(LocalWriteError::ReadOnlyStackObject(_)) => {
                    return SdoWriteOutcome::Abort(AbortCode::ReadOnlyObject.into());
                }
                Err(LocalWriteError::Od(e)) => {
                    let has_index = self.composed_ref().lookup(index, 0).is_some();
                    return SdoWriteOutcome::Abort(od_error_to_abort(has_index, e));
                }
            }
        } else if OD::HAS_EXTERNAL_OBJECTS && self.od.is_external(index, sub) {
            // 2. External objects (RFC §7.4): Begin -> Data -> End with single-abort guarantee.
            let obj = ObjectId::new(index, sub);
            if let Err(abort) = self
                .hooks
                .external_begin(self.ch, obj, Some(data.len() as u32))
            {
                return SdoWriteOutcome::Abort(abort);
            }
            if let Err(abort) = self.hooks.external_data(self.ch, obj, 0, data) {
                self.hooks
                    .external_abort(self.ch, obj, AbortReason::Rejected);
                return SdoWriteOutcome::Abort(abort);
            }
            return match self.hooks.external_end(self.ch, obj, crc_ok) {
                EndDisposition::Commit => SdoWriteOutcome::Ok,
                EndDisposition::Abort(abort) => {
                    self.hooks
                        .external_abort(self.ch, obj, AbortReason::Rejected);
                    SdoWriteOutcome::Abort(abort)
                }
                EndDisposition::Defer => SdoWriteOutcome::Defer {
                    external_tx_open: true,
                },
            };
        } else {
            // 3. Application objects: validate_write -> on_sdo_write -> od.write (RFC §5.3).
            if let Err(e) = self.od.validate_write(index, sub, data) {
                return SdoWriteOutcome::Abort(od_write_abort(self.od, index, sub, data.len(), e));
            }
            let req = SdoWriteReq {
                obj: ObjectId::new(index, sub),
                data,
            };
            match self.hooks.on_sdo_write(self.od, self.ch, &req) {
                WriteDisposition::Abort(abort) => return SdoWriteOutcome::Abort(abort),
                WriteDisposition::Defer => {
                    return SdoWriteOutcome::Defer {
                        external_tx_open: false,
                    };
                }
                WriteDisposition::Handled => return SdoWriteOutcome::Ok,
                WriteDisposition::Commit => match self.od.write(index, sub, data) {
                    Ok(()) => {
                        *self.od_version = self.od_version.wrapping_add(1);
                        SdoWriteOutcome::Ok
                    }
                    Err(e) => {
                        return SdoWriteOutcome::Abort(od_write_abort(
                            self.od,
                            index,
                            sub,
                            data.len(),
                            e,
                        ));
                    }
                },
            }
        };

        if self.event_queue.is_full() {
            let _ = self.event_queue.pop_front();
            *self.event_overflow_count = self.event_overflow_count.saturating_add(1);
        }
        let _ = self.event_queue.push_back(OdEvent {
            index,
            subindex: sub,
            source: OdEventSource::Sdo,
        });
        outcome
    }

    fn on_external_abort(&mut self, obj: ObjectId, reason: AbortReason) {
        self.hooks.external_abort(self.ch, obj, reason);
    }
}

/// Internal `ResetWriter` implementation used during `apply_reset` so `ResetCtx<'_, OD>`
/// carries no const generics.
struct NodeResetWriter<'a, OD: ObjectDictionary, const TPDO: usize, const RPDO: usize> {
    comm: &'a mut OD::Comm,
    emcy: &'a mut EmcyProducer,
    sync_cfg: &'a mut ScalarSyncConfig,
    sync: &'a mut SyncConsumer,
    sync_producer: &'a mut SyncProducer,
    sync_window: &'a mut SyncWindow,
    hb: &'a mut HeartbeatProducer,
    hb_monitors: &'a mut [Option<HeartbeatMonitor>; MAX_HEARTBEAT_MONITORS],
    tpdo: &'a mut TpdoEngine<TPDO>,
    rpdo: &'a mut RpdoEngine<RPDO>,
    identity: LssIdentity,
    node_id: NodeId,
}

impl<OD: ObjectDictionary, const TPDO: usize, const RPDO: usize> ResetWriter<OD>
    for NodeResetWriter<'_, OD, TPDO, RPDO>
{
    fn write_local(
        &mut self,
        od: &mut OD,
        index: u16,
        sub: u8,
        data: &[u8],
    ) -> Result<(), LocalWriteError> {
        let mut view = ComposedOdMut {
            od,
            comm: self.comm,
            emcy: self.emcy,
            sync: self.sync_cfg,
            hb: self.hb,
            tpdo: self.tpdo,
            rpdo: self.rpdo,
            identity: self.identity,
            node_id: self.node_id,
            max_hb_monitors: MAX_HEARTBEAT_MONITORS,
            mode: WriteMode::ResetReplay,
            disabled_tpdo_cob: None,
            sync_dirty: false,
            hb_dirty: false,
        };
        let res = view.write_entry(index, sub, data);
        let sync_dirty = view.sync_dirty;
        let hb_dirty = view.hb_dirty;
        if res.is_ok() {
            if sync_dirty {
                apply_sync_scalars(
                    self.sync_cfg,
                    self.sync,
                    self.sync_producer,
                    self.sync_window,
                );
            }
            if hb_dirty {
                sync_hb_monitors_from_comm(self.comm.hb_consumers(), self.hb_monitors, false);
            }
        }
        res
    }
}

fn apply_sync_scalars(
    cfg: &ScalarSyncConfig,
    sync: &mut SyncConsumer,
    sync_producer: &mut SyncProducer,
    sync_window: &mut SyncWindow,
) {
    let cob_id = cfg.cob_id().unwrap_or(SyncCobId::DEFAULT.cob_id);
    let produce = cfg.produces();
    sync.set_cob_id(cob_id);
    sync.set_counter_overflow(cfg.counter_overflow);
    sync_window.configure(cfg.window_us as u64);
    sync_producer.configure(
        if produce { cob_id } else { 0 },
        cfg.period_us as u64,
        cfg.counter_overflow,
    );
}

fn sync_hb_monitors_from_comm(
    consumers: &[u32],
    hb_monitors: &mut [Option<HeartbeatMonitor>; MAX_HEARTBEAT_MONITORS],
    preserve_monitor_state: bool,
) {
    for (slot, monitor_slot) in hb_monitors.iter_mut().enumerate() {
        let configured = consumers.get(slot).and_then(|&raw| {
            let time_ms = (raw & 0xFFFF) as u16;
            if time_ms == 0 {
                return None;
            }
            NodeId::new(((raw >> 16) & 0xFF) as u8).map(|node| (node, time_ms))
        });
        *monitor_slot = match (configured, monitor_slot.take()) {
            (Some((node, time)), Some(existing))
                if preserve_monitor_state
                    && existing.node_id() == node
                    && existing.timeout_ms() == time =>
            {
                Some(existing)
            }
            (Some((node, time)), Some(existing))
                if preserve_monitor_state && existing.node_id() == node =>
            {
                Some(HeartbeatMonitor::new(node, time).with_boot_count(existing.boot_count()))
            }
            (Some((node, time)), _) => Some(HeartbeatMonitor::new(node, time)),
            (None, _) => None,
        };
    }
}

impl<
    OD: ObjectDictionary,
    const TPDO: usize,
    const RPDO: usize,
    const SDO: usize,
    const EVT_QUEUE: usize,
> Node<OD, TPDO, RPDO, SDO, EVT_QUEUE>
{
    pub fn new(config: NodeConfig, od: OD) -> Self {
        const {
            assert!(
                TPDO == <OD::Comm as CommStorage>::TPDO,
                "Node TPDO const generic must match OD::Comm::TPDO"
            );
            assert!(
                RPDO == <OD::Comm as CommStorage>::RPDO,
                "Node RPDO const generic must match OD::Comm::RPDO"
            );
            assert!(
                SDO == <OD::Comm as CommStorage>::SDO,
                "Node SDO const generic must match OD::Comm::SDO"
            );
        }

        let d = &OD::COMM_DEFAULTS;
        let comm = OD::Comm::defaults(d);
        let sync_cfg = ScalarSyncConfig::from_defaults(d);
        assert!(
            crate::sync::is_supported_sync_cob_id(sync_cfg.cob_raw),
            "OD 0x1005 contains an invalid or unsupported SYNC COB-ID value ({:#010X})",
            sync_cfg.cob_raw
        );
        assert!(
            crate::sync::is_valid_sync_counter_overflow(sync_cfg.counter_overflow),
            "OD 0x1019 contains an invalid SYNC counter overflow value ({})",
            sync_cfg.counter_overflow
        );

        let hb_ms = match d.hb_producer {
            Some((ms, _)) => ms,
            None => config.heartbeat_interval_ms,
        };
        let mut emcy = EmcyProducer::new(config.node_id);
        if let Some((cob, _)) = d.emcy_cob_id {
            emcy.set_cob_id(cob);
        }
        if let Some((inh, _)) = d.emcy_inhibit_100us {
            emcy.set_inhibit_100us(inh);
        }

        assert!(
            validate_cob_id_plan(
                &comm,
                &sync_cfg,
                emcy.cob_id_source(),
                config.node_id,
                MAX_HEARTBEAT_MONITORS,
            ),
            "initial COB-ID configuration has a collision or invalid ID for node id {}",
            config.node_id.raw()
        );

        let mut node = Self {
            node_id: config.node_id,
            od,
            comm,
            sync_cfg,
            fallback_heartbeat_ms: config.heartbeat_interval_ms,
            nmt: NmtHandler::new(),
            sdo_server: SdoServer::new(),
            sdo_tx: PendingSdoTx::default(),
            extra_sdo: [const { SdoServer::new() }; SDO],
            extra_sdo_pending_tx: [PendingSdoTx::default(); SDO],
            tpdo: TpdoEngine::new(),
            rpdo: RpdoEngine::new(),
            sync: SyncConsumer::default_cob(),
            sync_producer: SyncProducer::new(),
            sync_window: SyncWindow::new(),
            pending_sync_tpdo: Vec::new(),
            sync_tpdo_last_attempt_us: None,
            heartbeat: HeartbeatProducer::new(config.node_id, hb_ms),
            hb_monitors: [const { None }; MAX_HEARTBEAT_MONITORS],
            hb_event_queue: Deque::new(),
            emcy,
            lss: LssSlave::new(config.identity, config.node_id.raw()),
            booted: false,
            auto_start: config.auto_start,
            pending_reset: Some(ResetCause::PowerOn),
            config_fault: None,
            od_version: 0,
            event_queue: Deque::new(),
            event_overflow_count: 0,
            reset_event: None,
            #[cfg(feature = "embassy")]
            event_signal: None,
        };
        apply_sync_scalars(
            &node.sync_cfg,
            &mut node.sync,
            &mut node.sync_producer,
            &mut node.sync_window,
        );
        sync_hb_monitors_from_comm(node.comm.hb_consumers(), &mut node.hb_monitors, false);
        assert!(
            crate::composed::validate_static_pdo_mappings(&node.composed_ref()).is_ok(),
            "initial PDO mapping configuration is invalid for node id {}",
            config.node_id.raw()
        );
        node
    }

    fn composed_ref(&self) -> ComposedOdRef<'_, OD> {
        ComposedOdRef {
            od: &self.od,
            comm: &self.comm,
            emcy: &self.emcy,
            sync: &self.sync_cfg,
            hb: &self.heartbeat,
            identity: self.lss.identity(),
            node_id: self.node_id,
        }
    }

    /// Persistent configuration fault from the most recent failed reset (`on_reset`
    /// returned `Err` or the post-reset COB-ID plan collided), RFC §10.4.
    ///
    /// While `Some`, the node remains in `Initialising`, withholds boot-up, and
    /// serves only LSS and NMT reset commands.
    pub fn config_fault(&self) -> Option<ResetError> {
        self.config_fault
    }

    /// Read any object (application or stack-owned) through the composed OD view (RFC §6.2).
    /// External objects (RFC §7.4) are SDO-only and refused here.
    pub fn read_local(&self, index: u16, subindex: u8, buf: &mut [u8]) -> Result<usize, OdError> {
        if !is_stack_index(index) && self.od.is_external(index, subindex) {
            return Err(OdError::Abort(SdoAbort::UNSUPPORTED_ACCESS));
        }
        self.composed_ref().read(index, subindex, buf)
    }

    /// Write any application object (ignoring wire `ro`) or configurable stack object
    /// (enforcing the full SDO commissioning & COB-ID plan rules), RFC §6.2.
    /// External objects (RFC §7.4) are SDO-only and refused here.
    pub fn write_local(
        &mut self,
        index: u16,
        subindex: u8,
        data: &[u8],
    ) -> Result<(), LocalWriteError> {
        if !is_stack_index(index) && self.od.is_external(index, subindex) {
            return Err(LocalWriteError::Abort(SdoAbort::UNSUPPORTED_ACCESS));
        }
        let mode = WriteMode::Local {
            nmt_state: self.nmt.state(),
        };
        let mut view = ComposedOdMut {
            od: &mut self.od,
            comm: &mut self.comm,
            emcy: &mut self.emcy,
            sync: &mut self.sync_cfg,
            hb: &mut self.heartbeat,
            tpdo: &mut self.tpdo,
            rpdo: &mut self.rpdo,
            identity: self.lss.identity(),
            node_id: self.node_id,
            max_hb_monitors: MAX_HEARTBEAT_MONITORS,
            mode,
            disabled_tpdo_cob: None,
            sync_dirty: false,
            hb_dirty: false,
        };
        let res = view.write_entry(index, subindex, data);
        let disabled_cob = view.disabled_tpdo_cob;
        let sync_dirty = view.sync_dirty;
        let hb_dirty = view.hb_dirty;
        if let Some(cob) = disabled_cob {
            self.pending_sync_tpdo.retain(|f| f.raw_id() != cob);
        }
        if res.is_ok() {
            if !is_stack_index(index) {
                self.od_version = self.od_version.wrapping_add(1);
            }
            if sync_dirty {
                apply_sync_scalars(
                    &self.sync_cfg,
                    &mut self.sync,
                    &mut self.sync_producer,
                    &mut self.sync_window,
                );
            }
            if hb_dirty {
                sync_hb_monitors_from_comm(self.comm.hb_consumers(), &mut self.hb_monitors, true);
            }
        }
        res
    }

    fn restore_scalars_from_defaults(&mut self) {
        let d = &OD::COMM_DEFAULTS;
        self.sync_cfg = ScalarSyncConfig::from_defaults(d);
        let emcy_cob = d
            .emcy_cob_id
            .map(|(c, _)| c)
            .unwrap_or(CobIdSource::NodeRelative {
                base: 0x080,
                flags: 0,
            });
        let emcy_inh = d.emcy_inhibit_100us.map(|(v, _)| v).unwrap_or(0);
        self.emcy.set_cob_id(emcy_cob);
        self.emcy.set_inhibit_100us(emcy_inh);
        let hb_ms = match d.hb_producer {
            Some((ms, _)) => ms,
            None => self.fallback_heartbeat_ms,
        };
        self.heartbeat.set_interval_ms(hb_ms);
    }

    /// Current producer heartbeat interval in ms (0 = disabled).
    pub fn heartbeat_interval_ms(&self) -> u16 {
        self.heartbeat.interval_ms()
    }

    /// Discard PDO work at the Operational exit boundary.
    fn leave_operational(&mut self) {
        self.rpdo.reset_deadline_monitoring();
        self.rpdo.discard_pending();
        self.tpdo.discard_sync_events();
        self.tpdo.discard_async_events();

        self.sync_window.reset();
        self.pending_sync_tpdo.clear();
        self.sync_tpdo_last_attempt_us = None;
    }

    pub fn sync_cob_id(&self) -> Option<u16> {
        self.sync.cob_id()
    }

    pub fn sync_length_errors(&self) -> u32 {
        self.sync.length_errors()
    }

    pub fn sync_period_us(&self) -> u64 {
        self.sync_producer.interval_us()
    }

    pub fn sync_window_us(&self) -> u64 {
        self.sync_window.length_us()
    }

    pub fn node_id(&self) -> NodeId {
        self.node_id
    }

    pub fn state(&self) -> NmtState {
        self.nmt.state()
    }

    pub const fn nmt_session(&self) -> NmtSession {
        self.nmt.session()
    }

    pub fn od(&self) -> &OD {
        &self.od
    }

    /// Returns a guard that provides mutable access to the application OD.
    ///
    /// On drop, compares the transmitted payload of each event-driven TPDO
    /// (through the composed view) and latches any TPDO whose bits changed.
    pub fn od_mut(&mut self) -> OdGuard<'_, OD, TPDO, RPDO, SDO, EVT_QUEUE> {
        let snapshot = core::array::from_fn(|slot| {
            let view = self.composed_ref();
            self.tpdo
                .event_payload(&self.comm, self.node_id, slot, &view)
        });
        OdGuard {
            node: self,
            snapshot,
        }
    }

    /// Mutable access to the application OD without TPDO snapshotting (RFC §5.1, §7.3).
    /// Bumps the OD version counter so active `Versioned` uploads detect concurrent mutations.
    pub fn od_mut_untracked(&mut self) -> &mut OD {
        self.od_version = self.od_version.wrapping_add(1);
        &mut self.od
    }

    // ---- Deferred SDO handles (RFC §8.2) ----

    fn sdo_server_ref(&self, ch: SdoCh) -> Option<&SdoServer> {
        if ch.0 == 0 {
            Some(&self.sdo_server)
        } else {
            self.extra_sdo.get((ch.0 - 1) as usize)
        }
    }

    fn sdo_server_mut(&mut self, ch: SdoCh) -> Option<&mut SdoServer> {
        if ch.0 == 0 {
            Some(&mut self.sdo_server)
        } else {
            self.extra_sdo.get_mut((ch.0 - 1) as usize)
        }
    }

    /// Claim and extract an `Unclaimed` deferred SDO operation on channel `ch` (RFC §8.2).
    pub fn take_deferred(&mut self, ch: SdoCh) -> Option<ClaimedSdo> {
        self.sdo_server_mut(ch)?.take_deferred(ch)
    }

    /// Borrow the buffered download bytes for a claimed deferred write (RFC §8.2).
    pub fn claimed_data(&self, claimed: &ClaimedSdo) -> Result<&[u8], Stale> {
        self.sdo_server_ref(claimed.ch)
            .ok_or(Stale)?
            .claimed_data(claimed)
    }

    /// True if `claimed` has been cancelled (`Draining`) or invalidated by reset (RFC §8.2).
    pub fn is_cancelled(&self, claimed: &ClaimedSdo) -> bool {
        self.sdo_server_ref(claimed.ch)
            .map(|s| s.is_cancelled(claimed))
            .unwrap_or(true)
    }

    /// Complete a claimed deferred SDO operation (RFC §8.2, §8.3).
    ///
    /// For deferred uploads (`Ok(())`), the server reads the current object value from
    /// the OD (recording `od_version` at completion time) and stages the initiate reply.
    pub fn complete_sdo(
        &mut self,
        claimed: ClaimedSdo,
        result: Result<(), SdoAbort>,
    ) -> Result<(), Stale> {
        let ch = claimed.ch;
        let od = &self.od;
        let od_version = self.od_version;
        let server = if ch.0 == 0 {
            &mut self.sdo_server
        } else {
            self.extra_sdo.get_mut((ch.0 - 1) as usize).ok_or(Stale)?
        };
        server.complete_deferred(claimed, result, 0, |index, sub, buf| {
            let Some(meta) = od.lookup(index, sub) else {
                return SdoReadOutcome::Abort(od_read_abort(od, index, OdError::NotFound));
            };
            if meta.access == AccessType::Wo {
                return SdoReadOutcome::Abort(AbortCode::WriteOnlyObject.into());
            }
            let policy = od.upload_policy(index, sub);
            match od.read_chunk(index, sub, 0, buf) {
                Ok(mut chunk) => {
                    let (check_version, snapshot) = match policy {
                        UploadPolicy::Const => {
                            chunk.version = 0;
                            (false, false)
                        }
                        UploadPolicy::Versioned => {
                            if chunk.version == 0 {
                                chunk.version = od_version;
                            }
                            (true, false)
                        }
                        UploadPolicy::Snapshot if OD::HAS_SNAPSHOT_UPLOADS => (false, true),
                    UploadPolicy::Snapshot => (false, false),
                    };
                    SdoReadOutcome::Chunk {
                        chunk,
                        check_version,
                        snapshot,
                        stack_inline: false,
                    }
                }
                Err(e) => SdoReadOutcome::Abort(od_read_abort(od, index, e)),
            }
        })
    }

    /// Release a claimed deferred SDO operation without completing it (aborts `0x0800_0020`, RFC §8.2).
    pub fn release(&mut self, claimed: ClaimedSdo) -> Result<(), Stale> {
        let ch = claimed.ch;
        self.sdo_server_mut(ch)
            .ok_or(Stale)?
            .release_deferred(claimed)
    }

    /// Current orthogonal operation state of SDO channel `ch` (RFC §8.3).
    pub fn sdo_op_state(&self, ch: SdoCh) -> Option<SdoOpState> {
        Some(self.sdo_server_ref(ch)?.op_state())
    }

    /// Take and clear the sticky `retried` flag on SDO channel `ch` (RFC §8.3).
    pub fn take_sdo_retried(&mut self, ch: SdoCh) -> bool {
        self.sdo_server_mut(ch)
            .map(|s| s.take_sticky_retried())
            .unwrap_or(false)
    }

    /// Take and clear the sticky `cancelled` flag on SDO channel `ch` (RFC §8.2, §8.3).
    pub fn take_sdo_cancelled(&mut self, ch: SdoCh) -> bool {
        self.sdo_server_mut(ch)
            .map(|s| s.take_sticky_cancelled())
            .unwrap_or(false)
    }

    pub fn tpdo_engine(&self) -> &TpdoEngine<TPDO> {
        &self.tpdo
    }

    pub fn tpdo_engine_mut(&mut self) -> &mut TpdoEngine<TPDO> {
        &mut self.tpdo
    }

    pub fn rpdo_engine(&self) -> &RpdoEngine<RPDO> {
        &self.rpdo
    }

    pub fn rpdo_engine_mut(&mut self) -> &mut RpdoEngine<RPDO> {
        &mut self.rpdo
    }

    /// Report an emergency error and set the corresponding register bits.
    /// Latches any event-driven TPDO that maps `0x1001:0` (RFC §6.5).
    pub fn set_error(&mut self, error_code: u16, register_bits: u8, vendor_data: &[u8]) {
        let before = self.emcy.error_register();
        self.emcy.set_error(error_code, register_bits, vendor_data);
        if self.emcy.error_register() != before {
            self.notify_changed(0x1001, 0);
        }
    }

    /// Clear error register bits. Latches any event-driven TPDO that maps `0x1001:0`.
    pub fn clear_error(&mut self, register_bits: u8) {
        let before = self.emcy.error_register();
        self.emcy.clear_error(register_bits);
        if self.emcy.error_register() != before {
            self.notify_changed(0x1001, 0);
        }
    }

    /// Clear all errors and send an error-reset EMCY.
    pub fn clear_all_errors(&mut self) {
        let before = self.emcy.error_register();
        self.emcy.clear_all();
        if self.emcy.error_register() != before {
            self.notify_changed(0x1001, 0);
        }
    }

    /// Current error register value (OD 0x1001).
    pub fn error_register(&self) -> u8 {
        self.emcy.error_register()
    }

    pub fn next_event(&mut self) -> Option<OdEvent> {
        self.event_queue.pop_front()
    }

    pub fn next_change(&mut self) -> Option<OD::Change>
    where
        OD: crate::od::OdChanges,
    {
        while let Some(evt) = self.event_queue.pop_front() {
            if let Some(change) = self.od.decode_event(evt) {
                return Some(change);
            }
        }
        None
    }

    /// Resolved COB-ID of the TPDO with the given CANopen number, if declared.
    pub fn tpdo_cob_id(&self, number: PdoNumber) -> Option<CobId> {
        let slot = self.comm.find_pdo_slot(PdoDir::Tx, number)?;
        let cob = self.comm.pdo(PdoDir::Tx, slot).cob.cob_id(self.node_id);
        if cob == 0 {
            None
        } else {
            CobId::new(cob)
        }
    }

    /// Resolved COB-ID of the RPDO with the given CANopen number, if declared.
    pub fn rpdo_cob_id(&self, number: PdoNumber) -> Option<CobId> {
        let slot = self.comm.find_pdo_slot(PdoDir::Rx, number)?;
        let cob = self.comm.pdo(PdoDir::Rx, slot).cob.cob_id(self.node_id);
        if cob == 0 {
            None
        } else {
            CobId::new(cob)
        }
    }

    /// Does the RPDO with the given CANopen number lack an in-deadline reception?
    pub fn rpdo_deadline_expired(&self, number: PdoNumber) -> bool {
        self.rpdo.deadline_expired(&self.comm, self.node_id, number)
    }

    /// Drain the next heartbeat-consumer event (0x1016 monitoring).
    ///
    /// Emitted for monitored nodes: monitoring started, remote NMT state
    /// change, remote reset (boot-up frame), timeout, and recovery. The stack
    /// only reports — reacting (e.g. EMCY 0x8130, stopping outputs) is
    /// application policy.
    pub fn next_heartbeat_event(&mut self) -> Option<HeartbeatEvent> {
        self.hb_event_queue.pop_front()
    }

    /// Level query for a monitored node's heartbeat (0x1016 consumer).
    ///
    /// `Disabled` if no 0x1016 entry monitors that node;
    /// `Waiting` until its first heartbeat arrives; use
    /// [`HeartbeatMonitorState::is_alive`] as the freshness ("valid") flag,
    /// analogous to [`rpdo_deadline_expired`](Self::rpdo_deadline_expired).
    pub fn heartbeat_status(&self, node: NodeId) -> HeartbeatMonitorState {
        self.hb_monitors
            .iter()
            .flatten()
            .find(|m| m.node_id() == node)
            .map(|m| m.state())
            .unwrap_or(HeartbeatMonitorState::Disabled)
    }

    /// Number of boot-up frames (NMT state `0x00`) received from a monitored
    /// node (0x1016 consumer), wrapping on overflow. Returns `None` if no
    /// 0x1016 entry monitors that node, or `Some(count)` otherwise (starting
    /// at `Some(0)` before any boot-up frame arrives).
    ///
    /// Unlike [`next_heartbeat_event`](Self::next_heartbeat_event), this is a
    /// non-destructive level query so multiple consumers can detect remote
    /// resets without stealing events from the shared queue.
    pub fn heartbeat_boot_count(&self, node: NodeId) -> Option<u32> {
        self.hb_monitors
            .iter()
            .flatten()
            .find(|m| m.node_id() == node)
            .map(|m| m.boot_count())
    }

    /// Number of events dropped due to event queue overflow (OD events and
    /// heartbeat-consumer events combined).
    ///
    /// When a queue is full, the oldest event is evicted to make room for the
    /// new one. This counter tracks how many events were lost. If this grows,
    /// increase `EVT_QUEUE` or drain events faster.
    pub fn events_dropped(&self) -> u32 {
        self.event_overflow_count
    }

    /// Number of EMCY frames discarded before transmission because more than
    /// four were pending (oldest dropped first).
    pub fn emcy_dropped(&self) -> u32 {
        self.emcy.dropped()
    }

    /// Request a CANopen-layer reset from the application (RFC §10.4).
    ///
    /// Marks the reset pending; the next [`process`](Self::process) call restores
    /// `OD::COMM_DEFAULTS`, invokes `NodeHooks::on_reset`, and sends boot-up only
    /// if the hook and post-reset COB-ID plan succeed.
    pub fn request_reset(&mut self, reset_type: ResetType) {
        self.nmt.reset();
        self.booted = false;
        self.pending_reset = Some(match reset_type {
            ResetType::Application => ResetCause::Application,
            ResetType::Communication => ResetCause::Communication,
        });
    }

    #[inline(never)]
    fn apply_reset(&mut self, cause: ResetCause, hooks: &mut impl NodeHooks<OD>) {
        if cause != ResetCause::PowerOn {
            self.reset_event = Some(match cause {
                ResetCause::Application => ResetType::Application,
                ResetCause::Communication => ResetType::Communication,
                ResetCause::PowerOn => unreachable!(),
            });
        }
        self.booted = false;
        self.config_fault = None;

        // 1. Reset all SDO channels, bumping generations and delivering external_abort(Reset).
        self.reset_all_sdo_channels(hooks);

        // 2. Reset runtime state.
        self.tpdo.reset_communication_state();
        self.rpdo.discard_pending();
        self.rpdo.reset_deadline_monitoring();
        self.sync.reset();
        self.sync_producer.reset();
        self.sync_window.reset();
        self.pending_sync_tpdo.clear();
        self.sync_tpdo_last_attempt_us = None;
        let clear_errors = !matches!(cause, ResetCause::Communication);
        self.emcy.reset(clear_errors);
        self.lss.reset_selection();

        // 3. Restore comm store and scalars from OD::COMM_DEFAULTS, and apply pending LSS node ID.
        self.comm.restore_defaults(&OD::COMM_DEFAULTS);
        self.restore_scalars_from_defaults();
        if let Some(new_id) = self.lss.take_pending_node_id() {
            self.node_id = new_id;
            self.emcy.set_node_id(new_id);
            self.heartbeat.set_node_id(new_id);
        }
        apply_sync_scalars(
            &self.sync_cfg,
            &mut self.sync,
            &mut self.sync_producer,
            &mut self.sync_window,
        );
        sync_hb_monitors_from_comm(self.comm.hb_consumers(), &mut self.hb_monitors, false);

        // 4. Invoke synchronous NodeHooks::on_reset for deployment replay and app reset.
        let hook_result = {
            let mut writer = NodeResetWriter {
                comm: &mut self.comm,
                emcy: &mut self.emcy,
                sync_cfg: &mut self.sync_cfg,
                sync: &mut self.sync,
                sync_producer: &mut self.sync_producer,
                sync_window: &mut self.sync_window,
                hb: &mut self.heartbeat,
                hb_monitors: &mut self.hb_monitors,
                tpdo: &mut self.tpdo,
                rpdo: &mut self.rpdo,
                identity: self.lss.identity(),
                node_id: self.node_id,
            };
            let mut ctx = ResetCtx::new(cause, self.node_id, &mut self.od, &mut writer);
            hooks.on_reset(cause, &mut ctx)
        };

        if let Err(err) = hook_result {
            self.config_fault = Some(err);
        } else if !validate_cob_id_plan(
            &self.comm,
            &self.sync_cfg,
            self.emcy.cob_id_source(),
            self.node_id,
            MAX_HEARTBEAT_MONITORS,
        ) {
            self.config_fault = Some(ResetError::PlanCollision);
        }

        #[cfg(feature = "embassy")]
        if let Some(signal) = self.event_signal {
            signal.signal(());
        }
    }

    pub fn take_reset_event(&mut self) -> Option<ResetType> {
        self.reset_event.take()
    }

    pub fn notify_changed(&mut self, index: u16, subindex: u8) {
        self.tpdo
            .notify_changed(&self.comm, self.node_id, index, subindex);
    }

    #[cfg(feature = "embassy")]
    pub fn set_event_signal(&mut self, signal: &'static OdEventSignal) {
        self.event_signal = Some(signal);
    }

    fn extra_sdo_rx(&self, i: usize) -> u16 {
        self.comm
            .sdo_servers()
            .get(i)
            .map(|s| s.cob_rx.cob_id(self.node_id))
            .unwrap_or(0)
    }

    fn extra_sdo_tx(&self, i: usize) -> u16 {
        self.comm
            .sdo_servers()
            .get(i)
            .map(|s| s.cob_tx.cob_id(self.node_id))
            .unwrap_or(0)
    }

    /// Main processing function (Phase 2a.1 transitional entry point; replaced by
    /// `on_rx` / `advance` / `poll_transmit` in Phase 2b).
    pub fn process(
        &mut self,
        transport: &mut impl embedded_can::nb::Can<Frame = CanFrame>,
        clock: &impl Clock,
        hooks: &mut impl NodeHooks<OD>,
    ) {
        let now = clock.now_us();

        // Run any pending reset (including initial PowerOn) before boot-up or service.
        if let Some(cause) = self.pending_reset.take() {
            self.apply_reset(cause, hooks);
        }

        // If the last reset failed, stay Initialising: no boot-up, no PDO/SDO/SYNC/EMCY/HB.
        // Only LSS and NMT reset commands are served (RFC §10.4).
        if self.config_fault.is_some() {
            loop {
                match transport.receive() {
                    Ok(frame) => self.dispatch_faulted_frame(&frame, transport, hooks),
                    Err(nb::Error::WouldBlock) | Err(nb::Error::Other(_)) => break,
                }
            }
            if self.config_fault.is_some() {
                return;
            }
        }

        // Boot sequence
        if !self.booted {
            let boot_frame = self.heartbeat.send_boot(now);
            if let Err(nb::Error::WouldBlock) = transport.transmit(&boot_frame) {
                return;
            }
            self.booted = true;
            self.nmt.boot_complete();
            if self.auto_start {
                self.nmt
                    .process_command(NmtCommand::StartRemoteNode, 0, self.node_id);
            }
        }

        // Deliver any queued external aborts from hook-free complete_sdo(Err) / release (§7.4).
        self.flush_pending_external_aborts(hooks);

        // Expire stale SDO work before accepting requests.
        self.sdo_tx.begin_poll(&mut self.sdo_server, now);
        for i in 0..SDO {
            self.extra_sdo_pending_tx[i].begin_poll(&mut self.extra_sdo[i], now);
        }

        // Drain incoming frames
        loop {
            match transport.receive() {
                Ok(frame) => {
                    if self.config_fault.is_some() {
                        self.dispatch_faulted_frame(&frame, transport, hooks);
                    } else {
                        self.dispatch_frame(&frame, transport, now, hooks);
                    }
                }
                Err(nb::Error::WouldBlock) | Err(nb::Error::Other(_)) => break,
            }
        }

        if self.config_fault.is_some() {
            return;
        }

        // Service SDO TX slots (deferred completions, timeout aborts, streaming block uploads)
        self.service_sdo_channel(SdoServerSel::Default, transport, now, hooks);
        for i in 0..SDO {
            self.service_sdo_channel(SdoServerSel::Extra(i), transport, now, hooks);
        }

        // SYNC production
        if self.booted && self.nmt.state() != NmtState::Stopped {
            if let Some(sync_frame) = self.sync_producer.poll(now) {
                if transport.transmit(&sync_frame).is_ok() {
                    self.sync_producer.confirm_sent(now);
                    self.handle_sync(transport, now, hooks);
                }
            }
        }

        self.retry_pending_sync_tpdo(transport, now);

        // RPDO deadline monitoring
        if self.nmt.state() == NmtState::Operational {
            let mut expired = Vec::<PdoNumber, RPDO>::new();
            self.rpdo
                .check_deadlines(&self.comm, self.node_id, now, &mut expired);
            for &number in &expired {
                if self.event_queue.is_full() {
                    let _ = self.event_queue.pop_front();
                    self.event_overflow_count = self.event_overflow_count.saturating_add(1);
                }
                let _ = self.event_queue.push_back(OdEvent {
                    index: 0x1400 + number.od_offset(),
                    subindex: 0,
                    source: crate::od::OdEventSource::RpdoDeadline,
                });
            }
        } else {
            self.leave_operational();
        }

        // Periodic heartbeat
        if self.booted {
            if let Some(hb) = self.heartbeat.pending(now, self.nmt.state()) {
                if transport.transmit(&hb).is_ok() {
                    self.heartbeat.confirm_sent(now);
                }
            }
        }

        // Heartbeat consumer timeouts
        for monitor in self.hb_monitors.iter_mut().flatten() {
            if let Some(evt) = monitor.check_timeout(now) {
                if self.hb_event_queue.is_full() {
                    let _ = self.hb_event_queue.pop_front();
                    self.event_overflow_count = self.event_overflow_count.saturating_add(1);
                }
                let _ = self.hb_event_queue.push_back(evt);
            }
        }

        // EMCY (respects 0x1014 valid bit and 0x1015 inhibit time)
        if self.booted
            && matches!(
                self.nmt.state(),
                NmtState::PreOperational | NmtState::Operational
            )
        {
            while self.emcy.can_transmit(now) {
                let Some(emcy_frame) = self.emcy.peek_pending() else {
                    break;
                };
                if transport.transmit(&emcy_frame).is_err() {
                    break;
                }
                self.emcy.take_pending();
                self.emcy.confirm_sent(now);
            }
        }

        // TPDO event timers + dirty-triggered sends (through composed view so 0x1001 works)
        if self.nmt.state() == NmtState::Operational {
            let view = ComposedOdRef {
                od: &self.od,
                comm: &self.comm,
                emcy: &self.emcy,
                sync: &self.sync_cfg,
                hb: &self.heartbeat,
                identity: self.lss.identity(),
                node_id: self.node_id,
            };
            self.tpdo
                .poll_with(&self.comm, self.node_id, &view, now, |frame| {
                    transport.transmit(frame).is_ok()
                });
        }

        #[cfg(feature = "embassy")]
        if !self.event_queue.is_empty() || !self.hb_event_queue.is_empty() {
            if let Some(signal) = self.event_signal {
                signal.signal(());
            }
        }
    }

    #[inline(never)]
    fn handle_lss_frame(
        &mut self,
        frame: &CanFrame,
        transport: &mut impl embedded_can::nb::Can<Frame = CanFrame>,
    ) {
        if let Some(resp) = self.lss.process_with_validator(frame, |candidate| {
            validate_lss_candidate_node_id::<OD>(candidate, MAX_HEARTBEAT_MONITORS)
        }) {
            let _ = transport.transmit(&resp);
        }
    }

    fn dispatch_faulted_frame(
        &mut self,
        frame: &CanFrame,
        transport: &mut impl embedded_can::nb::Can<Frame = CanFrame>,
        hooks: &mut impl NodeHooks<OD>,
    ) {
        if frame.raw_id() == crate::lss::LSS_REQUEST_COB {
            self.handle_lss_frame(frame, transport);
            return;
        }
        if frame.raw_id() == CobId::nmt().raw() && frame.raw_dlc() == 2 {
            let data = frame.data();
            let target = data[1];
            if target != 0 && target != self.node_id.raw() {
                return;
            }
            if let Some(cmd) = NmtCommand::from_byte(data[0]) {
                match cmd {
                    NmtCommand::ResetNode => {
                        self.nmt.reset();
                        self.apply_reset(ResetCause::Application, hooks);
                    }
                    NmtCommand::ResetCommunication => {
                        self.nmt.reset();
                        self.apply_reset(ResetCause::Communication, hooks);
                    }
                    _ => {}
                }
            }
        }
    }

    fn flush_pending_external_aborts(&mut self, hooks: &mut impl NodeHooks<OD>) {
        if let Some((obj, reason)) = self.sdo_server.take_pending_external_abort() {
            hooks.external_abort(SdoCh(0), obj, reason);
        }
        for i in 0..SDO {
            if let Some((obj, reason)) = self.extra_sdo[i].take_pending_external_abort() {
                hooks.external_abort(SdoCh((i + 1) as u8), obj, reason);
            }
        }
    }

    fn reset_all_sdo_channels(&mut self, hooks: &mut impl NodeHooks<OD>) {
        self.sdo_server
            .on_reset(|obj, reason| hooks.external_abort(SdoCh(0), obj, reason));
        self.sdo_tx = PendingSdoTx::default();
        for i in 0..SDO {
            let ch = SdoCh((i + 1) as u8);
            self.extra_sdo[i].on_reset(|obj, reason| hooks.external_abort(ch, obj, reason));
            self.extra_sdo_pending_tx[i] = PendingSdoTx::default();
        }
    }

    fn stop_all_sdo_channels(&mut self, hooks: &mut impl NodeHooks<OD>) {
        self.sdo_server
            .on_nmt_stop(|obj, reason| hooks.external_abort(SdoCh(0), obj, reason));
        self.sdo_tx = PendingSdoTx::default();
        for i in 0..SDO {
            let ch = SdoCh((i + 1) as u8);
            self.extra_sdo[i].on_nmt_stop(|obj, reason| hooks.external_abort(ch, obj, reason));
            self.extra_sdo_pending_tx[i] = PendingSdoTx::default();
        }
    }

    fn service_sdo_channel(
        &mut self,
        sel: SdoServerSel,
        transport: &mut impl embedded_can::nb::Can<Frame = CanFrame>,
        now: u64,
        hooks: &mut impl NodeHooks<OD>,
    ) {
        let (ch, resp_cob) = match sel {
            SdoServerSel::Default => (SdoCh(0), CobId::sdo_tx(self.node_id).raw()),
            SdoServerSel::Extra(i) => (SdoCh((i + 1) as u8), self.extra_sdo_tx(i)),
        };
        let mut host = NodeSdoHost {
            ch,
            od: &mut self.od,
            comm: &mut self.comm,
            emcy: &mut self.emcy,
            sync_cfg: &mut self.sync_cfg,
            hb: &mut self.heartbeat,
            tpdo: &mut self.tpdo,
            rpdo: &mut self.rpdo,
            identity: self.lss.identity(),
            node_id: self.node_id,
            nmt_state: self.nmt.state(),
            od_version: &mut self.od_version,
            event_queue: &mut self.event_queue,
            event_overflow_count: &mut self.event_overflow_count,
            hooks,
            disabled_tpdo_cob: None,
            sync_dirty: false,
            hb_dirty: false,
        };
        match sel {
            SdoServerSel::Default => self.sdo_tx.service(
                &mut self.sdo_server,
                &mut host,
                resp_cob,
                transport,
                now,
            ),
            SdoServerSel::Extra(i) => self.extra_sdo_pending_tx[i].service(
                &mut self.extra_sdo[i],
                &mut host,
                resp_cob,
                transport,
                now,
            ),
        }
    }

    #[inline(never)]
    fn handle_sdo_request(
        &mut self,
        sel: SdoServerSel,
        frame: &CanFrame,
        transport: &mut impl embedded_can::nb::Can<Frame = CanFrame>,
        now: u64,
        hooks: &mut impl NodeHooks<OD>,
    ) {
        if !matches!(
            self.nmt.state(),
            NmtState::PreOperational | NmtState::Operational
        ) || frame.raw_dlc() != 8
        {
            return;
        }
        let req: [u8; 8] = frame.data().try_into().unwrap();
        let (ch, resp_cob) = match sel {
            SdoServerSel::Default => (SdoCh(0), CobId::sdo_tx(self.node_id).raw()),
            SdoServerSel::Extra(i) => (SdoCh((i + 1) as u8), self.extra_sdo_tx(i)),
        };

        // Any abort or fresh initiate discards a pending refused block-upload segment.
        let ccs = req[0] >> 5;
        let is_initiate_or_abort = req[0] == 0x80
            || matches!(ccs, 1 | 2)
            || (ccs == 6 && (req[0] & 0x01) == 0)
            || (ccs == 5 && (req[0] & 0x03) == 0);
        if is_initiate_or_abort {
            match sel {
                SdoServerSel::Default => self.sdo_tx.block_frame = None,
                SdoServerSel::Extra(i) => self.extra_sdo_pending_tx[i].block_frame = None,
            }
        }

        let state = self.nmt.state();
        let mut host = NodeSdoHost {
            ch,
            od: &mut self.od,
            comm: &mut self.comm,
            emcy: &mut self.emcy,
            sync_cfg: &mut self.sync_cfg,
            hb: &mut self.heartbeat,
            tpdo: &mut self.tpdo,
            rpdo: &mut self.rpdo,
            identity: self.lss.identity(),
            node_id: self.node_id,
            nmt_state: state,
            od_version: &mut self.od_version,
            event_queue: &mut self.event_queue,
            event_overflow_count: &mut self.event_overflow_count,
            hooks,
            disabled_tpdo_cob: None,
            sync_dirty: false,
            hb_dirty: false,
        };

        let _ = match sel {
            SdoServerSel::Default => self.sdo_server.process_frame(&req, &mut host, now),
            SdoServerSel::Extra(i) => self.extra_sdo[i].process_frame(&req, &mut host, now),
        };

        let disabled_cob = host.disabled_tpdo_cob;
        let sync_dirty = host.sync_dirty;
        let hb_dirty = host.hb_dirty;

        if let Some(cob) = disabled_cob {
            self.pending_sync_tpdo.retain(|f| f.raw_id() != cob);
        }

        match sel {
            SdoServerSel::Default => {
                if !self.sdo_server.is_block_upload_active() {
                    self.sdo_tx.block_frame = None;
                }
                self.sdo_tx
                    .flush_reply_slot(&mut self.sdo_server, resp_cob, transport, now);
            }
            SdoServerSel::Extra(i) => {
                if !self.extra_sdo[i].is_block_upload_active() {
                    self.extra_sdo_pending_tx[i].block_frame = None;
                }
                self.extra_sdo_pending_tx[i].flush_reply_slot(
                    &mut self.extra_sdo[i],
                    resp_cob,
                    transport,
                    now,
                );
            }
        }

        if sync_dirty {
            apply_sync_scalars(
                &self.sync_cfg,
                &mut self.sync,
                &mut self.sync_producer,
                &mut self.sync_window,
            );
        }
        if hb_dirty {
            sync_hb_monitors_from_comm(self.comm.hb_consumers(), &mut self.hb_monitors, true);
        }
    }

    fn retry_pending_sync_tpdo(
        &mut self,
        transport: &mut impl embedded_can::nb::Can<Frame = CanFrame>,
        now: u64,
    ) {
        if self.pending_sync_tpdo.is_empty() {
            return;
        }
        if self.nmt.state() != NmtState::Operational || !self.sync_window.allows_transmit(now) {
            self.pending_sync_tpdo.clear();
            self.sync_tpdo_last_attempt_us = None;
            return;
        }
        if self.sync_tpdo_last_attempt_us == Some(now) {
            return;
        }
        self.sync_tpdo_last_attempt_us = Some(now);

        let mut refused = Vec::<CanFrame, TPDO>::new();
        for frame in &self.pending_sync_tpdo {
            if transport.transmit(frame).is_err() {
                let _ = refused.push(*frame);
            }
        }
        self.pending_sync_tpdo = refused;
        if self.pending_sync_tpdo.is_empty() {
            self.sync_tpdo_last_attempt_us = None;
        }
    }

    #[inline(never)]
    fn handle_sync(
        &mut self,
        transport: &mut impl embedded_can::nb::Can<Frame = CanFrame>,
        now: u64,
        hooks: &mut impl NodeHooks<OD>,
    ) {
        if self.nmt.state() != NmtState::Operational {
            return;
        }

        self.pending_sync_tpdo.clear();
        self.sync_window.open(now);
        self.sync_tpdo_last_attempt_us = Some(now);

        let (dropped, any_written) =
            self.rpdo
                .on_sync_with_hooks(&self.comm, &mut self.od, &mut self.event_queue, hooks);
        if any_written {
            self.od_version = self.od_version.wrapping_add(1);
        }
        self.event_overflow_count = self.event_overflow_count.saturating_add(dropped);

        let view = ComposedOdRef {
            od: &self.od,
            comm: &self.comm,
            emcy: &self.emcy,
            sync: &self.sync_cfg,
            hb: &self.heartbeat,
            identity: self.lss.identity(),
            node_id: self.node_id,
        };
        let mut out = Vec::<CanFrame, TPDO>::new();
        self.tpdo.on_sync(&self.comm, self.node_id, &view, &mut out);
        for f in &out {
            if transport.transmit(f).is_err() {
                let _ = self.pending_sync_tpdo.push(*f);
            }
        }
        if self.pending_sync_tpdo.is_empty() {
            self.sync_tpdo_last_attempt_us = None;
        }
    }

    fn process_rpdo_frame(
        &mut self,
        frame: &CanFrame,
        now: u64,
        hooks: &mut impl NodeHooks<OD>,
    ) {
        if self.nmt.state() == NmtState::Operational {
            let (_, dropped, any_written) = self.rpdo.on_frame_with_hooks(
                &self.comm,
                self.node_id,
                frame,
                now,
                &mut self.od,
                &mut self.event_queue,
                hooks,
            );
            if any_written {
                self.od_version = self.od_version.wrapping_add(1);
            }
            self.event_overflow_count = self.event_overflow_count.saturating_add(dropped);
        }
    }

    fn dispatch_frame(
        &mut self,
        frame: &CanFrame,
        transport: &mut impl embedded_can::nb::Can<Frame = CanFrame>,
        now: u64,
        hooks: &mut impl NodeHooks<OD>,
    ) {
        for i in 0..SDO {
            if self.extra_sdo_rx(i) == frame.raw_id() {
                self.handle_sdo_request(SdoServerSel::Extra(i), frame, transport, now, hooks);
                return;
            }
        }

        if self.sync.cob_id() == Some(frame.raw_id()) {
            if self.sync.process(frame).is_some() {
                self.handle_sync(transport, now, hooks);
            }
            return;
        }

        if frame.raw_id() == CobId::nmt().raw() {
            if frame.raw_dlc() == 2 {
                let data = frame.data();
                if let Some(cmd) = NmtCommand::from_byte(data[0]) {
                    let transition = self.nmt.process_command(cmd, data[1], self.node_id);
                    match transition {
                        NmtTransition::ResetApplication => {
                            self.apply_reset(ResetCause::Application, hooks)
                        }
                        NmtTransition::ResetCommunication => {
                            self.apply_reset(ResetCause::Communication, hooks)
                        }
                        NmtTransition::StateChanged
                            if self.nmt.state() != NmtState::Operational =>
                        {
                            self.leave_operational();
                            if self.nmt.state() == NmtState::Stopped {
                                self.stop_all_sdo_channels(hooks);
                            }
                        }
                        _ => {}
                    }
                }
            }
            return;
        }

        if frame.raw_id() == CobId::sdo_rx(self.node_id).raw() {
            self.handle_sdo_request(SdoServerSel::Default, frame, transport, now, hooks);
            return;
        }

        if frame.raw_id() == crate::lss::LSS_REQUEST_COB {
            self.handle_lss_frame(frame, transport);
            return;
        }

        let heartbeat_monitor = if frame.raw_dlc() == 1 {
            self.hb_monitors
                .iter_mut()
                .flatten()
                .find(|monitor| CobId::heartbeat(monitor.node_id()).raw() == frame.raw_id())
        } else {
            None
        };
        if let Some(monitor) = heartbeat_monitor {
            let mut events = HeartbeatEventBuf::new();
            let remote = monitor.node_id();
            monitor.process(remote, frame.data()[0], now, &mut events);
            for evt in events {
                if self.hb_event_queue.is_full() {
                    let _ = self.hb_event_queue.pop_front();
                    self.event_overflow_count = self.event_overflow_count.saturating_add(1);
                }
                let _ = self.hb_event_queue.push_back(evt);
            }
            return;
        }

        self.process_rpdo_frame(frame, now, hooks);
    }
}

/// RAII guard for mutable OD access with automatic change detection.
pub struct OdGuard<
    'a,
    OD: ObjectDictionary,
    const TPDO: usize,
    const RPDO: usize,
    const SDO: usize,
    const EVT_QUEUE: usize,
> {
    node: &'a mut Node<OD, TPDO, RPDO, SDO, EVT_QUEUE>,
    snapshot: [Option<u64>; TPDO],
}

impl<
    OD: ObjectDictionary,
    const TPDO: usize,
    const RPDO: usize,
    const SDO: usize,
    const EVT_QUEUE: usize,
> core::ops::Deref for OdGuard<'_, OD, TPDO, RPDO, SDO, EVT_QUEUE>
{
    type Target = OD;
    fn deref(&self) -> &OD {
        &self.node.od
    }
}

impl<
    OD: ObjectDictionary,
    const TPDO: usize,
    const RPDO: usize,
    const SDO: usize,
    const EVT_QUEUE: usize,
> core::ops::DerefMut for OdGuard<'_, OD, TPDO, RPDO, SDO, EVT_QUEUE>
{
    fn deref_mut(&mut self) -> &mut OD {
        &mut self.node.od
    }
}

impl<
    OD: ObjectDictionary,
    const TPDO: usize,
    const RPDO: usize,
    const SDO: usize,
    const EVT_QUEUE: usize,
> Drop for OdGuard<'_, OD, TPDO, RPDO, SDO, EVT_QUEUE>
{
    fn drop(&mut self) {
        self.node.od_version = self.node.od_version.wrapping_add(1);
        let node_id = self.node.node_id;
        for (slot, previous) in self.snapshot.iter().enumerate() {
            let current = {
                let view = self.node.composed_ref();
                self.node
                    .tpdo
                    .event_payload(&self.node.comm, node_id, slot, &view)
            };
            if current != *previous {
                self.node
                    .tpdo
                    .latch_slot_event(&self.node.comm, node_id, slot);
            }
        }
    }
}

/// A [`Node`] in a `static`, shared between the protocol task and application
/// code. Wraps the `Mutex<RefCell<Option<Node>>>` and OD event signal pattern
/// that Embassy firmware otherwise spells out at every access.
///
/// ```ignore
/// static NODE: SharedNode<MyOd, 1, 1> = SharedNode::new();
///
/// // Setup:
/// NODE.init(node);
///
/// // Anywhere:
/// NODE.with(|node| node.od_mut().button = 1);
///
/// // Async task:
/// NODE.wait_for_change().await;
/// ```
#[cfg(feature = "embassy")]
pub struct SharedNode<
    OD: ObjectDictionary,
    const TPDO: usize = 4,
    const RPDO: usize = 4,
    const SDO: usize = 0,
    const EVT_QUEUE: usize = 16,
> {
    inner: embassy_sync::blocking_mutex::Mutex<
        embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
        core::cell::RefCell<Option<Node<OD, TPDO, RPDO, SDO, EVT_QUEUE>>>,
    >,
    event_signal: OdEventSignal,
}

#[cfg(feature = "embassy")]
impl<
    OD: ObjectDictionary,
    const TPDO: usize,
    const RPDO: usize,
    const SDO: usize,
    const EVT_QUEUE: usize,
> SharedNode<OD, TPDO, RPDO, SDO, EVT_QUEUE>
{
    pub const fn new() -> Self {
        Self {
            inner: embassy_sync::blocking_mutex::Mutex::new(core::cell::RefCell::new(None)),
            event_signal: OdEventSignal::new(),
        }
    }

    /// Store the node. Call once during setup, before any `with()`.
    ///
    /// `SharedNode` installs its internal OD event signal before storing the
    /// node, so application code can await [`wait_for_change`](Self::wait_for_change)
    /// without wiring a separate static signal by hand.
    pub fn init(&'static self, mut node: Node<OD, TPDO, RPDO, SDO, EVT_QUEUE>) {
        node.set_event_signal(&self.event_signal);
        self.inner.lock(|cell| {
            cell.borrow_mut().replace(node);
        });
    }

    /// Wait for a notification that the node has protocol events or a reset.
    ///
    /// Drain the event queues and call [`Node::take_reset_event`] after waking.
    pub async fn wait_for_change(&'static self) {
        self.event_signal.wait().await;
    }

    /// Run `f` with exclusive access to the node (inside a critical section —
    /// keep it short).
    ///
    /// Panics if called before [`init`](Self::init).
    pub fn with<R>(&self, f: impl FnOnce(&mut Node<OD, TPDO, RPDO, SDO, EVT_QUEUE>) -> R) -> R {
        self.inner.lock(|cell| {
            let mut borrow = cell.borrow_mut();
            let node = borrow
                .as_mut()
                .expect("SharedNode::with() called before init()");
            f(node)
        })
    }
}

#[cfg(feature = "embassy")]
impl<
    OD: ObjectDictionary,
    const TPDO: usize,
    const RPDO: usize,
    const SDO: usize,
    const EVT_QUEUE: usize,
> Default for SharedNode<OD, TPDO, RPDO, SDO, EVT_QUEUE>
{
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::comm::{
        CobIdSource, CommDefaults, FixedCommStorage, MappingKindDefault, PdoDefault,
        SdoServerParams,
    };
    use crate::datatypes::DataType;
    use crate::hooks::{NodeHooks, ResetCause, ResetCtx, ResetError};
    use crate::lss::LssIdentity;
    use crate::od::*;
    use crate::pdo::PdoMapping;
    use crate::transport::MailboxTransport;

    struct MinimalOd {
        device_type: u32,
    }

    static MINIMAL_META: &[OdEntryMeta] = &[OdEntryMeta {
        index: 0x1000,
        subindex: 0,
        data_type: DataType::U32,
        access: AccessType::Ro,
        pdo_mappable: false,
        name: "device_type",
        max_size: None,
    }];

    impl ObjectDictionary for MinimalOd {
        type Comm = FixedCommStorage<0, 0, 0, 0, 0>;

        fn lookup(&self, index: u16, subindex: u8) -> Option<&'static OdEntryMeta> {
            MINIMAL_META
                .iter()
                .find(|e| e.index == index && e.subindex == subindex)
        }
        fn read(&self, index: u16, subindex: u8, buf: &mut [u8]) -> Result<usize, OdError> {
            match (index, subindex) {
                (0x1000, 0) => {
                    buf[..4].copy_from_slice(&self.device_type.to_le_bytes());
                    Ok(4)
                }
                _ => Err(OdError::NotFound),
            }
        }
        fn write(&mut self, _: u16, _: u8, _: &[u8]) -> Result<(), OdError> {
            Err(OdError::ReadOnly)
        }
        fn sub_count(&self, _: u16) -> Option<u8> {
            Some(0)
        }
    }

    struct TestClock(u64);
    impl Clock for TestClock {
        fn now_us(&self) -> u64 {
            self.0
        }
    }

    #[test]
    fn node_boots_and_sends_heartbeat() {
        let config = NodeConfig {
            node_id: NodeId::new(1).unwrap(),
            heartbeat_interval_ms: 100,
            auto_start: false,
            identity: LssIdentity::default(),
        };
        let od = MinimalOd { device_type: 0x191 };
        let mut node: Node<MinimalOd, 0, 0> = Node::new(config, od);
        let mut transport = MailboxTransport::<16, 16>::new();

        // First process: should send boot heartbeat
        node.process(&mut transport, &TestClock(0), &mut ());

        let frame = transport.next_to_transmit().unwrap();
        assert_eq!(frame.raw_id(), 0x701); // heartbeat for node 1
        assert_eq!(frame.data()[0], 0x00); // Initializing state in boot message

        assert_eq!(node.state(), NmtState::PreOperational);
    }

    #[test]
    fn boot_waits_for_transmit_acceptance() {
        use embedded_can::nb::Can;
        let config = NodeConfig {
            node_id: NodeId::new(1).unwrap(),
            heartbeat_interval_ms: 100,
            auto_start: false,
            identity: LssIdentity::default(),
        };
        let od = MinimalOd { device_type: 0x191 };
        let mut node: Node<MinimalOd, 0, 0> = Node::new(config, od);
        let mut transport = MailboxTransport::<1, 16>::new();
        let filler = CanFrame::new(0x123, &[]).unwrap();
        transport.transmit(&filler).unwrap();

        node.process(&mut transport, &TestClock(0), &mut ());
        assert_eq!(
            node.state(),
            NmtState::Initializing,
            "boot-up frame was refused"
        );

        assert_eq!(transport.next_to_transmit().unwrap().raw_id(), 0x123);
        node.process(&mut transport, &TestClock(1_000), &mut ());
        let boot = transport.next_to_transmit().expect("boot-up frame retried");
        assert_eq!((boot.raw_id(), boot.data()), (0x701, &[0x00][..]));
        assert_eq!(node.state(), NmtState::PreOperational);
    }

    #[test]
    fn node_responds_to_nmt_and_sdo() {
        let config = NodeConfig {
            node_id: NodeId::new(1).unwrap(),
            heartbeat_interval_ms: 0, // disabled for this test
            auto_start: false,
            identity: LssIdentity::default(),
        };
        let od = MinimalOd { device_type: 0x191 };
        let mut node: Node<MinimalOd, 0, 0> = Node::new(config, od);
        let mut transport = MailboxTransport::<16, 16>::new();

        // Boot
        node.process(&mut transport, &TestClock(0), &mut ());
        let _ = transport.next_to_transmit(); // drain boot heartbeat

        // Send NMT start
        let nmt_frame = CanFrame::new(0x000, &[0x01, 0x01]).unwrap(); // Start node 1
        transport.store_received(nmt_frame).unwrap();
        node.process(&mut transport, &TestClock(1000), &mut ());
        assert_eq!(node.state(), NmtState::Operational);

        // Send SDO upload request for 0x1000:0
        let sdo_req = CanFrame::new(0x601, &[0x40, 0x00, 0x10, 0x00, 0, 0, 0, 0]).unwrap();
        transport.store_received(sdo_req).unwrap();
        node.process(&mut transport, &TestClock(2000), &mut ());

        let resp = transport.next_to_transmit().unwrap();
        assert_eq!(resp.raw_id(), 0x581); // SDO response from node 1
                                          // Check expedited upload response contains device_type
        assert_eq!(&resp.data()[4..8], &0x191u32.to_le_bytes());
    }

    // --- OD with writable + PDO-mappable entries for event tests ---

    #[derive(Clone)]
    struct EventTestOd {
        device_type: u32,
        output1: u8,
        output2: u8,
        input1: u8,
    }

    static EVENT_TEST_META: &[OdEntryMeta] = &[
        OdEntryMeta {
            index: 0x1000,
            subindex: 0,
            data_type: DataType::U32,
            access: AccessType::Ro,
            pdo_mappable: false,
            name: "device_type",
            max_size: None,
        },
        OdEntryMeta {
            index: 0x6200,
            subindex: 1,
            data_type: DataType::U8,
            access: AccessType::Rw,
            pdo_mappable: true,
            name: "output1",
            max_size: None,
        },
        OdEntryMeta {
            index: 0x6200,
            subindex: 2,
            data_type: DataType::U8,
            access: AccessType::Rw,
            pdo_mappable: true,
            name: "output2",
            max_size: None,
        },
        OdEntryMeta {
            index: 0x6000,
            subindex: 1,
            data_type: DataType::U8,
            access: AccessType::Ro,
            pdo_mappable: true,
            name: "input1",
            max_size: None,
        },
    ];

    static EVENT_TPDO_MAPPINGS: &[PdoMapping] = &[PdoMapping {
        index: 0x6000,
        subindex: 1,
        bit_length: 8,
    }];
    static EVENT_RPDO_MAPPINGS: &[PdoMapping] = &[
        PdoMapping {
            index: 0x6200,
            subindex: 1,
            bit_length: 8,
        },
        PdoMapping {
            index: 0x6200,
            subindex: 2,
            bit_length: 8,
        },
    ];
    static EVENT_TPDOS: &[PdoDefault] = &[PdoDefault {
        number: PdoNumber::of::<1>(),
        comm: crate::comm::PdoComm {
            cob: CobIdSource::NodeRelative {
                base: 0x180,
                flags: 0,
            },
            transmission_type: crate::pdo::TransmissionType::EventDriven,
            inhibit_100us: 0,
            timer_ms: 0,
            sync_start: 0,
        },
        mapping: EVENT_TPDO_MAPPINGS,
        kind: MappingKindDefault::Mutable { max: 8 },
    }];
    static EVENT_RPDOS: &[PdoDefault] = &[PdoDefault {
        number: PdoNumber::of::<1>(),
        comm: crate::comm::PdoComm {
            cob: CobIdSource::NodeRelative {
                base: 0x200,
                flags: 0,
            },
            transmission_type: crate::pdo::TransmissionType::EventDriven,
            inhibit_100us: 0,
            timer_ms: 0,
            sync_start: 0,
        },
        mapping: EVENT_RPDO_MAPPINGS,
        kind: MappingKindDefault::Mutable { max: 8 },
    }];

    impl ObjectDictionary for EventTestOd {
        type Comm = FixedCommStorage<1, 1, 0, 0, 8>;

        const COMM_DEFAULTS: CommDefaults = CommDefaults {
            tpdos: EVENT_TPDOS,
            rpdos: EVENT_RPDOS,
            ..CommDefaults::EMPTY
        };

        fn lookup(&self, index: u16, subindex: u8) -> Option<&'static OdEntryMeta> {
            EVENT_TEST_META
                .iter()
                .find(|e| e.index == index && e.subindex == subindex)
        }
        fn read(&self, index: u16, subindex: u8, buf: &mut [u8]) -> Result<usize, OdError> {
            match (index, subindex) {
                (0x1000, 0) => {
                    buf[..4].copy_from_slice(&self.device_type.to_le_bytes());
                    Ok(4)
                }
                (0x6200, 1) => {
                    buf[0] = self.output1;
                    Ok(1)
                }
                (0x6200, 2) => {
                    buf[0] = self.output2;
                    Ok(1)
                }
                (0x6000, 1) => {
                    buf[0] = self.input1;
                    Ok(1)
                }
                _ => Err(OdError::NotFound),
            }
        }
        fn write(&mut self, index: u16, subindex: u8, data: &[u8]) -> Result<(), OdError> {
            match (index, subindex) {
                (0x6200, 1) => {
                    self.output1 = data[0];
                    Ok(())
                }
                (0x6200, 2) => {
                    self.output2 = data[0];
                    Ok(())
                }
                _ => Err(OdError::ReadOnly),
            }
        }
        fn sub_count(&self, _: u16) -> Option<u8> {
            Some(0)
        }
    }

    fn make_event_node() -> (Node<EventTestOd, 1, 1>, MailboxTransport<32, 32>) {
        make_event_node_with_hooks(&mut ())
    }

    fn make_event_node_with_hooks(
        hooks: &mut impl NodeHooks<EventTestOd>,
    ) -> (Node<EventTestOd, 1, 1>, MailboxTransport<32, 32>) {
        let config = NodeConfig {
            node_id: NodeId::new(1).unwrap(),
            heartbeat_interval_ms: 0,
            auto_start: true,
            identity: LssIdentity::default(),
        };
        let od = EventTestOd {
            device_type: 0x191,
            output1: 0,
            output2: 0,
            input1: 0,
        };
        let mut node: Node<EventTestOd, 1, 1, 0, 16> = Node::new(config, od);
        let mut transport = MailboxTransport::<32, 32>::new();

        // Boot + auto-start
        node.process(&mut transport, &TestClock(0), hooks);
        // Drain boot heartbeat
        while transport.next_to_transmit().is_some() {}
        assert_eq!(node.state(), NmtState::Operational);

        (node, transport)
    }

    struct FnHooks<F>(F);
    impl<OD, F> NodeHooks<OD> for FnHooks<F>
    where
        F: FnMut(ResetCause, &mut ResetCtx<'_, OD>) -> Result<(), ResetError>,
    {
        fn on_reset(&mut self, cause: ResetCause, ctx: &mut ResetCtx<'_, OD>) -> Result<(), ResetError> {
            (self.0)(cause, ctx)
        }
    }

    #[test]
    fn reset_discards_pending_emcy_and_clears_register_only_for_application_reset() {
        use crate::emcy::error_register;

        let (mut node, mut transport) = make_event_node();
        node.set_error(0x3000, error_register::VOLTAGE, &[]);
        let register = node.error_register();

        transport
            .store_received(NmtCommand::ResetCommunication.to_frame(1))
            .unwrap();
        node.process(&mut transport, &TestClock(1_000), &mut ());
        assert_eq!(node.take_reset_event(), Some(ResetType::Communication));
        assert_eq!(node.error_register(), register);
        node.process(&mut transport, &TestClock(2_000), &mut ());
        assert_eq!(transport.next_to_transmit().unwrap().raw_id(), 0x701);
        assert!(transport.next_to_transmit().is_none());

        node.request_reset(ResetType::Application);
        node.process(&mut transport, &TestClock(3_000), &mut ());
        assert_eq!(node.take_reset_event(), Some(ResetType::Application));
        assert_eq!(node.error_register(), 0);
    }

    #[test]
    fn sdo_download_generates_event() {
        let (mut node, mut transport) = make_event_node();

        // SDO expedited download: write 0x42 to 0x6200:1
        let sdo_req =
            CanFrame::new(0x601, &[0x2F, 0x00, 0x62, 0x01, 0x42, 0x00, 0x00, 0x00]).unwrap();
        transport.store_received(sdo_req).unwrap();
        node.process(&mut transport, &TestClock(1000), &mut ());

        let evt = node.next_event().unwrap();
        assert_eq!(evt.index, 0x6200);
        assert_eq!(evt.subindex, 1);
        assert_eq!(evt.source, OdEventSource::Sdo);
        assert!(node.next_event().is_none());
    }

    #[test]
    fn rpdo_generates_events_per_mapped_entry() {
        let (mut node, mut transport) = make_event_node();

        // Send RPDO frame with two mapped bytes
        let rpdo_frame = CanFrame::new(0x201, &[0xAA, 0xBB]).unwrap();
        transport.store_received(rpdo_frame).unwrap();
        node.process(&mut transport, &TestClock(1000), &mut ());

        let evt1 = node.next_event().unwrap();
        assert_eq!(evt1.index, 0x6200);
        assert_eq!(evt1.subindex, 1);
        assert_eq!(evt1.source, OdEventSource::Rpdo);

        let evt2 = node.next_event().unwrap();
        assert_eq!(evt2.index, 0x6200);
        assert_eq!(evt2.subindex, 2);
        assert_eq!(evt2.source, OdEventSource::Rpdo);

        assert!(node.next_event().is_none());
        assert_eq!(node.od().output1, 0xAA);
        assert_eq!(node.od().output2, 0xBB);
    }

    #[test]
    fn custom_rpdo_cob_id_outside_predefined_ranges_is_dispatched() {
        let mut hooks = FnHooks(|_, ctx: &mut ResetCtx<'_, EventTestOd>| {
            ctx.write_local(0x1400, 1, &0x8000_0201u32.to_le_bytes())?;
            ctx.write_local(0x1400, 1, &0x0000_0123u32.to_le_bytes())?;
            Ok(())
        });
        let (mut node, mut transport) = make_event_node_with_hooks(&mut hooks);

        let rpdo_frame = CanFrame::new(0x123, &[0xAA, 0xBB]).unwrap();
        transport.store_received(rpdo_frame).unwrap();
        node.process(&mut transport, &TestClock(1000), &mut hooks);

        assert_eq!(node.od().output1, 0xAA);
        assert_eq!(node.od().output2, 0xBB);
    }

    #[test]
    fn custom_rpdo_in_an_unmonitored_heartbeat_range_is_dispatched() {
        let mut hooks = FnHooks(|_, ctx: &mut ResetCtx<'_, EventTestOd>| {
            ctx.write_local(0x1400, 1, &0x8000_0201u32.to_le_bytes())?;
            ctx.write_local(0x1400, 1, &0x0000_0712u32.to_le_bytes())?;
            Ok(())
        });
        let (mut node, mut transport) = make_event_node_with_hooks(&mut hooks);

        let rpdo_frame = CanFrame::new(0x712, &[0xAA, 0xBB]).unwrap();
        transport.store_received(rpdo_frame).unwrap();
        node.process(&mut transport, &TestClock(1000), &mut hooks);

        assert_eq!(node.od().output1, 0xAA);
        assert_eq!(node.od().output2, 0xBB);
    }

    fn make_deadline_node() -> (Node<EventTestOd, 1, 1>, MailboxTransport<32, 32>) {
        let mut hooks = FnHooks(|_, ctx: &mut ResetCtx<'_, EventTestOd>| {
            ctx.write_local(0x1400, 5, &100u16.to_le_bytes())?;
            ctx.write_local(0x1400, 1, &0x8000_0201u32.to_le_bytes())?;
            ctx.write_local(0x1600, 0, &[0])?;
            ctx.write_local(0x1600, 0, &[1])?;
            ctx.write_local(0x1400, 1, &0x0000_0201u32.to_le_bytes())?;
            Ok(())
        });
        make_event_node_with_hooks(&mut hooks)
    }

    #[test]
    fn placeholder_pdos_not_addressable_and_unresolved_cob_id_is_none() {
        struct PlaceholderOd;
        static ONE_RPDO: &[PdoDefault] = &[PdoDefault {
            number: PdoNumber::of::<1>(),
            comm: crate::comm::PdoComm {
                cob: CobIdSource::Absolute(0x201),
                transmission_type: crate::pdo::TransmissionType::EventDriven,
                inhibit_100us: 0,
                timer_ms: 0,
                sync_start: 0,
            },
            mapping: &[],
            kind: MappingKindDefault::Immutable,
        }];
        impl ObjectDictionary for PlaceholderOd {
            type Comm = FixedCommStorage<1, 2, 0, 0, 8>;
            const COMM_DEFAULTS: CommDefaults = CommDefaults {
                rpdos: ONE_RPDO,
                ..CommDefaults::EMPTY
            };
            fn lookup(&self, _: u16, _: u8) -> Option<&'static OdEntryMeta> {
                None
            }
            fn read(&self, _: u16, _: u8, _: &mut [u8]) -> Result<usize, OdError> {
                Err(OdError::NotFound)
            }
            fn write(&mut self, _: u16, _: u8, _: &[u8]) -> Result<(), OdError> {
                Err(OdError::NotFound)
            }
            fn sub_count(&self, _: u16) -> Option<u8> {
                None
            }
        }
        let config = NodeConfig {
            node_id: NodeId::new(1).unwrap(),
            heartbeat_interval_ms: 0,
            auto_start: false,
            identity: LssIdentity::default(),
        };
        let node: Node<PlaceholderOd, 1, 2> = Node::new(config, PlaceholderOd);

        // Declared RPDO1 is addressable; the padding slot is not "RPDO2".
        assert_eq!(node.rpdo_cob_id(PdoNumber::of::<1>()).unwrap().raw(), 0x201);
        assert!(node.rpdo_cob_id(PdoNumber::of::<2>()).is_none());
        assert!(!node.rpdo_deadline_expired(PdoNumber::of::<2>()));
        // Placeholder TPDO slot is not "TPDO1" either.
        assert!(node.tpdo_cob_id(PdoNumber::of::<1>()).is_none());
    }

    #[test]
    fn rpdo_deadline_initially_expired_without_events() {
        let (mut node, mut transport) = make_deadline_node();

        assert!(node.rpdo_deadline_expired(PdoNumber::of::<1>()));
        assert!(node.next_event().is_none());

        node.process(&mut transport, &TestClock(60_000_000), &mut ());
        assert!(node.rpdo_deadline_expired(PdoNumber::of::<1>()));
        assert!(node.next_event().is_none());

        transport
            .store_received(CanFrame::new(0x201, &[0x01]).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(60_010_000), &mut ());
        assert!(!node.rpdo_deadline_expired(PdoNumber::of::<1>()));
    }

    #[test]
    fn rpdo_deadline_fires_event_and_flag_after_silence() {
        let (mut node, mut transport) = make_deadline_node();

        node.process(&mut transport, &TestClock(10_000_000), &mut ());
        assert!(node.rpdo_deadline_expired(PdoNumber::of::<1>()));
        assert!(node.next_event().is_none());

        transport
            .store_received(CanFrame::new(0x201, &[0x55]).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(10_000_000), &mut ());
        assert!(!node.rpdo_deadline_expired(PdoNumber::of::<1>()));
        let evt = node.next_event().unwrap();
        assert_eq!(evt.source, OdEventSource::Rpdo);

        node.process(&mut transport, &TestClock(10_150_000), &mut ());
        assert!(node.rpdo_deadline_expired(PdoNumber::of::<1>()));
        assert_eq!(node.od().output1, 0x55);
        let evt = node.next_event().unwrap();
        assert_eq!(evt.index, 0x1400);
        assert_eq!(evt.subindex, 0);
        assert_eq!(evt.source, OdEventSource::RpdoDeadline);

        node.process(&mut transport, &TestClock(10_300_000), &mut ());
        assert!(node.next_event().is_none());
        assert!(node.rpdo_deadline_expired(PdoNumber::of::<1>()));

        transport
            .store_received(CanFrame::new(0x201, &[0x66]).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(10_400_000), &mut ());
        assert!(!node.rpdo_deadline_expired(PdoNumber::of::<1>()));
        assert_eq!(node.next_event().unwrap().source, OdEventSource::Rpdo);

        node.process(&mut transport, &TestClock(10_600_000), &mut ());
        assert!(node.rpdo_deadline_expired(PdoNumber::of::<1>()));
        assert_eq!(
            node.next_event().unwrap().source,
            OdEventSource::RpdoDeadline
        );
    }

    #[test]
    fn rpdo_deadline_cleared_when_leaving_operational() {
        let (mut node, mut transport) = make_deadline_node();

        transport
            .store_received(CanFrame::new(0x201, &[0x77]).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(0), &mut ());
        while node.next_event().is_some() {}

        transport
            .store_received(CanFrame::new(0x000, &[0x80, 0x01]).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(50_000), &mut ());
        assert_eq!(node.state(), NmtState::PreOperational);

        node.process(&mut transport, &TestClock(10_000_000), &mut ());
        assert!(node.rpdo_deadline_expired(PdoNumber::of::<1>()));
        assert!(node.next_event().is_none());

        transport
            .store_received(CanFrame::new(0x000, &[0x01, 0x01]).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(10_050_000), &mut ());
        assert_eq!(node.state(), NmtState::Operational);
        node.process(&mut transport, &TestClock(20_000_000), &mut ());
        assert!(node.rpdo_deadline_expired(PdoNumber::of::<1>()));
        assert!(node.next_event().is_none());

        transport
            .store_received(CanFrame::new(0x201, &[0x78]).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(20_010_000), &mut ());
        assert!(!node.rpdo_deadline_expired(PdoNumber::of::<1>()));
    }

    #[test]
    fn rpdo_deadline_event_index_does_not_truncate_slots_above_255() {
        struct Rpdo257Od(EventTestOd);
        static RPDO_257_MAP: &[PdoMapping] = &[PdoMapping {
            index: 0x6200,
            subindex: 1,
            bit_length: 8,
        }];
        static RPDO_257_LIST: &[PdoDefault] = &[PdoDefault {
            number: PdoNumber::of::<257>(),
            comm: crate::comm::PdoComm {
                cob: CobIdSource::Absolute(0x201),
                transmission_type: crate::pdo::TransmissionType::EventDriven,
                inhibit_100us: 0,
                timer_ms: 100,
                sync_start: 0,
            },
            mapping: RPDO_257_MAP,
            kind: MappingKindDefault::Immutable,
        }];
        impl ObjectDictionary for Rpdo257Od {
            type Comm = FixedCommStorage<0, 1, 0, 0, 1>;
            const COMM_DEFAULTS: CommDefaults = CommDefaults {
                rpdos: RPDO_257_LIST,
                ..CommDefaults::EMPTY
            };
            fn lookup(&self, i: u16, s: u8) -> Option<&'static OdEntryMeta> {
                self.0.lookup(i, s)
            }
            fn read(&self, i: u16, s: u8, b: &mut [u8]) -> Result<usize, OdError> {
                self.0.read(i, s, b)
            }
            fn write(&mut self, i: u16, s: u8, d: &[u8]) -> Result<(), OdError> {
                self.0.write(i, s, d)
            }
            fn sub_count(&self, i: u16) -> Option<u8> {
                self.0.sub_count(i)
            }
        }

        let config = NodeConfig {
            node_id: NodeId::new(1).unwrap(),
            heartbeat_interval_ms: 0,
            auto_start: true,
            identity: LssIdentity::default(),
        };
        let od = Rpdo257Od(EventTestOd {
            device_type: 0x191,
            output1: 0,
            output2: 0,
            input1: 0,
        });
        let mut node: Node<Rpdo257Od, 0, 1> = Node::new(config, od);
        let mut transport = MailboxTransport::<32, 32>::new();

        node.process(&mut transport, &TestClock(0), &mut ());
        while transport.next_to_transmit().is_some() {}

        transport
            .store_received(CanFrame::new(0x201, &[0x55]).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(1_000), &mut ());
        while node.next_event().is_some() {}

        node.process(&mut transport, &TestClock(102_000), &mut ());

        let evt = node.next_event().unwrap();
        assert_eq!(evt.source, OdEventSource::RpdoDeadline);
        assert_eq!(evt.index, 0x1500);
        assert!(node.rpdo_deadline_expired(PdoNumber::of::<257>()));
    }

    #[test]
    fn event_queue_overflow_drops_oldest() {
        let config = NodeConfig {
            node_id: NodeId::new(1).unwrap(),
            heartbeat_interval_ms: 0,
            auto_start: true,
            identity: LssIdentity::default(),
        };
        let od = EventTestOd {
            device_type: 0x191,
            output1: 0,
            output2: 0,
            input1: 0,
        };
        // EVT_QUEUE = 2, so two RPDO events will fill it, then SDO will overflow
        let mut node: Node<EventTestOd, 1, 1, 0, 2> = Node::new(config, od);
        let mut transport = MailboxTransport::<32, 32>::new();

        node.process(&mut transport, &TestClock(0), &mut ());
        while transport.next_to_transmit().is_some() {}

        let rpdo_frame = CanFrame::new(0x201, &[0x11, 0x22]).unwrap();
        transport.store_received(rpdo_frame).unwrap();
        let sdo_req =
            CanFrame::new(0x601, &[0x2F, 0x00, 0x62, 0x01, 0x33, 0x00, 0x00, 0x00]).unwrap();
        transport.store_received(sdo_req).unwrap();
        node.process(&mut transport, &TestClock(1000), &mut ());

        let evt1 = node.next_event().unwrap();
        assert_eq!(evt1.index, 0x6200);
        assert_eq!(evt1.subindex, 2);
        assert_eq!(evt1.source, OdEventSource::Rpdo);

        let evt2 = node.next_event().unwrap();
        assert_eq!(evt2.index, 0x6200);
        assert_eq!(evt2.subindex, 1);
        assert_eq!(evt2.source, OdEventSource::Sdo);

        assert!(node.next_event().is_none());
    }

    #[test]
    fn event_queue_drop_count_includes_drops_inside_multi_mapping_rpdo() {
        let config = NodeConfig {
            node_id: NodeId::new(1).unwrap(),
            heartbeat_interval_ms: 0,
            auto_start: true,
            identity: LssIdentity::default(),
        };
        let od = EventTestOd {
            device_type: 0x191,
            output1: 0,
            output2: 0,
            input1: 0,
        };
        let mut node: Node<EventTestOd, 1, 1, 0, 1> = Node::new(config, od);
        let mut transport = MailboxTransport::<32, 32>::new();

        node.process(&mut transport, &TestClock(0), &mut ());
        while transport.next_to_transmit().is_some() {}

        let rpdo_frame = CanFrame::new(0x201, &[0x11, 0x22]).unwrap();
        transport.store_received(rpdo_frame).unwrap();
        node.process(&mut transport, &TestClock(1000), &mut ());

        assert_eq!(node.events_dropped(), 1);

        transport
            .store_received(CanFrame::new(0x601, &[0x40, 0x00, 0x10, 0x00, 0, 0, 0, 0]).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(2_000), &mut ());
        assert_eq!(node.events_dropped(), 1);
    }

    #[test]
    fn notify_changed_triggers_tpdo() {
        let (mut node, mut transport) = make_event_node();

        // No TPDO should be sent without notification (event_timer_ms=0, no dirty)
        node.process(&mut transport, &TestClock(1000), &mut ());
        assert!(transport.next_to_transmit().is_none());

        // Update input and notify
        node.od_mut().input1 = 0x55;
        node.notify_changed(0x6000, 1);
        node.process(&mut transport, &TestClock(2000), &mut ());

        let frame = transport.next_to_transmit().unwrap();
        assert_eq!(frame.raw_id(), 0x181);
        assert_eq!(frame.data()[0], 0x55);
    }

    #[test]
    fn notify_changed_respects_inhibit_time() {
        let mut hooks = FnHooks(|_, ctx: &mut ResetCtx<'_, EventTestOd>| {
            ctx.write_local(0x1800, 1, &0x8000_0181u32.to_le_bytes())?;
            ctx.write_local(0x1800, 3, &1000u16.to_le_bytes())?;
            ctx.write_local(0x1800, 1, &0x0000_0181u32.to_le_bytes())?;
            Ok(())
        });
        let (mut node, mut transport) = make_event_node_with_hooks(&mut hooks);

        // The first notification transmits before the inhibit interval has elapsed.
        node.od_mut().input1 = 0x11;
        node.notify_changed(0x6000, 1);
        node.process(&mut transport, &TestClock(50_000), &mut hooks);
        let frame = transport.next_to_transmit().unwrap();
        assert_eq!(frame.data()[0], 0x11);

        // Immediately after, within inhibit time, should not send
        node.od_mut().input1 = 0x22;
        node.notify_changed(0x6000, 1);
        node.process(&mut transport, &TestClock(100_000), &mut hooks); // 50ms after last send
        assert!(transport.next_to_transmit().is_none());

        // The coalesced event samples the newest value when inhibit expires.
        node.process(&mut transport, &TestClock(150_000), &mut hooks);
        let frame = transport.next_to_transmit().unwrap();
        assert_eq!(frame.data()[0], 0x22);
    }

    #[test]
    fn reset_discards_an_inhibited_event_driven_tpdo() {
        let mut hooks = FnHooks(|_, ctx: &mut ResetCtx<'_, EventTestOd>| {
            ctx.write_local(0x1800, 1, &0x8000_0181u32.to_le_bytes())?;
            ctx.write_local(0x1800, 3, &500u16.to_le_bytes())?; // 50ms inhibit
            ctx.write_local(0x1800, 1, &0x0000_0181u32.to_le_bytes())?;
            Ok(())
        });
        let (mut node, mut transport) = make_event_node_with_hooks(&mut hooks);

        node.od_mut().input1 = 0x11;
        node.process(&mut transport, &TestClock(100_000), &mut hooks);
        assert_eq!(transport.next_to_transmit().unwrap().data(), &[0x11]);

        // Second change inside the inhibit window: latched, not yet sent.
        node.od_mut().input1 = 0x22;
        node.process(&mut transport, &TestClock(110_000), &mut hooks);
        assert!(transport.next_to_transmit().is_none());

        node.request_reset(ResetType::Application);
        node.process(&mut transport, &TestClock(120_000), &mut hooks);
        while transport.next_to_transmit().is_some() {}

        // Well past the inhibit time, with no post-reset application change.
        node.process(&mut transport, &TestClock(400_000), &mut hooks);
        let leftover = transport.next_to_transmit();
        assert!(
            leftover.is_none(),
            "pre-reset TPDO event transmitted after reset: {leftover:?}"
        );
    }

    #[test]
    fn od_guard_latches_tpdo_trigger() {
        let (mut node, mut transport) = make_event_node();

        {
            let mut od = node.od_mut();
            od.input1 = 0x66;
        }
        node.process(&mut transport, &TestClock(1_000), &mut ());

        let frame = transport.next_to_transmit().expect("latched TPDO event");
        assert_eq!(frame.raw_id(), 0x181);
        assert_eq!(frame.data(), &[0x66]);
    }

    #[test]
    fn notify_changed_does_not_trigger_sync_tpdo() {
        let mut hooks = FnHooks(|_, ctx: &mut ResetCtx<'_, EventTestOd>| {
            ctx.write_local(0x1800, 2, &[1])?;
            Ok(())
        });
        let (mut node, mut transport) = make_event_node_with_hooks(&mut hooks);

        node.notify_changed(0x6000, 1);
        node.process(&mut transport, &TestClock(1000), &mut hooks);
        assert!(transport.next_to_transmit().is_none());
    }

    #[test]
    fn od_guard_auto_notifies_on_drop() {
        let (mut node, mut transport) = make_event_node();

        node.od_mut().input1 = 0x77;
        node.process(&mut transport, &TestClock(1000), &mut ());

        let frame = transport.next_to_transmit().unwrap();
        assert_eq!(frame.raw_id(), 0x181);
        assert_eq!(frame.data()[0], 0x77);
    }

    #[test]
    fn od_guard_batch_update() {
        let (mut node, mut transport) = make_event_node();

        {
            let mut od = node.od_mut();
            od.input1 = 0xAA;
            od.output1 = 0xBB;
        }
        node.process(&mut transport, &TestClock(1000), &mut ());

        let frame = transport.next_to_transmit().unwrap();
        assert_eq!(frame.data()[0], 0xAA);
        assert!(transport.next_to_transmit().is_none());
    }

    #[test]
    fn request_reset_reboots_node() {
        let config = NodeConfig {
            node_id: NodeId::new(1).unwrap(),
            heartbeat_interval_ms: 100,
            auto_start: false,
            identity: LssIdentity::default(),
        };
        let od = MinimalOd { device_type: 0x191 };
        let mut node: Node<MinimalOd, 0, 0> = Node::new(config, od);
        let mut transport = MailboxTransport::<16, 16>::new();

        node.process(&mut transport, &TestClock(0), &mut ());
        while transport.next_to_transmit().is_some() {}
        assert_eq!(node.state(), NmtState::PreOperational);

        node.request_reset(ResetType::Application);
        assert_eq!(node.state(), NmtState::Initializing);

        node.process(&mut transport, &TestClock(100_000), &mut ());
        assert_eq!(node.take_reset_event(), Some(ResetType::Application));
        assert_eq!(node.take_reset_event(), None);
        let frame = transport.next_to_transmit().unwrap();
        assert_eq!(frame.raw_id(), 0x701);
        assert_eq!(frame.data()[0], 0x00);
        assert_eq!(node.state(), NmtState::PreOperational);
    }

    #[test]
    fn nmt_reset_event_distinguishes_application_and_communication() {
        let config = NodeConfig {
            node_id: NodeId::new(1).unwrap(),
            heartbeat_interval_ms: 100,
            auto_start: false,
            identity: LssIdentity::default(),
        };
        let od = MinimalOd { device_type: 0x191 };
        let mut node: Node<MinimalOd, 0, 0> = Node::new(config, od);
        let mut transport = MailboxTransport::<16, 16>::new();
        node.process(&mut transport, &TestClock(0), &mut ());
        while transport.next_to_transmit().is_some() {}

        transport
            .store_received(NmtCommand::ResetCommunication.to_frame(1))
            .unwrap();
        node.process(&mut transport, &TestClock(1), &mut ());
        assert_eq!(node.take_reset_event(), Some(ResetType::Communication));

        transport
            .store_received(NmtCommand::ResetNode.to_frame(1))
            .unwrap();
        node.process(&mut transport, &TestClock(2), &mut ());
        assert_eq!(node.take_reset_event(), Some(ResetType::Application));
    }

    #[test]
    fn od_guard_no_change_no_notify() {
        let (mut node, mut transport) = make_event_node();

        node.od_mut().input1 = 0; // already 0
        node.process(&mut transport, &TestClock(1000), &mut ());
        assert!(transport.next_to_transmit().is_none());
    }

    // --- OD with 0x1017 producer + 0x1016 consumer entries ---

    #[derive(Clone, Default)]
    struct HbOd;

    impl ObjectDictionary for HbOd {
        type Comm = FixedCommStorage<0, 0, 0, 3, 0>;

        const COMM_DEFAULTS: CommDefaults = CommDefaults {
            hb_producer: Some((100, AccessType::Rw)),
            hb_consumer_access: Some(AccessType::Rw),
            hb_consumers: &[0, 0, 0],
            ..CommDefaults::EMPTY
        };

        fn lookup(&self, _index: u16, _subindex: u8) -> Option<&'static OdEntryMeta> {
            None
        }
        fn read(&self, _index: u16, _subindex: u8, _buf: &mut [u8]) -> Result<usize, OdError> {
            Err(OdError::NotFound)
        }
        fn write(&mut self, _index: u16, _subindex: u8, _data: &[u8]) -> Result<(), OdError> {
            Err(OdError::NotFound)
        }
        fn sub_count(&self, _index: u16) -> Option<u8> {
            None
        }
    }

    struct HbWithDiagSdoOd;
    static DIAG_HB_SDO: &[SdoServerParams] = &[SdoServerParams {
        number: 2,
        cob_rx: CobIdSource::Absolute(0x710),
        cob_tx: CobIdSource::Absolute(0x711),
    }];
    impl ObjectDictionary for HbWithDiagSdoOd {
        type Comm = FixedCommStorage<0, 0, 1, 3, 0>;
        const COMM_DEFAULTS: CommDefaults = CommDefaults {
            hb_producer: Some((0, AccessType::Rw)),
            hb_consumer_access: Some(AccessType::Rw),
            hb_consumers: &[0, 0, 0],
            sdo_servers: DIAG_HB_SDO,
            ..CommDefaults::EMPTY
        };
        fn lookup(&self, _: u16, _: u8) -> Option<&'static OdEntryMeta> {
            None
        }
        fn read(&self, _: u16, _: u8, _: &mut [u8]) -> Result<usize, OdError> {
            Err(OdError::NotFound)
        }
        fn write(&mut self, _: u16, _: u8, _: &[u8]) -> Result<(), OdError> {
            Err(OdError::NotFound)
        }
        fn sub_count(&self, _: u16) -> Option<u8> {
            None
        }
    }

    struct WideHbOd;
    impl ObjectDictionary for WideHbOd {
        type Comm = FixedCommStorage<0, 0, 1, 9, 0>;
        const COMM_DEFAULTS: CommDefaults = CommDefaults {
            hb_consumer_access: Some(AccessType::Rw),
            hb_consumers: &[0; 9],
            sdo_servers: DIAG_HB_SDO,
            ..CommDefaults::EMPTY
        };
        fn lookup(&self, _: u16, _: u8) -> Option<&'static OdEntryMeta> {
            None
        }
        fn read(&self, _: u16, _: u8, _: &mut [u8]) -> Result<usize, OdError> {
            Err(OdError::NotFound)
        }
        fn write(&mut self, _: u16, _: u8, _: &[u8]) -> Result<(), OdError> {
            Err(OdError::NotFound)
        }
        fn sub_count(&self, _: u16) -> Option<u8> {
            None
        }
    }

    struct HbPlan {
        producer_time: u16,
        consumer: [u32; 3],
    }

    impl NodeHooks<HbOd> for HbPlan {
        fn on_reset(&mut self, _cause: ResetCause, ctx: &mut ResetCtx<'_, HbOd>) -> Result<(), ResetError> {
            ctx.write_local(0x1017, 0, &self.producer_time.to_le_bytes())?;
            for (i, &val) in self.consumer.iter().enumerate() {
                if val != 0 {
                    ctx.write_local(0x1016, (i + 1) as u8, &val.to_le_bytes())?;
                }
            }
            Ok(())
        }
    }

    fn make_hb_node() -> (Node<HbOd, 0, 0>, MailboxTransport<32, 32>) {
        let config = NodeConfig {
            node_id: NodeId::new(1).unwrap(),
            heartbeat_interval_ms: 1000,
            auto_start: false,
            identity: LssIdentity::default(),
        };
        (Node::new(config, HbOd), MailboxTransport::<32, 32>::new())
    }

    /// Drain transmitted frames, returning the heartbeat state bytes seen.
    fn drain_heartbeats(transport: &MailboxTransport<32, 32>) -> heapless::Vec<u8, 8> {
        let mut out = heapless::Vec::new();
        while let Some(frame) = transport.next_to_transmit() {
            if frame.raw_id() == 0x701 {
                let _ = out.push(frame.data()[0]);
            }
        }
        out
    }

    #[test]
    fn producer_interval_from_od_wins_over_config() {
        // NodeConfig says 1000ms, OD COMM_DEFAULTS 0x1017 says 100ms — OD wins.
        let (mut node, mut transport) = make_hb_node();
        assert_eq!(node.heartbeat_interval_ms(), 100);

        node.process(&mut transport, &TestClock(0), &mut ()); // boot frame
        assert_eq!(drain_heartbeats(&transport), &[0x00]);

        node.process(&mut transport, &TestClock(50_000), &mut ());
        assert!(drain_heartbeats(&transport).is_empty());

        node.process(&mut transport, &TestClock(100_000), &mut ());
        assert_eq!(drain_heartbeats(&transport), &[0x7F]);
    }

    #[test]
    fn sdo_write_1017_changes_cadence() {
        let (mut node, mut transport) = make_hb_node();
        let mut plan = HbPlan {
            producer_time: 1000,
            consumer: [0; 3],
        };
        node.process(&mut transport, &TestClock(0), &mut plan); // boot
        while transport.next_to_transmit().is_some() {}

        // SDO expedited write: 0x1017:0 = 50ms
        let req = CanFrame::new(0x601, &[0x2B, 0x17, 0x10, 0x00, 50, 0, 0, 0]).unwrap();
        transport.store_received(req).unwrap();
        node.process(&mut transport, &TestClock(10_000), &mut plan);
        let resp = transport.next_to_transmit().unwrap();
        assert_eq!(resp.raw_id(), 0x581);
        assert_eq!(resp.data()[0], 0x60);
        assert_eq!(node.heartbeat_interval_ms(), 50);

        node.process(&mut transport, &TestClock(20_000), &mut plan);
        assert!(drain_heartbeats(&transport).is_empty());
        node.process(&mut transport, &TestClock(50_000), &mut plan);
        assert_eq!(drain_heartbeats(&transport), &[0x7F]);
        node.process(&mut transport, &TestClock(70_000), &mut plan);
        assert!(drain_heartbeats(&transport).is_empty());
        node.process(&mut transport, &TestClock(100_000), &mut plan);
        assert_eq!(drain_heartbeats(&transport), &[0x7F]);
    }

    #[test]
    fn sdo_write_1017_zero_disables_producer() {
        let (mut node, mut transport) = make_hb_node();
        node.process(&mut transport, &TestClock(0), &mut ()); // boot
        while transport.next_to_transmit().is_some() {}

        let req = CanFrame::new(0x601, &[0x2B, 0x17, 0x10, 0x00, 0, 0, 0, 0]).unwrap();
        transport.store_received(req).unwrap();
        node.process(&mut transport, &TestClock(10_000), &mut ());
        let resp = transport.next_to_transmit().unwrap();
        assert_eq!(resp.data()[0], 0x60);
        assert_eq!(node.heartbeat_interval_ms(), 0);

        for t in [100_000u64, 500_000, 5_000_000, 60_000_000] {
            node.process(&mut transport, &TestClock(t), &mut ());
            assert!(drain_heartbeats(&transport).is_empty());
        }
    }

    #[test]
    fn consumer_monitors_node_from_od() {
        let remote = NodeId::new(5).unwrap();
        let (mut node, mut transport) = make_hb_node();
        let mut plan = HbPlan {
            producer_time: 0,
            consumer: [(5 << 16) | 200, 0, 0],
        };
        node.process(&mut transport, &TestClock(0), &mut plan); // boot
        while transport.next_to_transmit().is_some() {}

        assert_eq!(
            node.heartbeat_status(remote),
            HeartbeatMonitorState::Waiting
        );
        assert_eq!(
            node.heartbeat_status(NodeId::new(6).unwrap()),
            HeartbeatMonitorState::Disabled
        );

        node.process(&mut transport, &TestClock(10_000_000), &mut plan);
        assert!(node.next_heartbeat_event().is_none());

        let hb = CanFrame::new(0x705, &[0x05]).unwrap();
        transport.store_received(hb).unwrap();
        node.process(&mut transport, &TestClock(10_100_000), &mut plan);
        assert_eq!(
            node.next_heartbeat_event(),
            Some(HeartbeatEvent::Started {
                node: remote,
                state: NmtState::Operational
            })
        );
        assert!(node.heartbeat_status(remote).is_alive());

        node.process(&mut transport, &TestClock(10_250_000), &mut plan);
        assert!(node.next_heartbeat_event().is_none());

        node.process(&mut transport, &TestClock(10_350_000), &mut plan);
        assert_eq!(
            node.next_heartbeat_event(),
            Some(HeartbeatEvent::Timeout { node: remote })
        );
        assert!(!node.heartbeat_status(remote).is_alive());

        let hb = CanFrame::new(0x705, &[0x05]).unwrap();
        transport.store_received(hb).unwrap();
        node.process(&mut transport, &TestClock(10_400_000), &mut plan);
        assert_eq!(
            node.next_heartbeat_event(),
            Some(HeartbeatEvent::Recovered {
                node: remote,
                state: NmtState::Operational
            })
        );
        assert!(node.heartbeat_status(remote).is_alive());
    }

    #[test]
    fn consumer_configured_at_runtime_via_sdo() {
        let remote = NodeId::new(9).unwrap();
        let (mut node, mut transport) = make_hb_node();
        let mut plan = HbPlan {
            producer_time: 0,
            consumer: [0; 3],
        };
        node.process(&mut transport, &TestClock(0), &mut plan); // boot
        while transport.next_to_transmit().is_some() {}
        assert_eq!(
            node.heartbeat_status(remote),
            HeartbeatMonitorState::Disabled
        );

        let value: u32 = (9 << 16) | 100;
        let mut req = [0x23, 0x16, 0x10, 0x01, 0, 0, 0, 0];
        req[4..8].copy_from_slice(&value.to_le_bytes());
        transport
            .store_received(CanFrame::new(0x601, &req).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(10_000), &mut plan);
        let resp = transport.next_to_transmit().unwrap();
        assert_eq!(resp.data()[0], 0x60);
        assert_eq!(
            node.heartbeat_status(remote),
            HeartbeatMonitorState::Waiting
        );

        transport
            .store_received(CanFrame::new(0x709, &[0x00]).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(20_000), &mut plan);
        assert_eq!(
            node.next_heartbeat_event(),
            Some(HeartbeatEvent::Started {
                node: remote,
                state: NmtState::Initializing
            })
        );

        transport
            .store_received(CanFrame::new(0x601, &req).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(30_000), &mut plan);
        let resp = transport.next_to_transmit().unwrap();
        assert_eq!(resp.data()[0], 0x60);
        assert!(node.heartbeat_status(remote).is_alive());

        let req0 = [0x23, 0x16, 0x10, 0x01, 0, 0, 0, 0];
        transport
            .store_received(CanFrame::new(0x601, &req0).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(40_000), &mut plan);
        let resp = transport.next_to_transmit().unwrap();
        assert_eq!(resp.data()[0], 0x60);
        assert_eq!(
            node.heartbeat_status(remote),
            HeartbeatMonitorState::Disabled
        );
    }

    fn expect_1016_abort(value: u32, subindex: u8, existing: [u32; 3], code: u32) {
        let (mut node, mut transport) = make_hb_node();
        let mut plan = HbPlan {
            producer_time: 0,
            consumer: existing,
        };
        node.process(&mut transport, &TestClock(0), &mut plan);
        while transport.next_to_transmit().is_some() {}

        let mut req = [0x23, 0x16, 0x10, subindex, 0, 0, 0, 0];
        req[4..8].copy_from_slice(&value.to_le_bytes());
        transport
            .store_received(CanFrame::new(0x601, &req).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(10_000), &mut plan);
        let resp = transport.next_to_transmit().unwrap();
        assert_eq!(
            resp.data()[0],
            0x80,
            "expected abort for value {value:#010X}"
        );
        assert_eq!(
            u32::from_le_bytes(resp.data()[4..8].try_into().unwrap()),
            code
        );
    }

    #[test]
    fn invalid_1016_writes_abort() {
        expect_1016_abort(100, 1, [0; 3], 0x0609_0030);
        expect_1016_abort((200 << 16) | 100, 1, [0; 3], 0x0609_0030);
        expect_1016_abort(0xFF00_0000 | (5 << 16) | 100, 1, [0; 3], 0x0609_0030);
        expect_1016_abort(0x0100_0000, 1, [0; 3], 0x0609_0030);
        expect_1016_abort((5 << 16) | 300, 2, [(5 << 16) | 200, 0, 0], 0x0604_0043);
    }

    #[test]
    fn consumer_entry_on_sdo_channel_cob_id_aborts() {
        let config = NodeConfig {
            node_id: NodeId::new(1).unwrap(),
            heartbeat_interval_ms: 0,
            auto_start: false,
            identity: LssIdentity::default(),
        };
        let mut node: Node<HbWithDiagSdoOd, 0, 0, 1> = Node::new(config, HbWithDiagSdoOd);
        let mut transport = MailboxTransport::<32, 32>::new();
        node.process(&mut transport, &TestClock(0), &mut ());
        while transport.next_to_transmit().is_some() {}

        let mut write_1016 = |node: &mut Node<HbWithDiagSdoOd, 0, 0, 1>, value: u32, at: u64| {
            let mut req = [0x23, 0x16, 0x10, 0x01, 0, 0, 0, 0];
            req[4..8].copy_from_slice(&value.to_le_bytes());
            transport
                .store_received(CanFrame::new(0x601, &req).unwrap())
                .unwrap();
            node.process(&mut transport, &TestClock(at), &mut ());
            let resp = transport.next_to_transmit().unwrap();
            while transport.next_to_transmit().is_some() {}
            resp
        };

        let resp = write_1016(&mut node, (16 << 16) | 100, 10_000);
        assert_eq!(resp.data()[0], 0x80, "abort");
        assert_eq!(
            u32::from_le_bytes(resp.data()[4..8].try_into().unwrap()),
            0x0604_0043
        );
        let resp = write_1016(&mut node, (17 << 16) | 100, 20_000);
        assert_eq!(resp.data()[0], 0x80, "abort");
        let resp = write_1016(&mut node, (18 << 16) | 100, 30_000);
        assert_eq!(resp.data()[0], 0x60, "download acknowledged");
        assert_eq!(
            node.heartbeat_status(NodeId::new(18).unwrap()),
            HeartbeatMonitorState::Waiting
        );
    }

    #[test]
    fn unmonitored_consumer_entry_may_share_sdo_channel_cob_id() {
        let config = NodeConfig {
            node_id: NodeId::new(1).unwrap(),
            heartbeat_interval_ms: 0,
            auto_start: false,
            identity: LssIdentity::default(),
        };
        let mut node: Node<WideHbOd, 0, 0, 1> = Node::new(config, WideHbOd);
        let mut transport = MailboxTransport::<32, 32>::new();
        node.process(&mut transport, &TestClock(0), &mut ());
        while transport.next_to_transmit().is_some() {}

        let value = (16u32 << 16) | 100;
        let mut req = [0x23, 0x16, 0x10, 0x09, 0, 0, 0, 0];
        req[4..8].copy_from_slice(&value.to_le_bytes());
        transport
            .store_received(CanFrame::new(0x601, &req).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(10_000), &mut ());

        let resp = transport.next_to_transmit().unwrap();
        assert_eq!(resp.data()[0], 0x60, "download acknowledged");
        let mut buf = [0u8; 4];
        node.read_local(0x1016, 9, &mut buf).unwrap();
        assert_eq!(u32::from_le_bytes(buf), value);
        assert_eq!(
            node.heartbeat_status(NodeId::new(16).unwrap()),
            HeartbeatMonitorState::Disabled
        );
    }

    #[test]
    fn valid_1016_overwrite_of_same_slot_is_not_a_duplicate() {
        let remote = NodeId::new(5).unwrap();
        let (mut node, mut transport) = make_hb_node();
        let mut plan = HbPlan {
            producer_time: 0,
            consumer: [(5 << 16) | 200, 0, 0],
        };
        node.process(&mut transport, &TestClock(0), &mut plan);
        while transport.next_to_transmit().is_some() {}

        let value: u32 = (5 << 16) | 500;
        let mut req = [0x23, 0x16, 0x10, 0x01, 0, 0, 0, 0];
        req[4..8].copy_from_slice(&value.to_le_bytes());
        transport
            .store_received(CanFrame::new(0x601, &req).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(10_000), &mut plan);
        let resp = transport.next_to_transmit().unwrap();
        assert_eq!(resp.data()[0], 0x60);
        assert_eq!(
            node.heartbeat_status(remote),
            HeartbeatMonitorState::Waiting
        );
    }

    #[test]
    fn config_resync_survives_full_event_queue() {
        let (mut node, mut transport) = make_hb_node();
        let mut plan = HbPlan {
            producer_time: 1000,
            consumer: [0; 3],
        };
        node.process(&mut transport, &TestClock(0), &mut plan); // boot
        while transport.next_to_transmit().is_some() {}

        for i in 0..20u32 {
            let value: u32 = (9 << 16) | (100 + i);
            let mut req = [0x23, 0x16, 0x10, 0x01, 0, 0, 0, 0];
            req[4..8].copy_from_slice(&value.to_le_bytes());
            transport
                .store_received(CanFrame::new(0x601, &req).unwrap())
                .unwrap();
            node.process(&mut transport, &TestClock(1_000 + i as u64), &mut plan);
            while transport.next_to_transmit().is_some() {}
        }
        assert!(node.events_dropped() > 0, "queue should have overflowed");

        let req = CanFrame::new(0x601, &[0x2B, 0x17, 0x10, 0x00, 77, 0, 0, 0]).unwrap();
        transport.store_received(req).unwrap();
        node.process(&mut transport, &TestClock(50_000), &mut plan);
        let resp = transport.next_to_transmit().unwrap();
        assert_eq!(resp.data()[0], 0x60);
        assert_eq!(node.heartbeat_interval_ms(), 77);
    }

    #[test]
    fn local_reset_restarts_heartbeat_monitors() {
        let remote = NodeId::new(5).unwrap();
        let (mut node, mut transport) = make_hb_node();
        let mut plan = HbPlan {
            producer_time: 0,
            consumer: [(5 << 16) | 200, 0, 0],
        };
        node.process(&mut transport, &TestClock(0), &mut plan); // boot
        while transport.next_to_transmit().is_some() {}

        transport
            .store_received(CanFrame::new(0x705, &[0x05]).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(10_000), &mut plan);
        assert!(node.heartbeat_status(remote).is_alive());

        node.request_reset(ResetType::Communication);
        node.process(&mut transport, &TestClock(20_000), &mut plan); // re-boot
        while transport.next_to_transmit().is_some() {}
        assert_eq!(
            node.heartbeat_status(remote),
            HeartbeatMonitorState::Waiting
        );

        node.process(&mut transport, &TestClock(10_000_000), &mut plan);
        while let Some(evt) = node.next_heartbeat_event() {
            assert!(
                !matches!(evt, HeartbeatEvent::Timeout { .. }),
                "timeout fired from pre-reset monitor state"
            );
        }
    }

    // ---- SYNC (0x1005 / 0x1006 / 0x1007 / 0x1019) ----

    fn sync_frame() -> CanFrame {
        CanFrame::new(0x080, &[]).unwrap()
    }

    /// Drain the transmit mailbox, returning the frames on `cob_id`.
    fn drain_frames_with_id<const TX: usize, const RX: usize>(
        transport: &MailboxTransport<TX, RX>,
        cob_id: u16,
    ) -> heapless::Vec<CanFrame, 8> {
        let mut found = heapless::Vec::new();
        while let Some(f) = transport.next_to_transmit() {
            if f.raw_id() == cob_id {
                let _ = found.push(f);
            }
        }
        found
    }

    #[test]
    fn synchronous_rpdo_reaches_the_od_only_on_sync() {
        let mut hooks = FnHooks(|_, ctx: &mut ResetCtx<'_, EventTestOd>| {
            ctx.write_local(0x1400, 2, &[crate::pdo::engine::SYNC_CYCLIC_1])?;
            Ok(())
        });
        let (mut node, mut transport) = make_event_node_with_hooks(&mut hooks);

        transport
            .store_received(CanFrame::new(0x201, &[0xAA, 0xBB]).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(1000), &mut hooks);
        assert_eq!(node.od().output1, 0, "committed before the SYNC");
        assert!(node.next_event().is_none(), "event fired before the commit");

        transport.store_received(sync_frame()).unwrap();
        node.process(&mut transport, &TestClock(2000), &mut hooks);
        assert_eq!(node.od().output1, 0xAA);
        assert_eq!(node.od().output2, 0xBB);
        assert_eq!(node.next_event().unwrap().source, OdEventSource::Rpdo);
    }

    #[test]
    fn reset_restores_default_pdo_mappings() {
        let (mut node, mut transport) = make_event_node();
        let mut buf = [0u8; 4];
        node.read_local(0x1A00, 0, &mut buf).unwrap();
        let tpdo_mapping_count = buf[0];
        node.read_local(0x1600, 0, &mut buf).unwrap();
        let rpdo_mapping_count = buf[0];
        assert!(tpdo_mapping_count > 0 && rpdo_mapping_count > 0);
        node.request_reset(ResetType::Communication);
        node.process(&mut transport, &TestClock(1000), &mut ());
        node.read_local(0x1A00, 0, &mut buf).unwrap();
        assert_eq!(buf[0], tpdo_mapping_count);
        node.read_local(0x1600, 0, &mut buf).unwrap();
        assert_eq!(buf[0], rpdo_mapping_count);
    }

    #[test]
    fn sync_tpdo_samples_after_the_rpdo_commit() {
        let mut hooks = FnHooks(|_, ctx: &mut ResetCtx<'_, EventTestOd>| {
            ctx.write_local(0x1400, 2, &[crate::pdo::engine::SYNC_CYCLIC_1])?;
            ctx.write_local(0x1800, 2, &[crate::pdo::engine::SYNC_CYCLIC_1])?;
            ctx.write_local(0x1800, 1, &0x8000_0181u32.to_le_bytes())?;
            ctx.write_local(0x1A00, 0, &[0])?;
            ctx.write_local(0x1A00, 1, &0x6200_0108u32.to_le_bytes())?;
            ctx.write_local(0x1A00, 0, &[1])?;
            ctx.write_local(0x1800, 1, &0x0000_0181u32.to_le_bytes())?;
            Ok(())
        });
        let (mut node, mut transport) = make_event_node_with_hooks(&mut hooks);

        transport
            .store_received(CanFrame::new(0x201, &[0x77, 0x00]).unwrap())
            .unwrap();
        transport.store_received(sync_frame()).unwrap();
        node.process(&mut transport, &TestClock(1000), &mut hooks);

        let tpdos = drain_frames_with_id(&transport, 0x181);
        assert_eq!(tpdos.len(), 1);
        assert_eq!(tpdos[0].data(), &[0x77]);
    }

    #[test]
    fn leaving_operational_discards_buffered_rpdo() {
        let mut hooks = FnHooks(|_, ctx: &mut ResetCtx<'_, EventTestOd>| {
            ctx.write_local(0x1400, 2, &[crate::pdo::engine::SYNC_CYCLIC_1])?;
            Ok(())
        });
        let (mut node, mut transport) = make_event_node_with_hooks(&mut hooks);

        transport
            .store_received(CanFrame::new(0x201, &[0xAA, 0xBB]).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(1000), &mut hooks);

        transport
            .store_received(CanFrame::new(0x000, &[0x80, 0x01]).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(2000), &mut hooks);
        assert_eq!(node.state(), NmtState::PreOperational);
        transport
            .store_received(CanFrame::new(0x000, &[0x01, 0x01]).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(3000), &mut hooks);
        assert_eq!(node.state(), NmtState::Operational);

        transport.store_received(sync_frame()).unwrap();
        node.process(&mut transport, &TestClock(4000), &mut hooks);
        assert_eq!(node.od().output1, 0);
    }

    // An OD that declares the SYNC objects (0x1005/0x1006/0x1007/0x1019) via COMM_DEFAULTS.
    #[derive(Clone, Default)]
    struct SyncOd;

    impl ObjectDictionary for SyncOd {
        type Comm = FixedCommStorage<0, 0, 0, 0, 0>;

        const COMM_DEFAULTS: CommDefaults = CommDefaults {
            sync_cob_id: Some((0x080, AccessType::Rw)),
            sync_period_us: Some((0, AccessType::Rw)),
            sync_window_us: Some((0, AccessType::Rw)),
            sync_counter_overflow: Some((0, AccessType::Rw)),
            ..CommDefaults::EMPTY
        };

        fn lookup(&self, _index: u16, _subindex: u8) -> Option<&'static OdEntryMeta> {
            None
        }
        fn read(&self, _index: u16, _subindex: u8, _buf: &mut [u8]) -> Result<usize, OdError> {
            Err(OdError::NotFound)
        }
        fn write(&mut self, _index: u16, _subindex: u8, _data: &[u8]) -> Result<(), OdError> {
            Err(OdError::NotFound)
        }
        fn sub_count(&self, _: u16) -> Option<u8> {
            None
        }
    }

    struct SyncPlan {
        sync_cob_id: u32,
        cycle_period_us: u32,
        sync_window_us: u32,
        counter_overflow: u8,
    }

    impl<OD: ObjectDictionary> NodeHooks<OD> for SyncPlan {
        fn on_reset(&mut self, _cause: ResetCause, ctx: &mut ResetCtx<'_, OD>) -> Result<(), ResetError> {
            // 0x1019 must be written while 0x1006 == 0 (CiA 301).
            ctx.write_local(0x1006, 0, &0u32.to_le_bytes())?;
            ctx.write_local(0x1019, 0, &[self.counter_overflow])?;
            ctx.write_local(0x1005, 0, &self.sync_cob_id.to_le_bytes())?;
            ctx.write_local(0x1007, 0, &self.sync_window_us.to_le_bytes())?;
            ctx.write_local(0x1006, 0, &self.cycle_period_us.to_le_bytes())?;
            Ok(())
        }
    }

    fn make_sync_node_with_plan(
        plan: &mut SyncPlan,
    ) -> (Node<SyncOd, 0, 0>, MailboxTransport<32, 32>) {
        let config = NodeConfig {
            node_id: NodeId::new(1).unwrap(),
            heartbeat_interval_ms: 0,
            auto_start: true,
            identity: LssIdentity::default(),
        };
        let mut node: Node<SyncOd, 0, 0> = Node::new(config, SyncOd);
        let mut transport = MailboxTransport::<32, 32>::new();
        node.process(&mut transport, &TestClock(0), plan);
        while transport.next_to_transmit().is_some() {}
        (node, transport)
    }

    fn sync_plan(sync_cob_id: u32, cycle_period_us: u32, counter_overflow: u8) -> SyncPlan {
        SyncPlan {
            sync_cob_id,
            cycle_period_us,
            sync_window_us: 0,
            counter_overflow,
        }
    }

    #[test]
    fn sync_cob_id_defaults_and_follows_1005() {
        let mut plan = sync_plan(0x080, 0, 0);
        let (node, _) = make_sync_node_with_plan(&mut plan);
        assert_eq!(node.sync_cob_id(), Some(0x080));
        assert_eq!(node.sync_period_us(), 0, "consumer only without bit 30");
        assert_eq!(node.sync_window_us(), 0, "missing/zero 0x1007 is unlimited");

        let mut plan2 = sync_plan(0x123, 0, 0);
        let (node, _) = make_sync_node_with_plan(&mut plan2);
        assert_eq!(node.sync_cob_id(), Some(0x123));
    }

    #[test]
    fn sync_consumer_obeys_counter_configuration() {
        let uncounted: &[&[u8]] = &[&[]];
        let counted: &[&[u8]] = &[&[0], &[3], &[4], &[255]];
        for (overflow, valid, invalid) in [
            (0, uncounted, [&[1][..], &[0, 0][..]]),
            (3, counted, [&[][..], &[0, 0][..]]),
        ] {
            let mut plan = sync_plan(0x080, 0, overflow);
            let (mut node, mut transport) = make_sync_node_with_plan(&mut plan);
            for payload in invalid {
                transport
                    .store_received(CanFrame::new(0x080, payload).unwrap())
                    .unwrap();
                node.process(&mut transport, &TestClock(1000), &mut plan);
                assert!(!node.sync_window.allows_transmit(1000));
            }
            assert_eq!(node.sync_length_errors(), 2);
            for payload in valid {
                node.sync_window.reset();
                transport
                    .store_received(CanFrame::new(0x080, payload).unwrap())
                    .unwrap();
                node.process(&mut transport, &TestClock(1000), &mut plan);
                assert!(node.sync_window.allows_transmit(1000), "payload {payload:?}");
                assert_eq!(node.sync_length_errors(), 2);
            }
        }
    }

    #[test]
    fn sync_length_errors_count_only_the_configured_id_and_survive_reset() {
        let (mut node, mut transport) = make_event_node();
        for (id, expected) in [(0x081, 0), (0x080, 1)] {
            transport
                .store_received(CanFrame::new(id, &[1]).unwrap())
                .unwrap();
            node.process(&mut transport, &TestClock(1000), &mut ());
            assert_eq!(node.sync_length_errors(), expected);
        }
        node.request_reset(ResetType::Communication);
        assert_eq!(node.sync_length_errors(), 1);
    }

    #[test]
    #[should_panic(expected = "OD 0x1005 contains an invalid or unsupported")]
    fn node_new_rejects_an_invalid_static_sync_cob_id() {
        struct BadSyncCobOd;
        impl ObjectDictionary for BadSyncCobOd {
            type Comm = FixedCommStorage<0, 0, 0, 0, 0>;
            const COMM_DEFAULTS: CommDefaults = CommDefaults {
                sync_cob_id: Some((0, AccessType::Rw)),
                ..CommDefaults::EMPTY
            };
            fn lookup(&self, _: u16, _: u8) -> Option<&'static OdEntryMeta> { None }
            fn read(&self, _: u16, _: u8, _: &mut [u8]) -> Result<usize, OdError> { Err(OdError::NotFound) }
            fn write(&mut self, _: u16, _: u8, _: &[u8]) -> Result<(), OdError> { Err(OdError::NotFound) }
            fn sub_count(&self, _: u16) -> Option<u8> { None }
        }
        let _node: Node<BadSyncCobOd, 0, 0> = Node::new(
            NodeConfig {
                node_id: NodeId::new(1).unwrap(),
                heartbeat_interval_ms: 0,
                auto_start: true,
                identity: LssIdentity::default(),
            },
            BadSyncCobOd,
        );
    }

    #[test]
    #[should_panic(expected = "OD 0x1019 contains an invalid")]
    fn node_new_rejects_an_invalid_static_sync_counter_overflow() {
        struct BadSyncOverflowOd;
        impl ObjectDictionary for BadSyncOverflowOd {
            type Comm = FixedCommStorage<0, 0, 0, 0, 0>;
            const COMM_DEFAULTS: CommDefaults = CommDefaults {
                sync_counter_overflow: Some((241, AccessType::Rw)),
                ..CommDefaults::EMPTY
            };
            fn lookup(&self, _: u16, _: u8) -> Option<&'static OdEntryMeta> { None }
            fn read(&self, _: u16, _: u8, _: &mut [u8]) -> Result<usize, OdError> { Err(OdError::NotFound) }
            fn write(&mut self, _: u16, _: u8, _: &[u8]) -> Result<(), OdError> { Err(OdError::NotFound) }
            fn sub_count(&self, _: u16) -> Option<u8> { None }
        }
        let _node: Node<BadSyncOverflowOd, 0, 0> = Node::new(
            NodeConfig {
                node_id: NodeId::new(1).unwrap(),
                heartbeat_interval_ms: 0,
                auto_start: true,
                identity: LssIdentity::default(),
            },
            BadSyncOverflowOd,
        );
    }

    #[test]
    fn sdo_write_to_1005_relocates_the_consumer() {
        let mut plan = sync_plan(0x080, 0, 0);
        let (mut node, mut transport) = make_sync_node_with_plan(&mut plan);

        transport
            .store_received(
                CanFrame::new(0x601, &[0x23, 0x05, 0x10, 0x00, 0x23, 0x01, 0x00, 0x00]).unwrap(),
            )
            .unwrap();
        node.process(&mut transport, &TestClock(1000), &mut plan);

        assert_eq!(node.sync_cob_id(), Some(0x123));
    }

    #[test]
    fn sdo_write_to_1007_updates_the_synchronous_window() {
        let mut plan = sync_plan(0x080, 0, 0);
        let (mut node, mut transport) = make_sync_node_with_plan(&mut plan);

        transport
            .store_received(
                CanFrame::new(0x601, &[0x23, 0x07, 0x10, 0x00, 0xEE, 0x02, 0x00, 0x00]).unwrap(),
            )
            .unwrap();
        node.process(&mut transport, &TestClock(1_000), &mut plan);

        let response = transport.next_to_transmit().expect("SDO response");
        assert_eq!(response.data()[0], 0x60);
        assert_eq!(node.sync_window_us(), 750);
    }

    #[test]
    fn sdo_write_to_1005_rejects_unsupported_and_colliding_ids() {
        for value in [
            crate::sync::SYNC_FRAME_29BIT | 0x080,
            0x8000_0000,
            0x0000_0000,
            0x0000_0601,
        ] {
            let mut plan = sync_plan(0x080, 0, 0);
            let (mut node, mut transport) = make_sync_node_with_plan(&mut plan);
            let mut req = [0x23u8, 0x05, 0x10, 0x00, 0, 0, 0, 0];
            req[4..].copy_from_slice(&value.to_le_bytes());
            transport
                .store_received(CanFrame::new(0x601, &req).unwrap())
                .unwrap();
            node.process(&mut transport, &TestClock(1000), &mut plan);

            let resp = transport.next_to_transmit().expect("SDO response");
            assert_eq!(resp.data()[0], 0x80, "expected abort for {value:#010X}");
            assert_eq!(
                node.sync_cob_id(),
                Some(0x080),
                "SYNC moved despite the abort for {value:#010X}"
            );
        }
    }

    #[test]
    fn sync_producer_runs_on_the_communication_cycle_period() {
        let mut plan = sync_plan(crate::sync::SYNC_GEN | 0x080, 10_000, 0);
        let (mut node, mut transport) = make_sync_node_with_plan(&mut plan);
        assert_eq!(node.sync_period_us(), 10_000);

        node.process(&mut transport, &TestClock(9_000), &mut plan);
        assert!(drain_frames_with_id(&transport, 0x080).is_empty());

        node.process(&mut transport, &TestClock(10_000), &mut plan);
        let syncs = drain_frames_with_id(&transport, 0x080);
        assert_eq!(syncs.len(), 1);
        assert_eq!(syncs[0].raw_dlc(), 0, "no counter byte without 0x1019");
    }

    #[test]
    fn sync_producer_emits_counter_when_1019_is_set() {
        let mut plan = sync_plan(crate::sync::SYNC_GEN | 0x080, 10_000, 2);
        let (mut node, mut transport) = make_sync_node_with_plan(&mut plan);

        node.process(&mut transport, &TestClock(10_000), &mut plan);
        node.process(&mut transport, &TestClock(20_000), &mut plan);
        node.process(&mut transport, &TestClock(30_000), &mut plan);

        let syncs = drain_frames_with_id(&transport, 0x080);
        assert_eq!(syncs.len(), 3);
        let counters: heapless::Vec<u8, 8> = syncs.iter().map(|f| f.data()[0]).collect();
        assert_eq!(counters.as_slice(), &[1, 2, 1]);
    }

    #[test]
    fn sync_acyclic_tpdo_fires_on_a_later_pulse() {
        let mut hooks = FnHooks(|_, ctx: &mut ResetCtx<'_, EventTestOd>| {
            ctx.write_local(0x1800, 2, &[crate::pdo::engine::SYNC_ACYCLIC])?;
            Ok(())
        });
        let (mut node, mut transport) = make_event_node_with_hooks(&mut hooks);

        node.notify_changed(0x6000, 1);
        node.process(&mut transport, &TestClock(1000), &mut hooks);
        assert!(drain_frames_with_id(&transport, 0x181).is_empty());

        node.process(&mut transport, &TestClock(2000), &mut hooks);
        assert!(drain_frames_with_id(&transport, 0x181).is_empty());

        transport.store_received(sync_frame()).unwrap();
        node.process(&mut transport, &TestClock(3000), &mut hooks);
        assert_eq!(
            drain_frames_with_id(&transport, 0x181).len(),
            1,
            "type-0 trigger lost between pulses"
        );

        transport.store_received(sync_frame()).unwrap();
        node.process(&mut transport, &TestClock(4000), &mut hooks);
        assert!(drain_frames_with_id(&transport, 0x181).is_empty());
    }

    #[test]
    fn leaving_operational_discards_latched_sync_acyclic_trigger() {
        let mut hooks = FnHooks(|_, ctx: &mut ResetCtx<'_, EventTestOd>| {
            ctx.write_local(0x1800, 2, &[crate::pdo::engine::SYNC_ACYCLIC])?;
            Ok(())
        });
        let (mut node, mut transport) = make_event_node_with_hooks(&mut hooks);

        node.notify_changed(0x6000, 1);
        node.process(&mut transport, &TestClock(1000), &mut hooks);

        transport
            .store_received(CanFrame::new(0x000, &[0x80, 0x01]).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(2000), &mut hooks);
        transport
            .store_received(CanFrame::new(0x000, &[0x01, 0x01]).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(3000), &mut hooks);
        while transport.next_to_transmit().is_some() {}

        transport.store_received(sync_frame()).unwrap();
        node.process(&mut transport, &TestClock(4000), &mut hooks);
        assert!(drain_frames_with_id(&transport, 0x181).is_empty());
    }

    #[test]
    fn no_sync_produced_without_the_generator_bit() {
        let mut plan = sync_plan(0x080, 10_000, 0);
        let (mut node, mut transport) = make_sync_node_with_plan(&mut plan);
        assert_eq!(node.sync_period_us(), 0);
        node.process(&mut transport, &TestClock(50_000), &mut plan);
        assert!(drain_frames_with_id(&transport, 0x080).is_empty());
    }

    struct WindowTpdoOd;
    static WINDOW_TPDOS: &[PdoDefault] = &[PdoDefault {
        number: PdoNumber::of::<1>(),
        comm: crate::comm::PdoComm {
            cob: CobIdSource::Absolute(0x181),
            transmission_type: crate::pdo::TransmissionType::SyncCyclic(1),
            inhibit_100us: 0,
            timer_ms: 0,
            sync_start: 0,
        },
        mapping: &[],
        kind: MappingKindDefault::Immutable,
    }];
    impl ObjectDictionary for WindowTpdoOd {
        type Comm = FixedCommStorage<1, 0, 0, 0, 0>;
        const COMM_DEFAULTS: CommDefaults = CommDefaults {
            sync_cob_id: Some((0x080, AccessType::Rw)),
            sync_window_us: Some((500, AccessType::Rw)),
            tpdos: WINDOW_TPDOS,
            ..CommDefaults::EMPTY
        };
        fn lookup(&self, _: u16, _: u8) -> Option<&'static OdEntryMeta> { None }
        fn read(&self, _: u16, _: u8, _: &mut [u8]) -> Result<usize, OdError> { Err(OdError::NotFound) }
        fn write(&mut self, _: u16, _: u8, _: &[u8]) -> Result<(), OdError> { Err(OdError::NotFound) }
        fn sub_count(&self, _: u16) -> Option<u8> { None }
    }

    fn make_window_tpdo_node() -> Node<WindowTpdoOd, 1, 0> {
        let config = NodeConfig {
            node_id: NodeId::new(1).unwrap(),
            heartbeat_interval_ms: 0,
            auto_start: true,
            identity: LssIdentity::default(),
        };
        Node::new(config, WindowTpdoOd)
    }

    #[test]
    fn refused_sync_tpdo_retries_inside_1007_window() {
        let mut node = make_window_tpdo_node();
        let mut transport = MailboxTransport::<1, 32>::new();

        node.process(&mut transport, &TestClock(0), &mut ());
        transport.store_received(sync_frame()).unwrap();
        node.process(&mut transport, &TestClock(1_000), &mut ());
        let boot = transport.next_to_transmit().expect("boot-up frame");
        assert_eq!(boot.raw_id(), 0x701);
        assert!(transport.next_to_transmit().is_none());

        node.process(&mut transport, &TestClock(1_500), &mut ());
        let tpdo = transport.next_to_transmit().expect("retried TPDO");
        assert_eq!(tpdo.raw_id(), 0x181);
    }

    #[test]
    fn refused_sync_tpdo_is_discarded_after_1007_window() {
        let mut node = make_window_tpdo_node();
        let mut transport = MailboxTransport::<1, 32>::new();

        node.process(&mut transport, &TestClock(0), &mut ());
        transport.store_received(sync_frame()).unwrap();
        node.process(&mut transport, &TestClock(1_000), &mut ());
        let _ = transport.next_to_transmit().expect("boot-up frame");

        node.process(&mut transport, &TestClock(1_501), &mut ());
        assert!(
            transport.next_to_transmit().is_none(),
            "stale synchronous TPDO escaped after the window"
        );

        transport.store_received(sync_frame()).unwrap();
        node.process(&mut transport, &TestClock(2_000), &mut ());
        let tpdo = transport.next_to_transmit().expect("fresh-cycle TPDO");
        assert_eq!(tpdo.raw_id(), 0x181);
    }

    #[test]
    fn nmt_reset_discards_a_refused_sync_tpdo_and_window_state() {
        let mut node = make_window_tpdo_node();
        let mut transport = MailboxTransport::<1, 32>::new();

        node.process(&mut transport, &TestClock(0), &mut ());
        transport.store_received(sync_frame()).unwrap();
        node.process(&mut transport, &TestClock(1_000), &mut ());

        transport
            .store_received(CanFrame::new(0x000, &[0x82, 0x01]).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(1_100), &mut ());
        let _ = transport
            .next_to_transmit()
            .expect("original boot-up frame");

        node.process(&mut transport, &TestClock(1_200), &mut ());
        let reboot = transport.next_to_transmit().expect("reset boot-up frame");
        assert_eq!(reboot.raw_id(), 0x701);
        node.process(&mut transport, &TestClock(1_300), &mut ());
        assert!(
            transport.next_to_transmit().is_none(),
            "pre-reset synchronous TPDO survived the communication reset"
        );
    }

    struct SyncWithPdosOd;
    static EMPTY_TPDOS: &[PdoDefault] = &[PdoDefault {
        number: PdoNumber::of::<1>(),
        comm: crate::comm::PdoComm {
            cob: CobIdSource::NodeRelative {
                base: 0x180,
                flags: 0,
            },
            transmission_type: crate::pdo::TransmissionType::EventDriven,
            inhibit_100us: 0,
            timer_ms: 0,
            sync_start: 0,
        },
        mapping: &[],
        kind: MappingKindDefault::Immutable,
    }];
    static EMPTY_RPDOS: &[PdoDefault] = &[PdoDefault {
        number: PdoNumber::of::<1>(),
        comm: crate::comm::PdoComm {
            cob: CobIdSource::NodeRelative {
                base: 0x200,
                flags: 0,
            },
            transmission_type: crate::pdo::TransmissionType::EventDriven,
            inhibit_100us: 0,
            timer_ms: 0,
            sync_start: 0,
        },
        mapping: &[],
        kind: MappingKindDefault::Immutable,
    }];
    impl ObjectDictionary for SyncWithPdosOd {
        type Comm = FixedCommStorage<1, 1, 0, 0, 0>;
        const COMM_DEFAULTS: CommDefaults = CommDefaults {
            sync_cob_id: Some((0x080, AccessType::Rw)),
            sync_period_us: Some((0, AccessType::Rw)),
            sync_window_us: Some((0, AccessType::Rw)),
            sync_counter_overflow: Some((0, AccessType::Rw)),
            tpdos: EMPTY_TPDOS,
            rpdos: EMPTY_RPDOS,
            ..CommDefaults::EMPTY
        };
        fn lookup(&self, _: u16, _: u8) -> Option<&'static OdEntryMeta> { None }
        fn read(&self, _: u16, _: u8, _: &mut [u8]) -> Result<usize, OdError> { Err(OdError::NotFound) }
        fn write(&mut self, _: u16, _: u8, _: &[u8]) -> Result<(), OdError> { Err(OdError::NotFound) }
        fn sub_count(&self, _: u16) -> Option<u8> { None }
    }

    fn make_sync_node_with_pdos() -> (Node<SyncWithPdosOd, 1, 1>, MailboxTransport<32, 32>) {
        let config = NodeConfig {
            node_id: NodeId::new(1).unwrap(),
            heartbeat_interval_ms: 0,
            auto_start: true,
            identity: LssIdentity::default(),
        };
        let mut node: Node<SyncWithPdosOd, 1, 1> = Node::new(config, SyncWithPdosOd);
        let mut transport = MailboxTransport::<32, 32>::new();
        node.process(&mut transport, &TestClock(0), &mut ());
        while transport.next_to_transmit().is_some() {}
        (node, transport)
    }

    #[test]
    fn sdo_write_to_1005_rejects_ids_other_services_own() {
        for (value, what) in [
            (0x0000_0201u32, "RPDO1"),
            (0x0000_0181, "TPDO1"),
            (0x0000_0081, "EMCY"),
            (0x0000_0701, "own heartbeat"),
            (0x0000_07E5, "LSS request"),
            (0x0000_07E4, "LSS response"),
            (0x0000_0601, "SDO request"),
            (0x0000_0581, "SDO response"),
        ] {
            let (mut node, mut transport) = make_sync_node_with_pdos();
            let mut req = [0x23u8, 0x05, 0x10, 0x00, 0, 0, 0, 0];
            req[4..].copy_from_slice(&value.to_le_bytes());
            transport
                .store_received(CanFrame::new(0x601, &req).unwrap())
                .unwrap();
            node.process(&mut transport, &TestClock(1000), &mut ());

            let resp = transport.next_to_transmit().expect("SDO response");
            assert_eq!(resp.data()[0], 0x80, "expected abort for {what}");
            assert_eq!(
                u32::from_le_bytes(resp.data()[4..8].try_into().unwrap()),
                0x0604_0043,
                "wrong abort code for {what}"
            );
            assert_eq!(node.sync_cob_id(), Some(0x080), "SYNC moved onto {what}");
        }
    }

    #[test]
    fn sdo_write_to_1005_allows_a_free_cob_id() {
        let (mut node, mut transport) = make_sync_node_with_pdos();
        transport
            .store_received(
                CanFrame::new(0x601, &[0x23, 0x05, 0x10, 0x00, 0x23, 0x01, 0x00, 0x00]).unwrap(),
            )
            .unwrap();
        node.process(&mut transport, &TestClock(1000), &mut ());

        let resp = transport.next_to_transmit().expect("SDO response");
        assert_eq!(resp.data()[0], 0x60, "download should be accepted");
        assert_eq!(node.sync_cob_id(), Some(0x123));
    }

    #[test]
    #[should_panic(expected = "COB-ID")]
    fn node_new_rejects_a_sync_cob_id_that_collides_with_a_pdo() {
        struct SyncCollidePdoOd;
        impl ObjectDictionary for SyncCollidePdoOd {
            type Comm = FixedCommStorage<1, 1, 0, 0, 8>;
            const COMM_DEFAULTS: CommDefaults = CommDefaults {
                sync_cob_id: Some((0x201, AccessType::Rw)),
                tpdos: EVENT_TPDOS,
                rpdos: EVENT_RPDOS,
                ..CommDefaults::EMPTY
            };
            fn lookup(&self, _: u16, _: u8) -> Option<&'static OdEntryMeta> { None }
            fn read(&self, _: u16, _: u8, _: &mut [u8]) -> Result<usize, OdError> { Err(OdError::NotFound) }
            fn write(&mut self, _: u16, _: u8, _: &[u8]) -> Result<(), OdError> { Err(OdError::NotFound) }
            fn sub_count(&self, _: u16) -> Option<u8> { None }
        }
        let _node: Node<SyncCollidePdoOd, 1, 1> = Node::new(
            NodeConfig {
                node_id: NodeId::new(1).unwrap(),
                heartbeat_interval_ms: 0,
                auto_start: true,
                identity: LssIdentity::default(),
            },
            SyncCollidePdoOd,
        );
    }

    #[test]
    fn sdo_write_to_1019_enforces_the_counter_range() {
        for (value, accepted) in [
            (0u8, true),
            (1, false),
            (2, true),
            (240, true),
            (241, false),
        ] {
            let mut plan = sync_plan(0x080, 0, 0);
            let (mut node, mut transport) = make_sync_node_with_plan(&mut plan);
            transport
                .store_received(
                    CanFrame::new(0x601, &[0x2F, 0x19, 0x10, 0x00, value, 0, 0, 0]).unwrap(),
                )
                .unwrap();
            node.process(&mut transport, &TestClock(1000), &mut plan);

            let resp = transport.next_to_transmit().expect("SDO response");
            if accepted {
                assert_eq!(resp.data()[0], 0x60, "0x1019 = {value} should be accepted");
            } else {
                assert_eq!(resp.data()[0], 0x80, "0x1019 = {value} should abort");
            }
        }
    }

    #[test]
    fn refused_sync_transmission_is_retried_without_advancing_the_counter() {
        let config = NodeConfig {
            node_id: NodeId::new(1).unwrap(),
            heartbeat_interval_ms: 0,
            auto_start: true,
            identity: LssIdentity::default(),
        };
        let mut node: Node<SyncOd, 0, 0> = Node::new(config, SyncOd);
        let mut plan = sync_plan(crate::sync::SYNC_GEN | 0x080, 10_000, 3);
        let mut transport = MailboxTransport::<1, 32>::new();

        node.process(&mut transport, &TestClock(0), &mut plan); // boot fills TX; producer arms
        node.process(&mut transport, &TestClock(10_000), &mut plan); // pulse due, refused
        node.process(&mut transport, &TestClock(20_000), &mut plan); // still refused

        let boot = transport.next_to_transmit().expect("queued boot-up frame");
        assert_eq!(boot.raw_id(), 0x701);
        assert!(
            transport.next_to_transmit().is_none(),
            "SYNC was queued despite a full TX queue"
        );

        // With room again, the retained pulse goes out carrying counter 1.
        node.process(&mut transport, &TestClock(30_000), &mut plan);
        let syncs = drain_frames_with_id(&transport, 0x080);
        assert_eq!(syncs.len(), 1);
        assert_eq!(syncs[0].data(), &[1], "counter advanced on refused sends");
    }

    #[test]
    fn nmt_reset_restarts_the_sync_producer_cycle() {
        let mut plan = sync_plan(crate::sync::SYNC_GEN | 0x080, 10_000, 3);
        let (mut node, mut transport) = make_sync_node_with_plan(&mut plan);

        node.process(&mut transport, &TestClock(10_000), &mut plan);
        node.process(&mut transport, &TestClock(20_000), &mut plan);
        let before = drain_frames_with_id(&transport, 0x080);
        assert_eq!(before.len(), 2);
        assert_eq!(before[1].data(), &[2]);

        transport
            .store_received(CanFrame::new(0x000, &[0x82, 0x01]).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(30_000), &mut plan);
        while transport.next_to_transmit().is_some() {}

        node.process(&mut transport, &TestClock(31_000), &mut plan);
        while transport.next_to_transmit().is_some() {}

        node.process(&mut transport, &TestClock(40_999), &mut plan);
        assert!(
            drain_frames_with_id(&transport, 0x080).is_empty(),
            "pulse fired before the post-reset cycle elapsed"
        );
        node.process(&mut transport, &TestClock(41_000), &mut plan);
        let after = drain_frames_with_id(&transport, 0x080);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].data(), &[1], "counter carried across the reset");
    }

    #[test]
    fn nmt_session_counts_stop_and_start_in_same_process_batch() {
        let (mut node, mut transport) = make_event_node();
        node.process(&mut transport, &TestClock(0), &mut ());
        transport
            .store_received(NmtCommand::StartRemoteNode.to_frame(1))
            .unwrap();
        node.process(&mut transport, &TestClock(1_000), &mut ());
        assert_eq!(node.state(), NmtState::Operational);
        let before = node.nmt_session();

        transport
            .store_received(NmtCommand::StopRemoteNode.to_frame(1))
            .unwrap();
        transport
            .store_received(NmtCommand::StartRemoteNode.to_frame(1))
            .unwrap();
        node.process(&mut transport, &TestClock(2_000), &mut ());

        assert_eq!(node.state(), NmtState::Operational);
        assert_eq!(node.nmt_session().raw(), before.raw().wrapping_add(2));
    }

    #[test]
    fn nmt_session_ignores_other_nodes_noops_and_idle_cleanup() {
        let (mut node, mut transport) = make_hb_node();
        let mut plan = HbPlan {
            producer_time: 0,
            consumer: [0; 3],
        };
        let initial = node.nmt_session();
        assert_eq!(initial.raw(), 0);

        node.process(&mut transport, &TestClock(0), &mut plan);
        assert_eq!(node.state(), NmtState::PreOperational);
        assert_eq!(node.nmt_session().raw(), 1);

        for t in [1_000, 2_000, 3_000] {
            node.process(&mut transport, &TestClock(t), &mut plan);
            assert_eq!(node.nmt_session().raw(), 1);
        }

        transport
            .store_received(NmtCommand::StopRemoteNode.to_frame(2))
            .unwrap();
        node.process(&mut transport, &TestClock(4_000), &mut plan);
        assert_eq!(node.state(), NmtState::PreOperational);
        assert_eq!(node.nmt_session().raw(), 1);

        transport
            .store_received(NmtCommand::StopRemoteNode.to_frame(0))
            .unwrap();
        node.process(&mut transport, &TestClock(5_000), &mut plan);
        assert_eq!(node.state(), NmtState::Stopped);
        assert_eq!(node.nmt_session().raw(), 2);

        for t in [6_000, 7_000] {
            node.process(&mut transport, &TestClock(t), &mut plan);
            assert_eq!(node.nmt_session().raw(), 2);
        }
        transport
            .store_received(NmtCommand::StopRemoteNode.to_frame(1))
            .unwrap();
        node.process(&mut transport, &TestClock(8_000), &mut plan);
        assert_eq!(node.nmt_session().raw(), 2);

        transport
            .store_received(NmtCommand::StartRemoteNode.to_frame(1))
            .unwrap();
        node.process(&mut transport, &TestClock(9_000), &mut plan);
        assert_eq!(node.state(), NmtState::Operational);
        assert_eq!(node.nmt_session().raw(), 3);

        transport
            .store_received(NmtCommand::StartRemoteNode.to_frame(0))
            .unwrap();
        node.process(&mut transport, &TestClock(10_000), &mut plan);
        assert_eq!(node.nmt_session().raw(), 3);
    }

    #[test]
    fn nmt_session_counts_resets_escalation_request_reset_and_auto_start() {
        let config = NodeConfig {
            node_id: NodeId::new(1).unwrap(),
            heartbeat_interval_ms: 0,
            auto_start: true,
            identity: LssIdentity::default(),
        };
        let mut node: Node<HbOd, 0, 0> = Node::new(config, HbOd);
        let mut plan = HbPlan {
            producer_time: 0,
            consumer: [0; 3],
        };
        let mut transport: MailboxTransport<8, 8> = MailboxTransport::new();
        assert_eq!(node.nmt_session().raw(), 0);

        node.process(&mut transport, &TestClock(0), &mut plan);
        assert_eq!(node.state(), NmtState::Operational);
        assert_eq!(node.nmt_session().raw(), 2);

        transport
            .store_received(NmtCommand::ResetCommunication.to_frame(1))
            .unwrap();
        transport
            .store_received(NmtCommand::ResetNode.to_frame(1))
            .unwrap();
        node.process(&mut transport, &TestClock(1_000), &mut plan);
        assert_eq!(node.state(), NmtState::Initializing);
        assert_eq!(node.nmt_session().raw(), 4);

        node.process(&mut transport, &TestClock(2_000), &mut plan);
        assert_eq!(node.state(), NmtState::Operational);
        assert_eq!(node.nmt_session().raw(), 6);

        node.request_reset(ResetType::Communication);
        assert_eq!(node.state(), NmtState::Initializing);
        assert_eq!(node.nmt_session().raw(), 7);

        node.process(&mut transport, &TestClock(3_000), &mut plan);
        assert_eq!(node.state(), NmtState::Operational);
        assert_eq!(node.nmt_session().raw(), 9);
    }

    #[test]
    fn heartbeat_boot_count_tracks_bootups_without_draining_events_and_survives_timeout_edit() {
        let remote = NodeId::new(5).unwrap();
        let unmonitored = NodeId::new(6).unwrap();
        let (mut node, mut transport) = make_hb_node();
        let mut plan = HbPlan {
            producer_time: 0,
            consumer: [(5 << 16) | 200, 0, 0],
        };
        node.process(&mut transport, &TestClock(0), &mut plan); // boot
        while transport.next_to_transmit().is_some() {}

        assert_eq!(node.heartbeat_boot_count(remote), Some(0));
        assert_eq!(node.heartbeat_boot_count(unmonitored), None);

        transport
            .store_received(CanFrame::new(0x705, &[0x00]).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(10_000), &mut plan);
        assert_eq!(node.heartbeat_boot_count(remote), Some(1));

        transport
            .store_received(CanFrame::new(0x705, &[0x05]).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(20_000), &mut plan);
        assert_eq!(node.heartbeat_boot_count(remote), Some(1));

        let entry = (5u32 << 16) | 500;
        let bytes = entry.to_le_bytes();
        let req = [0x23, 0x16, 0x10, 0x01, bytes[0], bytes[1], bytes[2], bytes[3]];
        transport
            .store_received(CanFrame::new(0x601, &req).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(30_000), &mut plan);
        let resp = transport.next_to_transmit().unwrap();
        assert_eq!(resp.data()[0], 0x60);
        assert_eq!(node.heartbeat_boot_count(remote), Some(1));

        transport
            .store_received(CanFrame::new(0x705, &[0x00]).unwrap())
            .unwrap();
        node.process(&mut transport, &TestClock(40_000), &mut plan);
        assert_eq!(node.heartbeat_boot_count(remote), Some(2));
        assert!(node.next_heartbeat_event().is_some());
    }

    #[test]
    fn repeated_process_calls_at_same_timestamp_do_not_double_fire() {
        let (mut node, mut transport) = make_hb_node();
        let mut plan = HbPlan {
            producer_time: 100, // 100 ms heartbeat
            consumer: [(5 << 16) | 200, 0, 0],
        };
        node.process(&mut transport, &TestClock(0), &mut plan); // boot
        while transport.next_to_transmit().is_some() {}
        let session = node.nmt_session();

        for _ in 0..8 {
            node.process(&mut transport, &TestClock(100_000), &mut plan);
        }
        assert_eq!(drain_heartbeats(&transport).len(), 1);
        assert_eq!(node.nmt_session(), session);

        let mut splan = sync_plan(crate::sync::SYNC_GEN | 0x080, 10_000, 0);
        let (mut sync_node, mut sync_transport) = make_sync_node_with_plan(&mut splan);
        for _ in 0..8 {
            sync_node.process(&mut sync_transport, &TestClock(10_000), &mut splan);
        }
        assert_eq!(drain_frames_with_id(&sync_transport, 0x080).len(), 1);
    }
}
