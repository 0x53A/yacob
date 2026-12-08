//! Standalone `SdoServer::process` / `process_with_context` adapter over the
//! inverted [`crate::sdo::codec::SdoServer`] codec, plus shared OD-to-SDO abort mapping.

use crate::hooks::{AbortReason, ObjectId};
use crate::nmt::NmtState;
use crate::od::{AccessType, Chunk, ObjectDictionary, OdError, OdEvent, OdEventSource};
#[cfg(test)]
use crate::sdo::codec::crc16_ccitt_update;
use crate::sdo::codec::{SdoHost, SdoReadOutcome, SdoWriteOutcome, DL_BUF};
pub use crate::sdo::codec::SdoServer;
use crate::sdo::protocol::*;
use heapless::Deque;

/// Re-export timeout constant for standalone tests.
pub(crate) use crate::sdo::codec::SDO_TIMEOUT_US;

/// Legacy SDO COB-ID list used by standalone `SdoServer::process_with_context` tests.
#[derive(Clone, Copy, Default)]
pub struct SdoCobIds<'a> {
    pub default_rx: u16,
    pub default_tx: u16,
    pub extra_rx: &'a [u16],
    pub extra_tx: &'a [u16],
}

impl SdoCobIds<'_> {
    pub fn claims(&self, cob: u16) -> bool {
        cob != 0
            && (cob == self.default_rx
                || cob == self.default_tx
                || self.extra_rx.contains(&cob)
                || self.extra_tx.contains(&cob))
    }
}

/// Legacy reserved COB-ID list used by standalone `SdoServer::process_with_context` tests.
#[derive(Clone, Copy, Default)]
pub struct ReservedCobIds<'a> {
    pub ids: &'a [u16],
    pub truncated: bool,
}

impl ReservedCobIds<'_> {
    pub fn claims(&self, cob: u16) -> bool {
        cob != 0 && (self.truncated || self.ids.contains(&cob))
    }
}

/// Per-request context for standalone [`SdoServer::process_with_context`].
#[derive(Clone, Copy)]
pub struct SdoContext<'a> {
    pub nmt_state: NmtState,
    pub now_us: u64,
    pub heartbeat_consumer_count: u8,
    pub cob_ids: SdoCobIds<'a>,
    pub reserved_cob_ids: ReservedCobIds<'a>,
    pub sync_cob_id: u16,
}

struct StandaloneOdHost<'a, OD: ObjectDictionary, const N: usize> {
    od: &'a mut OD,
    events: &'a mut Deque<OdEvent, N>,
    ctx: SdoContext<'a>,
}

impl<OD: ObjectDictionary, const N: usize> SdoHost for StandaloneOdHost<'_, OD, N> {
    fn on_read(
        &mut self,
        index: u16,
        sub: u8,
        offset: u32,
        is_initiate: bool,
        buf: &mut [u8],
    ) -> SdoReadOutcome {
        let Some(meta) = self.od.lookup(index, sub) else {
            return SdoReadOutcome::Abort(od_error_to_abort_od(self.od, index, OdError::NotFound));
        };
        if meta.access == AccessType::Wo {
            return SdoReadOutcome::Abort(AbortCode::WriteOnlyObject.into());
        }
        if is_initiate {
            let mut tmp = [0u8; DL_BUF];
            match self.od.read(index, sub, &mut tmp) {
                Ok(total) => {
                    let n = total.min(buf.len());
                    buf[..n].copy_from_slice(&tmp[..n]);
                    SdoReadOutcome::Chunk {
                        chunk: Chunk {
                            len: n,
                            total: Some(total as u32),
                            version: 0,
                        },
                        check_version: false,
                        snapshot: total > 4,
                        stack_inline: false,
                    }
                }
                Err(e) => SdoReadOutcome::Abort(od_read_abort(self.od, index, e)),
            }
        } else {
            // Snapshot copy at offset 0 into SdoServer::buf
            match self.od.read(index, sub, buf) {
                Ok(total) => {
                    let off = (offset as usize).min(total);
                    SdoReadOutcome::Chunk {
                        chunk: Chunk {
                            len: total - off,
                            total: Some(total as u32),
                            version: 0,
                        },
                        check_version: false,
                        snapshot: false,
                        stack_inline: false,
                    }
                }
                Err(e) => SdoReadOutcome::Abort(od_read_abort(self.od, index, e)),
            }
        }
    }

    fn on_write_begin(
        &mut self,
        index: u16,
        sub: u8,
        total: Option<u32>,
    ) -> SdoWriteOutcome {
        if is_pdo_config_index(index) && self.ctx.nmt_state == NmtState::Operational {
            return SdoWriteOutcome::Abort(AbortCode::DataTransferDeviceState.into());
        }
        let Some(meta) = self.od.lookup(index, sub) else {
            return SdoWriteOutcome::Abort(od_error_to_abort_od(self.od, index, OdError::NotFound));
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
        _crc_ok: bool,
    ) -> SdoWriteOutcome {
        let data = if !size_indicated {
            if let Some(expected) = self.od.lookup(index, sub).and_then(|m| m.data_type.size()) {
                &data[..expected.min(data.len())]
            } else {
                data
            }
        } else {
            data
        };
        if let Err(code) = validate_standalone_download(self.od, &self.ctx, index, sub, data) {
            return SdoWriteOutcome::Abort(code);
        }
        if let Err(e) = self.od.validate_write(index, sub, data) {
            return SdoWriteOutcome::Abort(od_write_abort(self.od, index, sub, data.len(), e));
        }
        match self.od.write(index, sub, data) {
            Ok(()) => {
                if self.events.is_full() {
                    let _ = self.events.pop_front();
                }
                let _ = self.events.push_back(OdEvent {
                    index,
                    subindex: sub,
                    source: OdEventSource::Sdo,
                });
                SdoWriteOutcome::Ok
            }
            Err(e) => SdoWriteOutcome::Abort(od_write_abort(self.od, index, sub, data.len(), e)),
        }
    }

    fn on_external_abort(&mut self, _obj: ObjectId, _reason: AbortReason) {}
}

struct DummyHost;
impl SdoHost for DummyHost {
    fn on_read(&mut self, _: u16, _: u8, _: u32, _: bool, _: &mut [u8]) -> SdoReadOutcome {
        SdoReadOutcome::Abort(AbortCode::GeneralError.into())
    }
    fn on_write_begin(&mut self, _: u16, _: u8, _: Option<u32>) -> SdoWriteOutcome {
        SdoWriteOutcome::Abort(AbortCode::GeneralError.into())
    }
    fn on_write_end(&mut self, _: u16, _: u8, _: &[u8], _: bool, _: bool) -> SdoWriteOutcome {
        SdoWriteOutcome::Abort(AbortCode::GeneralError.into())
    }
    fn on_external_abort(&mut self, _: ObjectId, _: AbortReason) {}
}

impl SdoServer {
    /// Standalone SDO processing (matching legacy test signature).
    pub fn process<OD: ObjectDictionary, const N: usize>(
        &mut self,
        req: &[u8; 8],
        od: &mut OD,
        resp: &mut [u8; 8],
        events: &mut Deque<OdEvent, N>,
        nmt_state: NmtState,
        now_us: u64,
    ) -> Result<(), ()> {
        self.process_with_context(
            req,
            od,
            resp,
            events,
            SdoContext {
                nmt_state,
                now_us,
                heartbeat_consumer_count: 0,
                cob_ids: SdoCobIds::default(),
                reserved_cob_ids: ReservedCobIds::default(),
                sync_cob_id: 0,
            },
        )
    }

    /// Standalone SDO processing with explicit NMT/COB-ID context.
    pub fn process_with_context<OD: ObjectDictionary, const N: usize>(
        &mut self,
        req: &[u8; 8],
        od: &mut OD,
        resp: &mut [u8; 8],
        events: &mut Deque<OdEvent, N>,
        ctx: SdoContext<'_>,
    ) -> Result<(), ()> {
        let now = ctx.now_us;
        let mut host = StandaloneOdHost { od, events, ctx };
        let out = self.process_frame(req, &mut host, now);
        // Standalone callers consume the reply immediately.
        let _ = self.take_reply();
        if let Some(r) = out {
            *resp = r;
            Ok(())
        } else {
            Err(())
        }
    }

    /// Standalone block-upload poll (for snapshot-backed standalone transfers).
    pub fn poll_block_upload(&mut self, now_us: u64) -> Option<[u8; 8]> {
        let mut dummy = DummyHost;
        self.poll_block_upload_with_host(&mut dummy, now_us)
    }
}

#[cfg(test)]
fn validate_pdo_cob_id_write(
    sdo_cobs: SdoCobIds<'_>,
    sync_cob_id: u16,
    index: u16,
    subindex: u8,
    data: &[u8],
) -> Result<(), AbortCode> {
    let is_comm_param = (0x1400..=0x15FF).contains(&index) || (0x1800..=0x19FF).contains(&index);
    if !is_comm_param || subindex != 1 || data.len() != 4 {
        return Ok(());
    }
    let raw = u32::from_le_bytes(data.try_into().unwrap());
    if raw & 0x3FFF_F800 != 0 {
        return Err(AbortCode::ValueRangeExceeded);
    }
    let cob = (raw & 0x7FF) as u16;
    if sdo_cobs.claims(cob) || (cob != 0 && cob == sync_cob_id) {
        return Err(AbortCode::ParameterIncompatibility);
    }
    Ok(())
}

#[cfg(test)]
fn validate_heartbeat_consumer_write<OD: ObjectDictionary>(
    od: &OD,
    sdo_cobs: SdoCobIds<'_>,
    sync_cob_id: u16,
    heartbeat_consumer_count: u8,
    index: u16,
    subindex: u8,
    data: &[u8],
) -> Result<(), AbortCode> {
    if index != 0x1016 || subindex == 0 || data.len() != 4 {
        return Ok(());
    }
    let raw = u32::from_le_bytes(data.try_into().unwrap());
    if raw >> 24 != 0 {
        return Err(AbortCode::ValueRangeExceeded);
    }
    if raw & 0xFFFF == 0 {
        return Ok(());
    }
    let node = (raw >> 16) & 0xFF;
    if node == 0 || node > 127 {
        return Err(AbortCode::ValueRangeExceeded);
    }
    if subindex <= heartbeat_consumer_count {
        let cob = 0x700 + node as u16;
        if sdo_cobs.claims(cob) || cob == sync_cob_id {
            return Err(AbortCode::ParameterIncompatibility);
        }
    }
    let count = od.sub_count(index).unwrap_or(0);
    let mut buf = [0u8; 4];
    for sub in 1..=count {
        if sub == subindex {
            continue;
        }
        if od.read(index, sub, &mut buf).is_ok() {
            let other = u32::from_le_bytes(buf);
            if other & 0xFFFF != 0 && (other >> 16) & 0xFF == node {
                return Err(AbortCode::ParameterIncompatibility);
            }
        }
    }
    Ok(())
}

fn validate_standalone_download<OD: ObjectDictionary>(
    od: &OD,
    ctx: &SdoContext<'_>,
    index: u16,
    subindex: u8,
    data: &[u8],
) -> Result<(), SdoAbort> {
    if index == 0x1005 && subindex == 0 && data.len() == 4 {
        let raw = u32::from_le_bytes(data.try_into().unwrap());
        if !crate::sync::is_supported_sync_cob_id(raw) {
            return Err(AbortCode::ValueRangeExceeded.into());
        }
        let cob = (raw & 0x7FF) as u16;
        if ctx.cob_ids.claims(cob) || ctx.reserved_cob_ids.claims(cob) {
            return Err(AbortCode::ParameterIncompatibility.into());
        }
    }
    if index == 0x1019 && subindex == 0 && !data.is_empty() {
        if !crate::sync::is_valid_sync_counter_overflow(data[0]) {
            return Err(AbortCode::ValueRangeExceeded.into());
        }
    }
    let is_pdo_comm = (0x1400..=0x15FF).contains(&index) || (0x1800..=0x19FF).contains(&index);
    if is_pdo_comm && subindex == 1 && data.len() == 4 {
        let raw = u32::from_le_bytes(data.try_into().unwrap());
        if raw & 0x3FFF_F800 != 0 {
            return Err(AbortCode::ValueRangeExceeded.into());
        }
        let cob = (raw & 0x7FF) as u16;
        if ctx.cob_ids.claims(cob) || (cob != 0 && cob == ctx.sync_cob_id) {
            return Err(AbortCode::ParameterIncompatibility.into());
        }
    }
    if index == 0x1016 && subindex != 0 && data.len() == 4 {
        let raw = u32::from_le_bytes(data.try_into().unwrap());
        if raw >> 24 != 0 {
            return Err(AbortCode::ValueRangeExceeded.into());
        }
        if raw & 0xFFFF != 0 {
            let node = (raw >> 16) & 0xFF;
            if node == 0 || node > 127 {
                return Err(AbortCode::ValueRangeExceeded.into());
            }
            if subindex <= ctx.heartbeat_consumer_count {
                let cob = 0x700 + node as u16;
                if ctx.cob_ids.claims(cob) || cob == ctx.sync_cob_id {
                    return Err(AbortCode::ParameterIncompatibility.into());
                }
            }
            let count = od.sub_count(index).unwrap_or(0);
            let mut buf = [0u8; 4];
            for sub in 1..=count {
                if sub == subindex {
                    continue;
                }
                if od.read(index, sub, &mut buf).is_ok() {
                    let other = u32::from_le_bytes(buf);
                    if other & 0xFFFF != 0 && (other >> 16) & 0xFF == node {
                        return Err(AbortCode::ParameterIncompatibility.into());
                    }
                }
            }
        }
    }
    Ok(())
}

/// Returns true if the index is a PDO communication or mapping parameter (0x1400-0x1BFF).
pub(crate) fn is_pdo_config_index(index: u16) -> bool {
    (0x1400..=0x1BFF).contains(&index)
}

/// Abort for a failed object access, common to both directions.
pub(crate) fn od_error_to_abort(has_index: bool, e: OdError) -> SdoAbort {
    match e {
        OdError::NotFound if has_index => AbortCode::SubindexNotFound.into(),
        OdError::NotFound => AbortCode::ObjectNotFound.into(),
        OdError::ReadOnly => AbortCode::ReadOnlyObject.into(),
        OdError::WriteOnly => AbortCode::WriteOnlyObject.into(),
        OdError::DataTypeMismatch => AbortCode::DataTypeMismatch.into(),
        OdError::ValueTooLong => AbortCode::LengthTooHigh.into(),
        OdError::ValueRange => AbortCode::ValueRangeExceeded.into(),
        OdError::HardwareError => AbortCode::HardwareError.into(),
        OdError::Abort(code) => code,
    }
}

fn od_error_to_abort_od<OD: ObjectDictionary>(od: &OD, index: u16, e: OdError) -> SdoAbort {
    od_error_to_abort(od.lookup(index, 0).is_some(), e)
}

/// Upload: an object larger than the server's transfer buffer cannot be served at all.
pub(crate) fn od_read_abort<OD: ObjectDictionary>(od: &OD, index: u16, e: OdError) -> SdoAbort {
    match e {
        OdError::ValueTooLong => AbortCode::OutOfMemory.into(),
        e => od_error_to_abort_od(od, index, e),
    }
}

/// Download: a length mismatch against a fixed-size object is reported as too high / too low.
pub(crate) fn od_write_abort<OD: ObjectDictionary>(
    od: &OD,
    index: u16,
    subindex: u8,
    data_len: usize,
    e: OdError,
) -> SdoAbort {
    if e == OdError::DataTypeMismatch {
        if let Some(size) = od.lookup(index, subindex).and_then(|m| m.data_type.size()) {
            if data_len > size {
                return AbortCode::LengthTooHigh.into();
            }
            if data_len < size {
                return AbortCode::LengthTooLow.into();
            }
        }
    }
    od_error_to_abort_od(od, index, e)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::datatypes::DataType;
    use crate::od::*;

    /// Simple test OD with a few entries.
    struct TestOd {
        device_type: u32,
        error_register: u8,
        writable_u16: u16,
        long_data: [u8; 20],
        big_data: [u8; 400],
        big_data_len: usize,
    }

    impl TestOd {
        fn new() -> Self {
            Self {
                device_type: 0x0000_0191,
                error_register: 0,
                writable_u16: 0x1234,
                long_data: [0xAA; 20],
                big_data: [0; 400],
                big_data_len: 0,
            }
        }
    }

    static TEST_META: &[OdEntryMeta] = &[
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
            index: 0x1001,
            subindex: 0,
            data_type: DataType::U8,
            access: AccessType::Ro,
            pdo_mappable: false,
            name: "error_register",
            max_size: None,
        },
        OdEntryMeta {
            index: 0x2000,
            subindex: 0,
            data_type: DataType::U16,
            access: AccessType::Rw,
            pdo_mappable: false,
            name: "writable_u16",
            max_size: None,
        },
        OdEntryMeta {
            index: 0x2001,
            subindex: 0,
            data_type: DataType::OctetString,
            access: AccessType::Rw,
            pdo_mappable: false,
            name: "long_data",
            max_size: None,
        },
        OdEntryMeta {
            index: 0x2002,
            subindex: 0,
            data_type: DataType::OctetString,
            access: AccessType::Rw,
            pdo_mappable: false,
            name: "big_data",
            max_size: Some(400),
        },
    ];

    impl ObjectDictionary for TestOd {
        type Comm = crate::comm::FixedCommStorage<0, 0, 0, 0, 0>;
        fn lookup(&self, index: u16, subindex: u8) -> Option<&'static OdEntryMeta> {
            TEST_META
                .iter()
                .find(|e| e.index == index && e.subindex == subindex)
        }

        fn read(&self, index: u16, subindex: u8, buf: &mut [u8]) -> Result<usize, OdError> {
            match (index, subindex) {
                (0x1000, 0) => {
                    buf[..4].copy_from_slice(&self.device_type.to_le_bytes());
                    Ok(4)
                }
                (0x1001, 0) => {
                    buf[0] = self.error_register;
                    Ok(1)
                }
                (0x2000, 0) => {
                    buf[..2].copy_from_slice(&self.writable_u16.to_le_bytes());
                    Ok(2)
                }
                (0x2001, 0) => {
                    buf[..20].copy_from_slice(&self.long_data);
                    Ok(20)
                }
                (0x2002, 0) => {
                    buf[..self.big_data_len].copy_from_slice(&self.big_data[..self.big_data_len]);
                    Ok(self.big_data_len)
                }
                _ => Err(OdError::NotFound),
            }
        }

        fn write(&mut self, index: u16, subindex: u8, data: &[u8]) -> Result<(), OdError> {
            match (index, subindex) {
                (0x1000, 0) | (0x1001, 0) => Err(OdError::ReadOnly),
                (0x2000, 0) => {
                    if data.len() != 2 {
                        return Err(OdError::DataTypeMismatch);
                    }
                    self.writable_u16 = u16::from_le_bytes([data[0], data[1]]);
                    Ok(())
                }
                (0x2001, 0) => {
                    if data.len() > 20 {
                        return Err(OdError::ValueTooLong);
                    }
                    self.long_data[..data.len()].copy_from_slice(data);
                    Ok(())
                }
                (0x2002, 0) => {
                    if data.len() > 400 {
                        return Err(OdError::ValueTooLong);
                    }
                    self.big_data[..data.len()].copy_from_slice(data);
                    self.big_data_len = data.len();
                    Ok(())
                }
                _ => Err(OdError::NotFound),
            }
        }

        fn sub_count(&self, _index: u16) -> Option<u8> {
            Some(0)
        }
    }

    #[test]
    fn expedited_upload() {
        let mut server = SdoServer::new();
        let mut od = TestOd::new();
        let mut resp = [0u8; 8];

        // Initiate upload for 0x1000:0 (device_type, u32)
        let req = [0x40, 0x00, 0x10, 0x00, 0, 0, 0, 0]; // CCS=2
        let mut events: Deque<OdEvent, 16> = Deque::new();
        server
            .process(
                &req,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::Operational,
                0,
            )
            .unwrap();

        // Should be expedited response with 4 bytes
        assert_eq!(
            command_specifier(resp[0]),
            Scs::InitiateUploadResponse as u8
        );
        assert!(resp[0] & 0x02 != 0); // expedited
        assert_eq!(resp[4..8], 0x0000_0191u32.to_le_bytes());
    }

    #[test]
    fn expedited_download() {
        let mut server = SdoServer::new();
        let mut od = TestOd::new();
        let mut resp = [0u8; 8];

        // Write 0xABCD to 0x2000:0
        // CCS=1, n=2 (2 unused bytes), e=1, s=1
        let req = [0x2B, 0x00, 0x20, 0x00, 0xCD, 0xAB, 0x00, 0x00];
        let mut events: Deque<OdEvent, 16> = Deque::new();
        server
            .process(
                &req,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::Operational,
                0,
            )
            .unwrap();

        assert_eq!(
            command_specifier(resp[0]),
            Scs::InitiateDownloadResponse as u8
        );
        assert_eq!(od.writable_u16, 0xABCD);

        // Should have generated an event
        let evt = events.pop_front().unwrap();
        assert_eq!(evt.index, 0x2000);
        assert_eq!(evt.subindex, 0);
        assert_eq!(evt.source, OdEventSource::Sdo);
    }

    #[test]
    fn upload_read_only_write_rejected() {
        let mut server = SdoServer::new();
        let mut od = TestOd::new();
        let mut resp = [0u8; 8];

        // Try to write to 0x1000:0 (read-only)
        let req = [0x23, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00];
        let mut events: Deque<OdEvent, 16> = Deque::new();
        server
            .process(
                &req,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::Operational,
                0,
            )
            .unwrap();

        assert_eq!(command_specifier(resp[0]), Scs::AbortTransfer as u8);
        let code = u32::from_le_bytes([resp[4], resp[5], resp[6], resp[7]]);
        assert_eq!(code, AbortCode::ReadOnlyObject as u32);
    }

    #[test]
    fn object_not_found() {
        let mut server = SdoServer::new();
        let mut od = TestOd::new();
        let mut resp = [0u8; 8];

        let req = [0x40, 0xFF, 0xFF, 0x00, 0, 0, 0, 0];
        let mut events: Deque<OdEvent, 16> = Deque::new();
        server
            .process(
                &req,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::Operational,
                0,
            )
            .unwrap();

        assert_eq!(command_specifier(resp[0]), Scs::AbortTransfer as u8);
        let code = u32::from_le_bytes([resp[4], resp[5], resp[6], resp[7]]);
        assert_eq!(code, AbortCode::ObjectNotFound as u32);
    }

    #[test]
    fn segmented_upload() {
        let mut server = SdoServer::new();
        let mut od = TestOd::new();
        let mut resp = [0u8; 8];

        // Initiate upload for 0x2001:0 (20-byte octet string)
        let req = [0x40, 0x01, 0x20, 0x00, 0, 0, 0, 0];
        let mut events: Deque<OdEvent, 16> = Deque::new();
        server
            .process(
                &req,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::Operational,
                0,
            )
            .unwrap();

        // Should be segmented initiate response
        assert_eq!(
            command_specifier(resp[0]),
            Scs::InitiateUploadResponse as u8
        );
        assert_eq!(resp[0] & 0x02, 0); // not expedited
        let size = u32::from_le_bytes([resp[4], resp[5], resp[6], resp[7]]);
        assert_eq!(size, 20);

        // Read segments
        let mut all_data = [0u8; 20];
        let mut offset = 0;
        let mut toggle = false;

        loop {
            let seg_req = [
                (Ccs::UploadSegment as u8) << 5 | if toggle { 0x10 } else { 0 },
                0,
                0,
                0,
                0,
                0,
                0,
                0,
            ];
            server
                .process(
                    &seg_req,
                    &mut od,
                    &mut resp,
                    &mut events,
                    NmtState::Operational,
                    0,
                )
                .unwrap();

            let scs = command_specifier(resp[0]);
            assert_eq!(scs, Scs::UploadSegmentResponse as u8);

            let n = ((resp[0] >> 1) & 0x07) as usize;
            let last = (resp[0] & 0x01) != 0;
            let seg_len = 7 - n;

            all_data[offset..offset + seg_len].copy_from_slice(&resp[1..1 + seg_len]);
            offset += seg_len;
            toggle = !toggle;

            if last {
                break;
            }
        }

        assert_eq!(offset, 20);
        assert_eq!(all_data, [0xAA; 20]);
    }

    #[test]
    fn pdo_config_write_rejected_in_operational() {
        let mut server = SdoServer::new();
        let mut od = TestOd::new();
        let mut resp = [0u8; 8];

        // Try to write to 0x1800:01 (TPDO comm param) while Operational
        let req = [0x23, 0x00, 0x18, 0x01, 0x81, 0x01, 0x00, 0x00];
        let mut events: Deque<OdEvent, 16> = Deque::new();
        server
            .process(
                &req,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::Operational,
                0,
            )
            .unwrap();

        assert_eq!(command_specifier(resp[0]), Scs::AbortTransfer as u8);
        let code = u32::from_le_bytes([resp[4], resp[5], resp[6], resp[7]]);
        assert_eq!(code, AbortCode::DataTransferDeviceState as u32);
    }

    #[test]
    fn pdo_config_write_allowed_in_preoperational() {
        let mut server = SdoServer::new();
        let mut od = TestOd::new();
        let mut resp = [0u8; 8];

        // Same write to 0x1800:01 but in PreOperational — should not abort
        // (will get ObjectNotFound since TestOd doesn't have 0x1800, but that's OK —
        // the point is it's not rejected by the PDO config guard)
        let req = [0x23, 0x00, 0x18, 0x01, 0x81, 0x01, 0x00, 0x00];
        let mut events: Deque<OdEvent, 16> = Deque::new();
        server
            .process(
                &req,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::PreOperational,
                0,
            )
            .unwrap();

        let code = u32::from_le_bytes([resp[4], resp[5], resp[6], resp[7]]);
        // Should be ObjectNotFound (OD doesn't have 0x1800), NOT DataTransferDeviceState
        assert_eq!(code, AbortCode::ObjectNotFound as u32);
    }

    #[test]
    fn sdo_timeout_aborts_stale_transfer() {
        let mut server = SdoServer::new();
        let mut od = TestOd::new();
        let mut resp = [0u8; 8];

        // Initiate segmented upload for 20-byte entry
        let req = [0x40, 0x01, 0x20, 0x00, 0, 0, 0, 0];
        let mut events: Deque<OdEvent, 16> = Deque::new();
        server
            .process(
                &req,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::Operational,
                1_000_000,
            )
            .unwrap();

        // Transfer is now in progress. Check timeout before 5s — should be None
        assert!(server.check_timeout(3_000_000).is_none());

        // Check timeout after 5s — should abort
        let abort = server.check_timeout(7_000_000).unwrap();
        assert_eq!(command_specifier(abort[0]), Scs::AbortTransfer as u8);
        let code = u32::from_le_bytes([abort[4], abort[5], abort[6], abort[7]]);
        assert_eq!(code, AbortCode::SdoProtocolTimeout as u32);

        // Transfer should be cleared
        assert!(server.check_timeout(10_000_000).is_none());
    }

    #[test]
    fn block_upload_retransmits_after_partial_ack() {
        let mut server = SdoServer::new();
        let mut od = TestOd::new();
        for (i, byte) in od.long_data.iter_mut().enumerate() {
            *byte = i as u8;
        }
        let mut resp = [0u8; 8];
        let mut events: Deque<OdEvent, 16> = Deque::new();

        // Initiate a CRC-capable block upload with three segments per block.
        let init = [0xA4, 0x01, 0x20, 0x00, 3, 0, 0, 0];
        server
            .process(
                &init,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::Operational,
                0,
            )
            .unwrap();
        assert_eq!(resp[0], 0xC6);

        let start = [0xA3, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            server.process(
                &start,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::Operational,
                1,
            ),
            Err(())
        );

        let first = server.poll_block_upload(2).unwrap();
        let second = server.poll_block_upload(3).unwrap();
        let third = server.poll_block_upload(4).unwrap();
        assert_eq!(first[0], 1);
        assert_eq!(second[0], 2);
        assert_eq!(third[0], 0x83, "final segment in the first attempt");

        // Only segment 1 arrived. The next sub-block must restart at byte 7,
        // not skip ahead to the end of the object.
        let partial_ack = [0xA2, 1, 2, 0, 0, 0, 0, 0];
        assert_eq!(
            server.process(
                &partial_ack,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::Operational,
                5,
            ),
            Err(())
        );
        let retry_first = server.poll_block_upload(6).unwrap();
        let retry_second = server.poll_block_upload(7).unwrap();
        assert_eq!(retry_first[0], 1);
        assert_eq!(&retry_first[1..8], &od.long_data[7..14]);
        assert_eq!(retry_second[0], 0x82);
        assert_eq!(&retry_second[1..7], &od.long_data[14..20]);

        let final_ack = [0xA2, 2, 0, 0, 0, 0, 0, 0];
        server
            .process(
                &final_ack,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::Operational,
                8,
            )
            .unwrap();
        assert_eq!(resp[0], 0xC5, "end response with one unused byte");
        assert_eq!(
            u16::from_le_bytes([resp[1], resp[2]]),
            crc16_ccitt_update(0, &od.long_data)
        );
    }

    #[test]
    fn empty_block_upload_retransmits_until_acknowledged_and_reports_no_data() {
        let mut server = SdoServer::new();
        let mut od = TestOd::new();
        let mut response = [0; 8];
        let mut events: Deque<OdEvent, 1> = Deque::new();
        let mut request = |server: &mut SdoServer, bytes, now| {
            let result = server.process(
                &bytes, &mut od, &mut response, &mut events, NmtState::Operational, now,
            );
            result.map(|()| response)
        };

        let init = request(&mut server, [0xA4, 2, 0x20, 0, 1, 0, 0, 0], 0).unwrap();
        assert_eq!(&init[4..], &[0; 4]);
        assert_eq!(request(&mut server, [0xA3, 0, 0, 0, 0, 0, 0, 0], 1), Err(()));
        assert_eq!(server.poll_block_upload(2).unwrap(), [0x81, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(request(&mut server, [0xA2, 0, 1, 0, 0, 0, 0, 0], 3), Err(()));
        assert_eq!(server.poll_block_upload(4).unwrap(), [0x81, 0, 0, 0, 0, 0, 0, 0]);
        let end = request(&mut server, [0xA2, 1, 1, 0, 0, 0, 0, 0], 5).unwrap();
        assert_eq!(end, [0xDD, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn block_upload_rejects_invalid_block_sizes() {
        let mut server = SdoServer::new();
        let mut od = TestOd::new();
        let mut resp = [0u8; 8];
        let mut events: Deque<OdEvent, 16> = Deque::new();

        let invalid_init = [0xA4, 0x01, 0x20, 0x00, 0, 0, 0, 0];
        server
            .process(
                &invalid_init,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::Operational,
                0,
            )
            .unwrap();
        assert_eq!(command_specifier(resp[0]), Scs::AbortTransfer as u8);
        assert_eq!(
            u32::from_le_bytes(resp[4..8].try_into().unwrap()),
            AbortCode::InvalidBlockSize as u32
        );

        let init = [0xA4, 0x01, 0x20, 0x00, 1, 0, 0, 0];
        server
            .process(
                &init,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::Operational,
                1,
            )
            .unwrap();
        let start = [0xA3, 0, 0, 0, 0, 0, 0, 0];
        assert!(server
            .process(
                &start,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::Operational,
                2,
            )
            .is_err());
        let _ = server.poll_block_upload(3).unwrap();

        let invalid_ack = [0xA2, 1, 0, 0, 0, 0, 0, 0];
        server
            .process(
                &invalid_ack,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::Operational,
                4,
            )
            .unwrap();
        assert_eq!(command_specifier(resp[0]), Scs::AbortTransfer as u8);
        assert_eq!(
            u32::from_le_bytes(resp[4..8].try_into().unwrap()),
            AbortCode::InvalidBlockSize as u32
        );
    }

    #[test]
    fn block_download_rejects_out_of_sequence_segment() {
        let mut server = SdoServer::new();
        let mut od = TestOd::new();
        let mut resp = [0u8; 8];
        let mut events: Deque<OdEvent, 16> = Deque::new();

        // Initiate block download to 0x2001:0 with a 7-byte size.
        let init_req = [0xC2, 0x01, 0x20, 0x00, 7, 0, 0, 0];
        server
            .process(
                &init_req,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::PreOperational,
                0,
            )
            .unwrap();
        assert_eq!(resp[0], 0xA4);

        // First block segment must have seqno 1. Starting at 2 should abort.
        let bad_segment = [0x82, 1, 2, 3, 4, 5, 6, 7];
        server
            .process(
                &bad_segment,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::PreOperational,
                1,
            )
            .unwrap();

        assert_eq!(command_specifier(resp[0]), Scs::AbortTransfer as u8);
        let code = u32::from_le_bytes([resp[4], resp[5], resp[6], resp[7]]);
        assert_eq!(code, AbortCode::InvalidSequenceNumber as u32);
        // Abort must be addressed to the active transfer, not 0x0000:00.
        assert_eq!(u16::from_le_bytes([resp[1], resp[2]]), 0x2001);
        assert_eq!(resp[3], 0);
    }

    #[test]
    fn block_download_rejects_declared_size_mismatch() {
        let mut server = SdoServer::new();
        let mut od = TestOd::new();
        let mut resp = [0u8; 8];
        let mut events: Deque<OdEvent, 16> = Deque::new();

        // Declare an 8-byte block download to 0x2001:0.
        let init_req = [0xC2, 0x01, 0x20, 0x00, 8, 0, 0, 0];
        server
            .process(
                &init_req,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::PreOperational,
                0,
            )
            .unwrap();
        assert_eq!(resp[0], 0xA4);

        // Send only 7 bytes and mark this as the final segment.
        let last_segment = [0x81, 1, 2, 3, 4, 5, 6, 7];
        server
            .process(
                &last_segment,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::PreOperational,
                1,
            )
            .unwrap();
        assert_eq!(resp[0], (5 << 5) | 0x02, "sub-block ACK");

        // End block download should abort because actual length != declared length.
        let end_req = [0xC1, 0, 0, 0, 0, 0, 0, 0];
        server
            .process(
                &end_req,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::PreOperational,
                2,
            )
            .unwrap();

        assert_eq!(command_specifier(resp[0]), Scs::AbortTransfer as u8);
        let code = u32::from_le_bytes([resp[4], resp[5], resp[6], resp[7]]);
        assert_eq!(code, AbortCode::LengthTooLow as u32);
    }

    #[test]
    fn block_download_rejects_invalid_unused_byte_count() {
        let mut server = SdoServer::new();
        let mut od = TestOd::new();
        let mut resp = [0u8; 8];
        let mut events: Deque<OdEvent, 16> = Deque::new();

        // Initiate block download without size indication and without CRC,
        // so neither existing check can catch the truncation.
        let init_req = [0xC0, 0x01, 0x20, 0x00, 0, 0, 0, 0];
        server
            .process(
                &init_req,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::PreOperational,
                0,
            )
            .unwrap();
        assert_eq!(resp[0], 0xA4);

        // Two segments with an invalid padding-only tail.
        let first = [1, 1, 2, 3, 4, 5, 6, 7];
        assert!(
            server
                .process(
                    &first,
                    &mut od,
                    &mut resp,
                    &mut events,
                    NmtState::PreOperational,
                    1
                )
                .is_err()
        );
        let segment = [0x82, 0, 0, 0, 0, 0, 0, 0];
        server
            .process(
                &segment,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::PreOperational,
                1,
            )
            .unwrap();
        assert_eq!(resp[0], (5 << 5) | 0x02);

        // n_unused=7 is only valid for an empty block download.
        let end_req = [0xC1 | (7 << 2), 0, 0, 0, 0, 0, 0, 0];
        server
            .process(
                &end_req,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::PreOperational,
                2,
            )
            .unwrap();

        assert_eq!(command_specifier(resp[0]), Scs::AbortTransfer as u8);
        let code = u32::from_le_bytes([resp[4], resp[5], resp[6], resp[7]]);
        // CiA 301 prescribes no abort code for an invalid n; this is our
        // implementation's choice, asserted to pin it down.
        assert_eq!(code, AbortCode::DataTransferError as u32);

        // The malformed end frame must not silently truncate and write data.
        assert_eq!(od.long_data, [0xAA; 20]);
    }

    #[test]
    fn block_download_can_clear_a_variable_length_object() {
        let mut server = SdoServer::new();
        let mut od = TestOd::new();
        let mut response = [0; 8];
        let mut events: Deque<OdEvent, 1> = Deque::new();
        od.big_data_len = 2;

        for (now, (bytes, expected)) in [
            ([0xC6, 2, 0x20, 0, 0, 0, 0, 0], 0xA4),
            ([0x81, 0, 0, 0, 0, 0, 0, 0], 0xA2),
            ([0xDD, 0, 0, 0, 0, 0, 0, 0], 0xA1),
        ]
        .into_iter()
        .enumerate()
        {
            server
                .process(
                    &bytes,
                    &mut od,
                    &mut response,
                    &mut events,
                    NmtState::Operational,
                    now as u64,
                )
                .unwrap();
            assert_eq!(response[0], expected);
        }
        assert_eq!(od.big_data_len, 0);
    }

    #[test]
    fn block_download_roundtrip_completes() {
        let mut server = SdoServer::new();
        let mut od = TestOd::new();
        let mut resp = [0u8; 8];
        let mut events: Deque<OdEvent, 16> = Deque::new();

        // Initiate block download to 0x2001:0, 7 bytes, size indicated.
        let init_req = [0xC2, 0x01, 0x20, 0x00, 7, 0, 0, 0];
        server
            .process(
                &init_req,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::PreOperational,
                0,
            )
            .unwrap();
        assert_eq!(resp[0], 0xA4);

        // Single final segment, seqno 1, 7 data bytes.
        let segment = [0x81, 1, 2, 3, 4, 5, 6, 7];
        server
            .process(
                &segment,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::PreOperational,
                1,
            )
            .unwrap();
        assert_eq!(resp[0], (5 << 5) | 0x02, "sub-block ACK expected");
        assert_eq!(resp[1], 1, "ackseq");

        // End block download (0xC1, n=0) must be routed to the end handler,
        // not misread as a data segment.
        let end_req = [0xC1, 0, 0, 0, 0, 0, 0, 0];
        server
            .process(
                &end_req,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::PreOperational,
                2,
            )
            .unwrap();
        assert_eq!(
            resp[0],
            (5 << 5) | 0x01,
            "end block ACK expected, got {:#04x} (abort code {:#010x})",
            resp[0],
            u32::from_le_bytes([resp[4], resp[5], resp[6], resp[7]])
        );
        assert_eq!(&od.long_data[..7], &[1, 2, 3, 4, 5, 6, 7]);
        // Transfer is finished.
        assert!(server.check_timeout(10_000_000).is_none());
    }

    #[test]
    fn block_download_with_more_than_31_segments_completes() {
        let mut server = SdoServer::new();
        let mut od = TestOd::new();
        let mut resp = [0u8; 8];
        let mut events: Deque<OdEvent, 16> = Deque::new();

        // 40 segments * 7 bytes = 280 bytes; seqno crosses 31 (where byte 0
        // no longer has command specifier 0) and 64/96 (aliasing other CCS
        // values), which previously misdispatched mid-block segments.
        let total: usize = 280;
        let mut payload = [0u8; 280];
        for (i, b) in payload.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }

        let init_req = [0xC2, 0x02, 0x20, 0x00, 24, 1, 0, 0]; // 280 LE
        server
            .process(
                &init_req,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::PreOperational,
                0,
            )
            .unwrap();
        assert_eq!(resp[0], 0xA4);

        for seg in 0..40u8 {
            let seqno = seg + 1;
            let is_last = seqno == 40;
            let mut frame = [0u8; 8];
            frame[0] = seqno | if is_last { 0x80 } else { 0 };
            frame[1..8].copy_from_slice(&payload[seg as usize * 7..seg as usize * 7 + 7]);
            let result = server.process(
                &frame,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::PreOperational,
                seqno as u64,
            );
            if is_last {
                assert_eq!(result, Ok(()), "final segment must be ACKed");
                assert_eq!(
                    resp[0],
                    (5 << 5) | 0x02,
                    "sub-block ACK, got {:#04x}",
                    resp[0]
                );
                assert_eq!(resp[1], 40, "ackseq");
            } else {
                assert_eq!(
                    result,
                    Err(()),
                    "segment {seqno} must be consumed silently, got response {:#04x}",
                    resp[0]
                );
            }
        }

        let end_req = [0xC1, 0, 0, 0, 0, 0, 0, 0];
        server
            .process(
                &end_req,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::PreOperational,
                100,
            )
            .unwrap();
        assert_eq!(resp[0], (5 << 5) | 0x01, "end block ACK");
        assert_eq!(od.big_data_len, total);
        assert_eq!(&od.big_data[..total], &payload[..]);
    }

    #[test]
    fn block_download_abort_frame_cancels_transfer() {
        let mut server = SdoServer::new();
        let mut od = TestOd::new();
        let mut resp = [0u8; 8];
        let mut events: Deque<OdEvent, 16> = Deque::new();

        let init_req = [0xC2, 0x01, 0x20, 0x00, 14, 0, 0, 0];
        server
            .process(
                &init_req,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::PreOperational,
                0,
            )
            .unwrap();

        // Client abort (byte 0 == 0x80) mid-transfer: no response, state cleared.
        let abort = [0x80, 0x01, 0x20, 0x00, 0, 0, 4, 5];
        let result = server.process(
            &abort,
            &mut od,
            &mut resp,
            &mut events,
            NmtState::PreOperational,
            1,
        );
        assert_eq!(result, Err(()));
        assert!(
            server.check_timeout(10_000_000).is_none(),
            "transfer cleared"
        );
    }

    #[test]
    fn expedited_download_without_size_indication_uses_object_size() {
        let mut server = SdoServer::new();
        let mut od = TestOd::new();
        let mut resp = [0u8; 8];
        let mut events: Deque<OdEvent, 16> = Deque::new();

        // CCS=1, e=1, s=0 (0x22): expedited download, size not indicated.
        // All 4 data bytes are present, but 0x2000:0 is a u16 — the server
        // must clamp to the object size instead of failing the write.
        let req = [0x22, 0x00, 0x20, 0x00, 0xEF, 0xBE, 0xAD, 0xDE];
        server
            .process(
                &req,
                &mut od,
                &mut resp,
                &mut events,
                NmtState::PreOperational,
                0,
            )
            .unwrap();
        assert_eq!(resp[0], 0x60, "download response, got {:#04x}", resp[0]);
        assert_eq!(od.writable_u16, 0xBEEF);
    }

    #[test]
    fn pdo_cob_id_cannot_be_moved_onto_sync() {
        let raw = 0x123u32.to_le_bytes();
        assert_eq!(
            validate_pdo_cob_id_write(SdoCobIds::default(), 0x123, 0x1400, 1, &raw),
            Err(AbortCode::ParameterIncompatibility)
        );
        assert_eq!(
            validate_pdo_cob_id_write(SdoCobIds::default(), 0x080, 0x1400, 1, &raw),
            Ok(())
        );
        for index in [0x1400, 0x1800] {
            for flags in [0, 0x4000_0000, 0x8000_0000, 0xC000_0000] {
                assert_eq!(
                    validate_pdo_cob_id_write(
                        SdoCobIds::default(),
                        0x080,
                        index,
                        1,
                        &(flags | 0x321u32).to_le_bytes(),
                    ),
                    Ok(())
                );
            }
        }
    }

    #[test]
    fn monitored_heartbeat_cannot_be_moved_onto_sync() {
        let od = TestOd::new();
        let entry = ((5u32 << 16) | 100).to_le_bytes();
        assert_eq!(
            validate_heartbeat_consumer_write(
                &od,
                SdoCobIds::default(),
                0x705,
                1,
                0x1016,
                1,
                &entry,
            ),
            Err(AbortCode::ParameterIncompatibility)
        );
        assert_eq!(
            validate_heartbeat_consumer_write(
                &od,
                SdoCobIds::default(),
                0x706,
                1,
                0x1016,
                1,
                &entry,
            ),
            Ok(())
        );
    }
}
