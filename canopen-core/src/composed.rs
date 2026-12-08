//! Composed OD view over application `OD` + stack-owned communication storage (RFC §6.1, §6.2, §6.5, §7.2).

use crate::cobid::{CobId, NodeId};
use crate::comm::{CobIdSource, CommDefaults, CommStorage, PdoDir};
use crate::datatypes::DataType;
use crate::emcy::EmcyProducer;
use crate::heartbeat::HeartbeatProducer;
use crate::hooks::LocalWriteError;
use crate::lss::{LssIdentity, LSS_REQUEST_COB, LSS_RESPONSE_COB};
use crate::nmt::NmtState;
use crate::od::{
    AccessType, Chunk, ObjectDictionary, OdEntryMeta, OdError, UploadPolicy, STORE_FORMAT_DEFLATE,
};
use crate::pdo::{
    is_stack_index, PdoMapping, PdoNumber, PdoReadView, RpdoEngine, TpdoEngine, TransmissionType,
    PDO_MAX_PAYLOAD_BITS,
};
use crate::sdo::AbortCode;
use crate::sync::{is_supported_sync_cob_id, is_valid_sync_counter_overflow, SyncCobId};

/// Scalar SYNC communication parameters owned by `Node`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ScalarSyncConfig {
    pub cob_raw: u32,
    pub period_us: u32,
    pub window_us: u32,
    pub counter_overflow: u8,
}

impl ScalarSyncConfig {
    pub const fn from_defaults(d: &CommDefaults) -> Self {
        Self {
            cob_raw: match d.sync_cob_id {
                Some((v, _)) => v,
                None => SyncCobId::DEFAULT.cob_id as u32,
            },
            period_us: match d.sync_period_us {
                Some((v, _)) => v,
                None => 0,
            },
            window_us: match d.sync_window_us {
                Some((v, _)) => v,
                None => 0,
            },
            counter_overflow: match d.sync_counter_overflow {
                Some((v, _)) => v,
                None => 0,
            },
        }
    }

    #[inline]
    pub const fn cob_id(&self) -> Option<u16> {
        match SyncCobId::from_raw(self.cob_raw) {
            Some(s) => Some(s.cob_id),
            None => None,
        }
    }

    #[inline]
    pub const fn produces(&self) -> bool {
        match SyncCobId::from_raw(self.cob_raw) {
            Some(s) => s.produce,
            None => false,
        }
    }
}

// ---- Static OdEntryMeta descriptors for stack objects ----

const fn meta(
    index: u16,
    subindex: u8,
    data_type: DataType,
    access: AccessType,
    pdo_mappable: bool,
    name: &'static str,
) -> OdEntryMeta {
    OdEntryMeta {
        index,
        subindex,
        data_type,
        access,
        pdo_mappable,
        name,
        max_size: None,
    }
}

static META_1001_PDO: OdEntryMeta = meta(0x1001, 0, DataType::U8, AccessType::Ro, true, "error_register");
static META_1001_NOPDO: OdEntryMeta = meta(0x1001, 0, DataType::U8, AccessType::Ro, false, "error_register");

static META_U8_RO: OdEntryMeta = meta(0, 0, DataType::U8, AccessType::Ro, false, "stack_u8");
static META_U8_RW: OdEntryMeta = meta(0, 0, DataType::U8, AccessType::Rw, false, "stack_u8");
static META_U8_CONST: OdEntryMeta = meta(0, 0, DataType::U8, AccessType::Const, false, "stack_u8");
static META_U8_WO: OdEntryMeta = meta(0, 0, DataType::U8, AccessType::Wo, false, "stack_u8");

static META_U16_RO: OdEntryMeta = meta(0, 0, DataType::U16, AccessType::Ro, false, "stack_u16");
static META_U16_RW: OdEntryMeta = meta(0, 0, DataType::U16, AccessType::Rw, false, "stack_u16");
static META_U16_CONST: OdEntryMeta = meta(0, 0, DataType::U16, AccessType::Const, false, "stack_u16");
static META_U16_WO: OdEntryMeta = meta(0, 0, DataType::U16, AccessType::Wo, false, "stack_u16");

static META_U32_RO: OdEntryMeta = meta(0, 0, DataType::U32, AccessType::Ro, false, "stack_u32");
static META_U32_RW: OdEntryMeta = meta(0, 0, DataType::U32, AccessType::Rw, false, "stack_u32");
static META_U32_CONST: OdEntryMeta = meta(0, 0, DataType::U32, AccessType::Const, false, "stack_u32");
static META_U32_WO: OdEntryMeta = meta(0, 0, DataType::U32, AccessType::Wo, false, "stack_u32");

static META_1021: OdEntryMeta = OdEntryMeta {
    index: 0x1021,
    subindex: 0,
    data_type: DataType::Domain,
    access: AccessType::Const,
    pdo_mappable: false,
    name: "store_eds",
    max_size: None,
};
static META_1022: OdEntryMeta = meta(0x1022, 0, DataType::U8, AccessType::Const, false, "store_format");

fn meta_u8(access: AccessType) -> &'static OdEntryMeta {
    match access {
        AccessType::Ro => &META_U8_RO,
        AccessType::Rw => &META_U8_RW,
        AccessType::Const => &META_U8_CONST,
        AccessType::Wo => &META_U8_WO,
    }
}

fn meta_u16(access: AccessType) -> &'static OdEntryMeta {
    match access {
        AccessType::Ro => &META_U16_RO,
        AccessType::Rw => &META_U16_RW,
        AccessType::Const => &META_U16_CONST,
        AccessType::Wo => &META_U16_WO,
    }
}

fn meta_u32(access: AccessType) -> &'static OdEntryMeta {
    match access {
        AccessType::Ro => &META_U32_RO,
        AccessType::Rw => &META_U32_RW,
        AccessType::Const => &META_U32_CONST,
        AccessType::Wo => &META_U32_WO,
    }
}

/// Lookup metadata for a stack-owned index. Returns `None` if not present.
fn hb_consumer_slot_access(d: &CommDefaults, count: usize, sub: u8) -> Option<AccessType> {
    if sub == 0 || (sub as usize) > count {
        return None;
    }
    if let Some(slots) = d.hb_consumer_slot_access {
        slots.get((sub - 1) as usize).copied().flatten()
    } else {
        d.hb_consumer_access
    }
}

pub(crate) fn lookup_stack<OD: ObjectDictionary>(
    comm: &OD::Comm,
    index: u16,
    sub: u8,
) -> Option<&'static OdEntryMeta> {
    let d = &OD::COMM_DEFAULTS;
    match index {
        0x1001 if sub == 0 => d.error_register.map(|er| {
            if er.pdo_mappable {
                &META_1001_PDO
            } else {
                &META_1001_NOPDO
            }
        }),
        0x1005 if sub == 0 => d.sync_cob_id.map(|(_, acc)| meta_u32(acc)),
        0x1006 if sub == 0 => d.sync_period_us.map(|(_, acc)| meta_u32(acc)),
        0x1007 if sub == 0 => d.sync_window_us.map(|(_, acc)| meta_u32(acc)),
        0x1019 if sub == 0 => d.sync_counter_overflow.map(|(_, acc)| meta_u8(acc)),
        0x1014 if sub == 0 => d.emcy_cob_id.map(|(_, acc)| meta_u32(acc)),
        0x1015 if sub == 0 => d.emcy_inhibit_100us.map(|(_, acc)| meta_u16(acc)),
        0x1017 if sub == 0 => d.hb_producer.map(|(_, acc)| meta_u16(acc)),
        0x1016 => {
            if d.hb_consumer_access.is_none() && d.hb_consumer_slot_access.is_none() {
                return None;
            }
            let count = comm.hb_consumers().len();
            if sub == 0 {
                Some(&META_U8_RO)
            } else {
                hb_consumer_slot_access(d, count, sub).map(meta_u32)
            }
        }
        0x1018 => {
            let id = d.identity?;
            if sub == 0 {
                Some(&META_U8_RO)
            } else if id.has_sub(sub) {
                Some(&META_U32_RO)
            } else {
                None
            }
        }
        0x1021 if sub == 0 && d.has_store_eds && OD::EDS_COMPRESSED.is_some() => Some(&META_1021),
        0x1022 if sub == 0 && d.has_store_eds => Some(&META_1022),
        0x1200 if d.has_default_sdo => match sub {
            0 => Some(&META_U8_RO),
            1 | 2 => Some(&META_U32_CONST),
            _ => None,
        },
        0x1201..=0x127F => {
            let number = index - 0x1200 + 1;
            comm.sdo_servers().iter().find(|s| s.number == number)?;
            match sub {
                0 => Some(&META_U8_RO),
                1 | 2 => Some(&META_U32_CONST),
                _ => None,
            }
        }
        0x1400..=0x15FF => {
            let number = PdoNumber::new(index - 0x1400 + 1)?;
            comm.find_pdo_slot(PdoDir::Rx, number)?;
            match sub {
                0 => Some(&META_U8_RO),
                1 => Some(&META_U32_RW),
                2 => Some(&META_U8_RW),
                5 => Some(&META_U16_RW),
                _ => None,
            }
        }
        0x1800..=0x19FF => {
            let number = PdoNumber::new(index - 0x1800 + 1)?;
            comm.find_pdo_slot(PdoDir::Tx, number)?;
            match sub {
                0 => Some(&META_U8_RO),
                1 => Some(&META_U32_RW),
                2 => Some(&META_U8_RW),
                3 | 5 => Some(&META_U16_RW),
                _ => None,
            }
        }
        0x1600..=0x17FF => {
            let number = PdoNumber::new(index - 0x1600 + 1)?;
            let slot = comm.find_pdo_slot(PdoDir::Rx, number)?;
            let view = comm.mapping(PdoDir::Rx, slot);
            let acc = if view.mutable { AccessType::Rw } else { AccessType::Const };
            if sub == 0 {
                Some(meta_u8(acc))
            } else if (sub as usize) <= view.entries.len() {
                Some(meta_u32(acc))
            } else {
                None
            }
        }
        0x1A00..=0x1BFF => {
            let number = PdoNumber::new(index - 0x1A00 + 1)?;
            let slot = comm.find_pdo_slot(PdoDir::Tx, number)?;
            let view = comm.mapping(PdoDir::Tx, slot);
            let acc = if view.mutable { AccessType::Rw } else { AccessType::Const };
            if sub == 0 {
                Some(meta_u8(acc))
            } else if (sub as usize) <= view.entries.len() {
                Some(meta_u32(acc))
            } else {
                None
            }
        }
        _ => None,
    }
}

pub(crate) fn sub_count_stack<OD: ObjectDictionary>(comm: &OD::Comm, index: u16) -> Option<u8> {
    let d = &OD::COMM_DEFAULTS;
    match index {
        0x1001 => d.error_register.map(|_| 0),
        0x1005 => d.sync_cob_id.map(|_| 0),
        0x1006 => d.sync_period_us.map(|_| 0),
        0x1007 => d.sync_window_us.map(|_| 0),
        0x1019 => d.sync_counter_overflow.map(|_| 0),
        0x1014 => d.emcy_cob_id.map(|_| 0),
        0x1015 => d.emcy_inhibit_100us.map(|_| 0),
        0x1017 => d.hb_producer.map(|_| 0),
        0x1016 => {
            if d.hb_consumer_access.is_some() || d.hb_consumer_slot_access.is_some() {
                Some(comm.hb_consumers().len() as u8)
            } else {
                None
            }
        }
        0x1018 => d.identity.map(|id| id.max_sub),
        0x1021 if d.has_store_eds && OD::EDS_COMPRESSED.is_some() => Some(0),
        0x1022 if d.has_store_eds => Some(0),
        0x1200 if d.has_default_sdo => Some(2),
        0x1201..=0x127F => {
            let number = index - 0x1200 + 1;
            comm.sdo_servers()
                .iter()
                .find(|s| s.number == number)
                .map(|_| 2)
        }
        0x1400..=0x15FF => {
            let number = PdoNumber::new(index - 0x1400 + 1)?;
            comm.find_pdo_slot(PdoDir::Rx, number).map(|_| 5)
        }
        0x1800..=0x19FF => {
            let number = PdoNumber::new(index - 0x1800 + 1)?;
            comm.find_pdo_slot(PdoDir::Tx, number).map(|_| 5)
        }
        0x1600..=0x17FF => {
            let number = PdoNumber::new(index - 0x1600 + 1)?;
            let slot = comm.find_pdo_slot(PdoDir::Rx, number)?;
            Some(comm.mapping(PdoDir::Rx, slot).entries.len() as u8)
        }
        0x1A00..=0x1BFF => {
            let number = PdoNumber::new(index - 0x1A00 + 1)?;
            let slot = comm.find_pdo_slot(PdoDir::Tx, number)?;
            Some(comm.mapping(PdoDir::Tx, slot).entries.len() as u8)
        }
        _ => None,
    }
}

/// Read-only composed OD view (application OD + stack objects).
pub(crate) struct ComposedOdRef<'a, OD: ObjectDictionary> {
    pub od: &'a OD,
    pub comm: &'a OD::Comm,
    pub emcy: &'a EmcyProducer,
    pub sync: &'a ScalarSyncConfig,
    pub hb: &'a HeartbeatProducer,
    pub identity: LssIdentity,
    pub node_id: NodeId,
}

#[allow(dead_code)]
impl<OD: ObjectDictionary> ComposedOdRef<'_, OD> {
    pub fn lookup(&self, index: u16, subindex: u8) -> Option<&'static OdEntryMeta> {
        if is_stack_index(index) {
            lookup_stack::<OD>(self.comm, index, subindex)
        } else {
            self.od.lookup(index, subindex)
        }
    }

    pub fn sub_count(&self, index: u16) -> Option<u8> {
        if is_stack_index(index) {
            sub_count_stack::<OD>(self.comm, index)
        } else {
            self.od.sub_count(index)
        }
    }

    pub fn read(&self, index: u16, subindex: u8, buf: &mut [u8]) -> Result<usize, OdError> {
        if !is_stack_index(index) {
            return self.od.read(index, subindex, buf);
        }
        let d = &OD::COMM_DEFAULTS;
        let write_u8 = |v: u8, buf: &mut [u8]| -> Result<usize, OdError> {
            if buf.is_empty() {
                return Err(OdError::ValueTooLong);
            }
            buf[0] = v;
            Ok(1)
        };
        let write_u16 = |v: u16, buf: &mut [u8]| -> Result<usize, OdError> {
            if buf.len() < 2 {
                return Err(OdError::ValueTooLong);
            }
            buf[..2].copy_from_slice(&v.to_le_bytes());
            Ok(2)
        };
        let write_u32 = |v: u32, buf: &mut [u8]| -> Result<usize, OdError> {
            if buf.len() < 4 {
                return Err(OdError::ValueTooLong);
            }
            buf[..4].copy_from_slice(&v.to_le_bytes());
            Ok(4)
        };

        match index {
            0x1001 if subindex == 0 => {
                if d.error_register.is_none() {
                    return Err(OdError::NotFound);
                }
                write_u8(self.emcy.error_register(), buf)
            }
            0x1005 if subindex == 0 => {
                if d.sync_cob_id.is_none() {
                    return Err(OdError::NotFound);
                }
                write_u32(self.sync.cob_raw, buf)
            }
            0x1006 if subindex == 0 => {
                if d.sync_period_us.is_none() {
                    return Err(OdError::NotFound);
                }
                write_u32(self.sync.period_us, buf)
            }
            0x1007 if subindex == 0 => {
                if d.sync_window_us.is_none() {
                    return Err(OdError::NotFound);
                }
                write_u32(self.sync.window_us, buf)
            }
            0x1019 if subindex == 0 => {
                if d.sync_counter_overflow.is_none() {
                    return Err(OdError::NotFound);
                }
                write_u8(self.sync.counter_overflow, buf)
            }
            0x1014 if subindex == 0 => {
                if d.emcy_cob_id.is_none() {
                    return Err(OdError::NotFound);
                }
                write_u32(self.emcy.resolved_cob_id_raw(), buf)
            }
            0x1015 if subindex == 0 => {
                if d.emcy_inhibit_100us.is_none() {
                    return Err(OdError::NotFound);
                }
                write_u16(self.emcy.inhibit_100us(), buf)
            }
            0x1017 if subindex == 0 => {
                if d.hb_producer.is_none() {
                    return Err(OdError::NotFound);
                }
                write_u16(self.hb.interval_ms(), buf)
            }
            0x1016 => {
                if d.hb_consumer_access.is_none() && d.hb_consumer_slot_access.is_none() {
                    return Err(OdError::NotFound);
                }
                let consumers = self.comm.hb_consumers();
                if subindex == 0 {
                    write_u8(consumers.len() as u8, buf)
                } else if hb_consumer_slot_access(d, consumers.len(), subindex).is_some() {
                    write_u32(consumers[(subindex - 1) as usize], buf)
                } else {
                    Err(OdError::NotFound)
                }
            }
            0x1018 => {
                let id_def = d.identity.ok_or(OdError::NotFound)?;
                if subindex == 0 {
                    write_u8(id_def.max_sub, buf)
                } else if id_def.has_sub(subindex) {
                    let v = match subindex {
                        1 => self.identity.vendor_id,
                        2 => self.identity.product_code,
                        3 => self.identity.revision,
                        4 => self.identity.serial,
                        _ => return Err(OdError::NotFound),
                    };
                    write_u32(v, buf)
                } else {
                    Err(OdError::NotFound)
                }
            }
            0x1021 if subindex == 0 => {
                if !d.has_store_eds {
                    return Err(OdError::NotFound);
                }
                let data = OD::EDS_COMPRESSED.ok_or(OdError::NotFound)?;
                if buf.len() < data.len() {
                    return Err(OdError::ValueTooLong);
                }
                buf[..data.len()].copy_from_slice(data);
                Ok(data.len())
            }
            0x1022 if subindex == 0 => {
                if !d.has_store_eds {
                    return Err(OdError::NotFound);
                }
                write_u8(STORE_FORMAT_DEFLATE, buf)
            }
            0x1200 if d.has_default_sdo => match subindex {
                0 => write_u8(2, buf),
                1 => write_u32(CobId::sdo_rx(self.node_id).raw() as u32, buf),
                2 => write_u32(CobId::sdo_tx(self.node_id).raw() as u32, buf),
                _ => Err(OdError::NotFound),
            },
            0x1201..=0x127F => {
                let number = index - 0x1200 + 1;
                let srv = self
                    .comm
                    .sdo_servers()
                    .iter()
                    .find(|s| s.number == number)
                    .ok_or(OdError::NotFound)?;
                match subindex {
                    0 => write_u8(2, buf),
                    1 => write_u32(srv.cob_rx.resolve(self.node_id), buf),
                    2 => write_u32(srv.cob_tx.resolve(self.node_id), buf),
                    _ => Err(OdError::NotFound),
                }
            }
            0x1400..=0x15FF => {
                let number = PdoNumber::new(index - 0x1400 + 1).ok_or(OdError::NotFound)?;
                let slot = self
                    .comm
                    .find_pdo_slot(PdoDir::Rx, number)
                    .ok_or(OdError::NotFound)?;
                let pdo = self.comm.pdo(PdoDir::Rx, slot);
                match subindex {
                    0 => write_u8(5, buf),
                    1 => write_u32(pdo.cob.resolve(self.node_id), buf),
                    2 => write_u8(pdo.transmission_type.raw(), buf),
                    5 => write_u16(pdo.timer_ms, buf),
                    _ => Err(OdError::NotFound),
                }
            }
            0x1800..=0x19FF => {
                let number = PdoNumber::new(index - 0x1800 + 1).ok_or(OdError::NotFound)?;
                let slot = self
                    .comm
                    .find_pdo_slot(PdoDir::Tx, number)
                    .ok_or(OdError::NotFound)?;
                let pdo = self.comm.pdo(PdoDir::Tx, slot);
                match subindex {
                    0 => write_u8(5, buf),
                    1 => write_u32(pdo.cob.resolve(self.node_id), buf),
                    2 => write_u8(pdo.transmission_type.raw(), buf),
                    3 => write_u16(pdo.inhibit_100us, buf),
                    5 => write_u16(pdo.timer_ms, buf),
                    _ => Err(OdError::NotFound),
                }
            }
            0x1600..=0x17FF => {
                let number = PdoNumber::new(index - 0x1600 + 1).ok_or(OdError::NotFound)?;
                let slot = self
                    .comm
                    .find_pdo_slot(PdoDir::Rx, number)
                    .ok_or(OdError::NotFound)?;
                let view = self.comm.mapping(PdoDir::Rx, slot);
                if subindex == 0 {
                    write_u8(view.active, buf)
                } else if let Some(m) = view.entries.get((subindex - 1) as usize) {
                    write_u32(m.to_mapping_value(), buf)
                } else {
                    Err(OdError::NotFound)
                }
            }
            0x1A00..=0x1BFF => {
                let number = PdoNumber::new(index - 0x1A00 + 1).ok_or(OdError::NotFound)?;
                let slot = self
                    .comm
                    .find_pdo_slot(PdoDir::Tx, number)
                    .ok_or(OdError::NotFound)?;
                let view = self.comm.mapping(PdoDir::Tx, slot);
                if subindex == 0 {
                    write_u8(view.active, buf)
                } else if let Some(m) = view.entries.get((subindex - 1) as usize) {
                    write_u32(m.to_mapping_value(), buf)
                } else {
                    Err(OdError::NotFound)
                }
            }
            _ => Err(OdError::NotFound),
        }
    }

    pub fn is_external(&self, index: u16, subindex: u8) -> bool {
        if is_stack_index(index) {
            false
        } else {
            self.od.is_external(index, subindex)
        }
    }

    pub fn upload_policy(&self, index: u16, subindex: u8) -> UploadPolicy {
        if is_stack_index(index) {
            if matches!(index, 0x1021 | 0x1022 | 0x1018 | 0x1200..=0x127F) {
                UploadPolicy::Const
            } else {
                UploadPolicy::Versioned
            }
        } else {
            self.od.upload_policy(index, subindex)
        }
    }

    /// Stream a chunk of a stack object at `offset` into `buf` (RFC §7.3).
    ///
    /// Serves `0x1021` directly from `OD::EDS_COMPRESSED` without any staging buffer,
    /// and other stack objects (<= 4 B) directly.
    pub fn read_chunk(
        &self,
        index: u16,
        subindex: u8,
        offset: u32,
        buf: &mut [u8],
    ) -> Result<Chunk, OdError> {
        if index == 0x1021 && subindex == 0 {
            if !OD::COMM_DEFAULTS.has_store_eds {
                return Err(OdError::NotFound);
            }
            let data = OD::EDS_COMPRESSED.ok_or(OdError::NotFound)?;
            let total = data.len();
            let off = (offset as usize).min(total);
            let n = (total - off).min(buf.len());
            buf[..n].copy_from_slice(&data[off..off + n]);
            return Ok(Chunk {
                len: n,
                total: Some(total as u32),
                version: 0,
            });
        }
        let total = self.read(index, subindex, buf)?;
        Ok(Chunk {
            len: total,
            total: Some(total as u32),
            version: 0,
        })
    }
}

impl<OD: ObjectDictionary> PdoReadView for ComposedOdRef<'_, OD> {
    fn lookup(&self, index: u16, subindex: u8) -> Option<&'static OdEntryMeta> {
        ComposedOdRef::lookup(self, index, subindex)
    }

    fn read(&self, index: u16, subindex: u8, buf: &mut [u8]) -> Result<usize, OdError> {
        ComposedOdRef::read(self, index, subindex, buf)
    }
}

// ---- COB-ID plan collision checking (RFC §7.1, §7.2) ----

/// Owner of a COB-ID claim in [`CobIdPlan`] (RFC §7.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CobIdOwner {
    Nmt,
    DefaultSdoRx,
    DefaultSdoTx,
    OwnHeartbeat,
    Emcy,
    LssRequest,
    LssResponse,
    Sync,
    ExtraSdoRx(u16),
    ExtraSdoTx(u16),
    Tpdo(PdoNumber),
    Rpdo(PdoNumber),
    HeartbeatConsumer(u8),
}

/// Storage-free view of every active COB-ID claimed by a node (RFC §7.1).
///
/// Iterates lazily with no capacity cap: NMT, default SDO RX/TX, own heartbeat,
/// enabled EMCY, LSS, active SYNC, `0x1201+` SDO servers, enabled PDOs, and
/// monitored `0x1016` heartbeat producers.
pub struct CobIdPlan<'a, C: CommStorage> {
    pub(crate) comm: &'a C,
    pub(crate) sync: &'a ScalarSyncConfig,
    pub(crate) emcy_cob: CobIdSource,
    pub(crate) node_id: NodeId,
    pub(crate) max_hb_monitors: usize,
}

impl<'a, C: CommStorage> CobIdPlan<'a, C> {
    /// Lazily visit every `(CobIdOwner, cob_id)` claim in the active plan.
    pub fn for_each_claim(&self, mut f: impl FnMut(CobIdOwner, u16)) {
        f(CobIdOwner::Nmt, CobId::nmt().raw());
        f(CobIdOwner::DefaultSdoRx, CobId::sdo_rx(self.node_id).raw());
        f(CobIdOwner::DefaultSdoTx, CobId::sdo_tx(self.node_id).raw());
        f(CobIdOwner::OwnHeartbeat, CobId::heartbeat(self.node_id).raw());
        if self.emcy_cob.is_enabled(self.node_id) {
            f(CobIdOwner::Emcy, self.emcy_cob.cob_id(self.node_id));
        }
        f(CobIdOwner::LssRequest, LSS_REQUEST_COB);
        f(CobIdOwner::LssResponse, LSS_RESPONSE_COB);
        if let Some(sync_id) = self.sync.cob_id() {
            f(CobIdOwner::Sync, sync_id);
        }
        for srv in self.comm.sdo_servers() {
            f(CobIdOwner::ExtraSdoRx(srv.number), srv.cob_rx.cob_id(self.node_id));
            f(CobIdOwner::ExtraSdoTx(srv.number), srv.cob_tx.cob_id(self.node_id));
        }
        for slot in 0..C::TPDO {
            let p = self.comm.pdo(PdoDir::Tx, slot);
            if p.cob.is_enabled(self.node_id) {
                if let Some(num) = self.comm.pdo_number(PdoDir::Tx, slot) {
                    f(CobIdOwner::Tpdo(num), p.cob.cob_id(self.node_id));
                }
            }
        }
        for slot in 0..C::RPDO {
            let p = self.comm.pdo(PdoDir::Rx, slot);
            if p.cob.is_enabled(self.node_id) {
                if let Some(num) = self.comm.pdo_number(PdoDir::Rx, slot) {
                    f(CobIdOwner::Rpdo(num), p.cob.cob_id(self.node_id));
                }
            }
        }
        let hb_slice = self.comm.hb_consumers();
        let active_hb = hb_slice.len().min(self.max_hb_monitors);
        for &raw in &hb_slice[..active_hb] {
            let timeout = (raw & 0xFFFF) as u16;
            let producer = ((raw >> 16) & 0xFF) as u8;
            if timeout != 0 && (1..=127).contains(&producer) {
                f(
                    CobIdOwner::HeartbeatConsumer(producer),
                    CobId::heartbeat(NodeId::new(producer).unwrap()).raw(),
                );
            }
        }
    }

    /// True if the active COB-ID plan has no forbidden collisions (RFC §7.2).
    pub fn is_valid(&self) -> bool {
        validate_cob_id_plan(
            self.comm,
            self.sync,
            self.emcy_cob,
            self.node_id,
            self.max_hb_monitors,
        )
    }
}

/// Check whether the complete active COB-ID plan for `(comm, sync, emcy, node_id)` is
/// collision-free:
/// - Fixed services: NMT (0x000), EMCY (when enabled), own HB (0x700+id), default SDO
///   RX/TX (0x600+id, 0x580+id), LSS (0x7E4, 0x7E5).
/// - Extra SDO servers (0x1201+): non-zero, rx != tx, distinct from fixed, each other,
///   SYNC, enabled PDOs, and monitored 0x1016 HB producers.
/// - SYNC (0x1005): valid standard 11-bit ID, distinct from fixed, SDOs, enabled PDOs,
///   and monitored 0x1016 HB producers.
/// - Enabled TPDOs: distinct from fixed, SDOs, SYNC, monitored HB, other enabled TPDOs,
///   and enabled RPDOs.
/// - Enabled RPDOs: distinct from fixed, SDOs, SYNC, monitored HB, and enabled TPDOs
///   (RPDO–RPDO duplicates ARE allowed per RFC §7.2 K10).
/// - Monitored 0x1016 HB consumers: valid active entries have distinct producer node IDs,
///   and `0x700 + producer` does not collide with SDOs, SYNC, or enabled PDOs.
pub(crate) fn validate_cob_id_plan<C: CommStorage>(
    comm: &C,
    sync: &ScalarSyncConfig,
    emcy_cob: CobIdSource,
    node_id: NodeId,
    max_hb_monitors: usize,
) -> bool {
    if !is_supported_sync_cob_id(sync.cob_raw) || !is_valid_sync_counter_overflow(sync.counter_overflow)
    {
        return false;
    }
    let sync_cob = sync.cob_id().unwrap_or(0);
    let def_rx = CobId::sdo_rx(node_id).raw();
    let def_tx = CobId::sdo_tx(node_id).raw();
    let own_hb = CobId::heartbeat(node_id).raw();
    let emcy_id = if emcy_cob.is_enabled(node_id) {
        emcy_cob.cob_id(node_id)
    } else {
        0
    };

    let non_emcy_fixed = [
        CobId::nmt().raw(),
        def_rx,
        def_tx,
        own_hb,
        LSS_REQUEST_COB,
        LSS_RESPONSE_COB,
    ];
    // Enabled EMCY must not collide with NMT, default SDO, own HB, or LSS.
    if emcy_id != 0 && non_emcy_fixed.contains(&emcy_id) {
        return false;
    }

    let fixed = [
        CobId::nmt().raw(),
        emcy_id,
        def_rx,
        def_tx,
        own_hb,
        LSS_REQUEST_COB,
        LSS_RESPONSE_COB,
    ];

    // SYNC vs fixed (excluding 0 placeholder)
    if sync_cob == 0 || fixed.iter().any(|&f| f != 0 && f == sync_cob) {
        return false;
    }

    // Extra SDO servers
    let servers = comm.sdo_servers();
    for (i, s) in servers.iter().enumerate() {
        let rx = s.cob_rx.cob_id(node_id);
        let tx = s.cob_tx.cob_id(node_id);
        if rx == 0 || tx == 0 || rx == tx {
            return false;
        }
        if fixed.iter().any(|&f| f != 0 && (f == rx || f == tx)) {
            return false;
        }
        if rx == sync_cob || tx == sync_cob {
            return false;
        }
        for other in &servers[(i + 1)..] {
            let orx = other.cob_rx.cob_id(node_id);
            let otx = other.cob_tx.cob_id(node_id);
            if rx == orx || rx == otx || tx == orx || tx == otx {
                return false;
            }
        }
    }

    let is_sdo = |cob: u16| -> bool {
        cob != 0
            && (cob == def_rx
                || cob == def_tx
                || servers
                    .iter()
                    .any(|s| s.cob_rx.cob_id(node_id) == cob || s.cob_tx.cob_id(node_id) == cob))
    };

    // Monitored 0x1016 HB consumers
    let hb_slice = comm.hb_consumers();
    let monitored_len = hb_slice.len().min(max_hb_monitors);
    for i in 0..monitored_len {
        let raw = hb_slice[i];
        let time_ms = (raw & 0xFFFF) as u16;
        if time_ms == 0 {
            continue;
        }
        if (raw >> 24) != 0 {
            return false;
        }
        let Some(prod) = NodeId::new(((raw >> 16) & 0xFF) as u8) else {
            return false;
        };
        let hb_cob = CobId::heartbeat(prod).raw();
        if is_sdo(hb_cob) || hb_cob == sync_cob || (emcy_id != 0 && hb_cob == emcy_id) {
            return false;
        }
        // Duplicate active producer check
        for &other_raw in &hb_slice[(i + 1)..monitored_len] {
            if (other_raw & 0xFFFF) != 0 && ((other_raw >> 16) & 0xFF) == prod.raw() as u32 {
                return false;
            }
        }
    }

    let is_monitored_hb = |cob: u16| -> bool {
        hb_slice[..monitored_len].iter().any(|&raw| {
            (raw & 0xFFFF) != 0
                && NodeId::new(((raw >> 16) & 0xFF) as u8)
                    .is_some_and(|p| CobId::heartbeat(p).raw() == cob)
        })
    };

    // Enabled TPDOs
    for i in 0..C::TPDO {
        if comm.pdo_number(PdoDir::Tx, i).is_none() {
            continue;
        }
        let pdo = comm.pdo(PdoDir::Tx, i);
        if !pdo.cob.is_enabled(node_id) {
            continue;
        }
        let cob = pdo.cob.cob_id(node_id);
        if is_sdo(cob)
            || cob == sync_cob
            || cob == LSS_REQUEST_COB
            || cob == LSS_RESPONSE_COB
            || cob == own_hb
            || (emcy_id != 0 && cob == emcy_id)
            || is_monitored_hb(cob)
        {
            return false;
        }
        // No TPDO-TPDO duplicate
        for j in (i + 1)..C::TPDO {
            if comm.pdo_number(PdoDir::Tx, j).is_some() {
                let other = comm.pdo(PdoDir::Tx, j);
                if other.cob.is_enabled(node_id) && other.cob.cob_id(node_id) == cob {
                    return false;
                }
            }
        }
        // No TPDO-RPDO duplicate
        for j in 0..C::RPDO {
            if comm.pdo_number(PdoDir::Rx, j).is_some() {
                let other = comm.pdo(PdoDir::Rx, j);
                if other.cob.is_enabled(node_id) && other.cob.cob_id(node_id) == cob {
                    return false;
                }
            }
        }
    }

    // Enabled RPDOs (RPDO-RPDO duplicates allowed!)
    for i in 0..C::RPDO {
        if comm.pdo_number(PdoDir::Rx, i).is_none() {
            continue;
        }
        let pdo = comm.pdo(PdoDir::Rx, i);
        if !pdo.cob.is_enabled(node_id) {
            continue;
        }
        let cob = pdo.cob.cob_id(node_id);
        if is_sdo(cob)
            || cob == sync_cob
            || cob == LSS_REQUEST_COB
            || cob == LSS_RESPONSE_COB
            || cob == own_hb
            || (emcy_id != 0 && cob == emcy_id)
            || is_monitored_hb(cob)
        {
            return false;
        }
    }

    true
}

/// Validate every active static PDO mapping in `view.comm` against the composed OD
/// (RFC §6.5): rejects stack objects in RPDOs, non-`0x1001` stack objects in TPDOs,
/// unmappable/missing/wrong-direction objects, and >64-bit payloads.
pub(crate) fn validate_static_pdo_mappings<OD: ObjectDictionary>(
    view: &ComposedOdRef<'_, OD>,
) -> Result<(), OdError> {
    for (dir, count, receive) in [
        (PdoDir::Tx, <OD::Comm as CommStorage>::TPDO, false),
        (PdoDir::Rx, <OD::Comm as CommStorage>::RPDO, true),
    ] {
        for slot in 0..count {
            if view.comm.pdo_number(dir, slot).is_none() {
                continue;
            }
            let mapping = view.comm.mapping(dir, slot);
            let mut total_bits = 0usize;
            for entry in mapping.active_entries() {
                let desc = entry.to_mapping_value();
                crate::pdo::engine::validate_mapping_target(view, desc, receive)?;
                total_bits += entry.bit_length as usize;
            }
            if total_bits > PDO_MAX_PAYLOAD_BITS {
                return Err(OdError::Abort(AbortCode::PdoLengthExceeded.into()));
            }
        }
    }
    Ok(())
}

/// Provisional LSS candidate node-ID validation against `OD::COMM_DEFAULTS` (RFC §10.4).
pub(crate) fn validate_lss_candidate_node_id<OD: ObjectDictionary>(
    candidate: NodeId,
    max_hb_monitors: usize,
) -> bool {
    let d = &OD::COMM_DEFAULTS;
    let comm = OD::Comm::defaults(d);
    let sync = ScalarSyncConfig::from_defaults(d);
    let emcy_cob = d
        .emcy_cob_id
        .map(|(c, _)| c)
        .unwrap_or(CobIdSource::NodeRelative {
            base: 0x080,
            flags: 0,
        });
    validate_cob_id_plan(&comm, &sync, emcy_cob, candidate, max_hb_monitors)
}

/// Write context for `ComposedOdMut`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteMode {
    /// Wire SDO download: enforces NMT state lock, wire access (`ro`/`const`), and `validate_write`.
    Sdo { nmt_state: NmtState },
    /// Application `Node::write_local`: ignores `ro` on app objects, enforces commissioning rules on stack objects.
    Local { nmt_state: NmtState },
    /// Inside `NodeHooks::on_reset`: ignores `ro` on app objects and bypasses NMT-state lock while enforcing all CiA 301 commissioning rules.
    ResetReplay,
}

/// Mutable composed OD view used by SDO server, `Node::write_local`, and `ResetCtx::write_local`.
pub(crate) struct ComposedOdMut<'a, OD: ObjectDictionary, const TPDO: usize, const RPDO: usize> {
    pub od: &'a mut OD,
    pub comm: &'a mut OD::Comm,
    pub emcy: &'a mut EmcyProducer,
    pub sync: &'a mut ScalarSyncConfig,
    pub hb: &'a mut HeartbeatProducer,
    pub tpdo: &'a mut TpdoEngine<TPDO>,
    pub rpdo: &'a mut RpdoEngine<RPDO>,
    pub identity: LssIdentity,
    pub node_id: NodeId,
    pub max_hb_monitors: usize,
    pub mode: WriteMode,
    /// Set if a PDO was disabled during this write (so `Node` can clear `pending_sync_tpdo`).
    pub disabled_tpdo_cob: Option<u16>,
    /// Set if a SYNC scalar was modified.
    pub sync_dirty: bool,
    /// Set if 0x1016 or 0x1017 was modified.
    pub hb_dirty: bool,
}

impl<OD: ObjectDictionary, const TPDO: usize, const RPDO: usize>
    ComposedOdMut<'_, OD, TPDO, RPDO>
{
    pub(crate) fn as_ref(&self) -> ComposedOdRef<'_, OD> {
        ComposedOdRef {
            od: self.od,
            comm: self.comm,
            emcy: self.emcy,
            sync: self.sync,
            hb: self.hb,
            identity: self.identity,
            node_id: self.node_id,
        }
    }

    pub fn write_entry(
        &mut self,
        index: u16,
        subindex: u8,
        data: &[u8],
    ) -> Result<(), LocalWriteError> {
        if !is_stack_index(index) {
            return match self.mode {
                WriteMode::Sdo { .. } => {
                    self.od.validate_write(index, subindex, data)?;
                    self.od.write(index, subindex, data)?;
                    Ok(())
                }
                WriteMode::Local { .. } | WriteMode::ResetReplay => {
                    self.od.write_local(index, subindex, data)?;
                    if matches!(self.mode, WriteMode::Local { .. }) {
                        self.tpdo.notify_changed(self.comm, self.node_id, index, subindex);
                    }
                    Ok(())
                }
            };
        }

        let is_local = !matches!(self.mode, WriteMode::Sdo { .. });
        let d = &OD::COMM_DEFAULTS;

        // Read-only stack objects
        match index {
            0x1001 => {
                if d.error_register.is_none() || subindex != 0 {
                    return Err(LocalWriteError::NotFound);
                }
                return if is_local {
                    Err(LocalWriteError::ReadOnlyStackObject(
                        "0x1001 is owned by EmcyProducer; use Node::set_error / clear_error",
                    ))
                } else {
                    Err(LocalWriteError::Od(OdError::ReadOnly))
                };
            }
            0x1018 => {
                let id_def = d.identity.ok_or(LocalWriteError::NotFound)?;
                if subindex != 0 && !id_def.has_sub(subindex) {
                    return Err(LocalWriteError::NotFound);
                }
                return if is_local {
                    Err(LocalWriteError::ReadOnlyStackObject(
                        "0x1018 is immutable after Node::new; set NodeConfig.identity",
                    ))
                } else {
                    Err(LocalWriteError::Od(OdError::ReadOnly))
                };
            }
            0x1021 | 0x1022 => {
                if !d.has_store_eds || subindex != 0 {
                    return Err(LocalWriteError::NotFound);
                }
                return if is_local {
                    Err(LocalWriteError::ReadOnlyStackObject(
                        "0x1021/0x1022 are generated const EDS objects",
                    ))
                } else {
                    Err(LocalWriteError::Od(OdError::ReadOnly))
                };
            }
            0x1200..=0x127F => {
                if index == 0x1200 {
                    if !d.has_default_sdo {
                        return Err(LocalWriteError::NotFound);
                    }
                } else {
                    let number = index - 0x1200 + 1;
                    self.comm
                        .sdo_servers()
                        .iter()
                        .find(|s| s.number == number)
                        .ok_or(LocalWriteError::NotFound)?;
                }
                if subindex > 2 {
                    return Err(LocalWriteError::NotFound);
                }
                return if is_local {
                    Err(LocalWriteError::ReadOnlyStackObject(
                        "0x1201+ SDO server parameters are const",
                    ))
                } else {
                    Err(LocalWriteError::Od(OdError::ReadOnly))
                };
            }
            _ => {}
        }

        // Configurable stack objects
        match index {
            0x1005 if subindex == 0 => {
                let (_, acc) = d.sync_cob_id.ok_or(LocalWriteError::NotFound)?;
                check_stack_access(acc)?;
                let raw = parse_u32(data)?;
                if !is_supported_sync_cob_id(raw) {
                    return Err(LocalWriteError::Abort(AbortCode::ValueRangeExceeded.into()));
                }
                let mut trial_sync = *self.sync;
                trial_sync.cob_raw = raw;
                if !validate_cob_id_plan(
                    self.comm,
                    &trial_sync,
                    self.emcy.cob_id_source(),
                    self.node_id,
                    self.max_hb_monitors,
                ) {
                    return Err(LocalWriteError::Abort(
                        AbortCode::ParameterIncompatibility.into(),
                    ));
                }
                self.sync.cob_raw = raw;
                self.sync_dirty = true;
                Ok(())
            }
            0x1006 if subindex == 0 => {
                let (_, acc) = d.sync_period_us.ok_or(LocalWriteError::NotFound)?;
                check_stack_access(acc)?;
                let val = parse_u32(data)?;
                self.sync.period_us = val;
                self.sync_dirty = true;
                Ok(())
            }
            0x1007 if subindex == 0 => {
                let (_, acc) = d.sync_window_us.ok_or(LocalWriteError::NotFound)?;
                check_stack_access(acc)?;
                let val = parse_u32(data)?;
                self.sync.window_us = val;
                self.sync_dirty = true;
                Ok(())
            }
            0x1019 if subindex == 0 => {
                let (_, acc) = d.sync_counter_overflow.ok_or(LocalWriteError::NotFound)?;
                check_stack_access(acc)?;
                let val = parse_u8(data)?;
                if self.sync.period_us != 0 {
                    return Err(LocalWriteError::Abort(
                        AbortCode::DataTransferDeviceState.into(),
                    ));
                }
                if !is_valid_sync_counter_overflow(val) {
                    return Err(LocalWriteError::Abort(AbortCode::ValueRangeExceeded.into()));
                }
                self.sync.counter_overflow = val;
                self.sync_dirty = true;
                Ok(())
            }
            0x1014 if subindex == 0 => {
                let (_, acc) = d.emcy_cob_id.ok_or(LocalWriteError::NotFound)?;
                check_stack_access(acc)?;
                let raw = parse_u32(data)?;
                // Reject 29-bit frames (bit 29) and reserved bits 11..=28; reject ID 0 when valid
                if (raw & 0x3FFF_F800) != 0 || ((raw & 0x8000_0000) == 0 && (raw & 0x7FF) == 0) {
                    return Err(LocalWriteError::Abort(AbortCode::ValueRangeExceeded.into()));
                }
                let new_cob = self.emcy.cob_id_source().with_raw_write(raw, self.node_id);
                if !validate_cob_id_plan(
                    self.comm,
                    self.sync,
                    new_cob,
                    self.node_id,
                    self.max_hb_monitors,
                ) {
                    return Err(LocalWriteError::Abort(
                        AbortCode::ParameterIncompatibility.into(),
                    ));
                }
                self.emcy.set_cob_id(new_cob);
                Ok(())
            }
            0x1015 if subindex == 0 => {
                let (_, acc) = d.emcy_inhibit_100us.ok_or(LocalWriteError::NotFound)?;
                check_stack_access(acc)?;
                let val = parse_u16(data)?;
                self.emcy.set_inhibit_100us(val);
                Ok(())
            }
            0x1017 if subindex == 0 => {
                let (_, acc) = d.hb_producer.ok_or(LocalWriteError::NotFound)?;
                check_stack_access(acc)?;
                let val = parse_u16(data)?;
                self.hb.set_interval_ms(val);
                self.hb_dirty = true;
                Ok(())
            }
            0x1016 => {
                if d.hb_consumer_access.is_none() && d.hb_consumer_slot_access.is_none() {
                    return Err(LocalWriteError::NotFound);
                }
                if subindex == 0 {
                    return Err(LocalWriteError::Od(OdError::ReadOnly));
                }
                let acc = hb_consumer_slot_access(d, self.comm.hb_consumers().len(), subindex)
                    .ok_or(LocalWriteError::NotFound)?;
                let slot = (subindex - 1) as usize;
                check_stack_access(acc)?;
                let raw = parse_u32(data)?;
                let time_ms = (raw & 0xFFFF) as u16;
                let prod_byte = ((raw >> 16) & 0xFF) as u8;
                if (raw >> 24) != 0 || (time_ms != 0 && NodeId::new(prod_byte).is_none()) {
                    return Err(LocalWriteError::Abort(AbortCode::ValueRangeExceeded.into()));
                }
                let old = self.comm.hb_consumers()[slot];
                self.comm.hb_consumers_mut()[slot] = raw;
                if !validate_cob_id_plan(
                    self.comm,
                    self.sync,
                    self.emcy.cob_id_source(),
                    self.node_id,
                    self.max_hb_monitors,
                ) {
                    self.comm.hb_consumers_mut()[slot] = old;
                    return Err(LocalWriteError::Abort(
                        AbortCode::ParameterIncompatibility.into(),
                    ));
                }
                self.hb_dirty = true;
                Ok(())
            }
            0x1400..=0x15FF => self.write_pdo_comm(PdoDir::Rx, index - 0x1400 + 1, subindex, data),
            0x1800..=0x19FF => self.write_pdo_comm(PdoDir::Tx, index - 0x1800 + 1, subindex, data),
            0x1600..=0x17FF => {
                self.write_pdo_mapping(PdoDir::Rx, index - 0x1600 + 1, subindex, data)
            }
            0x1A00..=0x1BFF => {
                self.write_pdo_mapping(PdoDir::Tx, index - 0x1A00 + 1, subindex, data)
            }
            _ => Err(LocalWriteError::NotFound),
        }
    }

    fn check_pdo_nmt_state(&self) -> Result<(), LocalWriteError> {
        match self.mode {
            WriteMode::Sdo { nmt_state } | WriteMode::Local { nmt_state }
                if nmt_state == NmtState::Operational =>
            {
                Err(LocalWriteError::Abort(
                    AbortCode::DataTransferDeviceState.into(),
                ))
            }
            _ => Ok(()),
        }
    }

    fn write_pdo_comm(
        &mut self,
        dir: PdoDir,
        pdo_num: u16,
        subindex: u8,
        data: &[u8],
    ) -> Result<(), LocalWriteError> {
        let number = PdoNumber::new(pdo_num).ok_or(LocalWriteError::NotFound)?;
        let slot = self
            .comm
            .find_pdo_slot(dir, number)
            .ok_or(LocalWriteError::NotFound)?;
        if subindex == 0 {
            return Err(LocalWriteError::Od(OdError::ReadOnly));
        }
        self.check_pdo_nmt_state()?;

        match subindex {
            1 => {
                let raw = parse_u32(data)?;
                // Reject 29-bit frames (bit 29) and reserved bits 11..=28
                if (raw & 0x3FFF_F800) != 0 {
                    return Err(LocalWriteError::Abort(AbortCode::ValueRangeExceeded.into()));
                }
                let new_enabled = (raw & 0x8000_0000) == 0;
                let new_id = (raw & 0x7FF) as u16;
                if new_enabled && new_id == 0 {
                    return Err(LocalWriteError::Abort(AbortCode::ValueRangeExceeded.into()));
                }

                let old_cob = self.comm.pdo(dir, slot).cob;
                let was_enabled = old_cob.is_enabled(self.node_id);
                let old_id = old_cob.cob_id(self.node_id);

                // RFC §7.2 K09: on an enabled PDO, writes may toggle only bit 31 or bit 30
                // (the 11-bit identifier itself cannot change while the PDO is enabled).
                if was_enabled && new_id != old_id {
                    return Err(LocalWriteError::Abort(AbortCode::ValueRangeExceeded.into()));
                }

                let updated_cob = old_cob.with_raw_write(raw, self.node_id);
                self.comm.pdo_mut(dir, slot).cob = updated_cob;

                if new_enabled
                    && !validate_cob_id_plan(
                        self.comm,
                        self.sync,
                        self.emcy.cob_id_source(),
                        self.node_id,
                        self.max_hb_monitors,
                    )
                {
                    self.comm.pdo_mut(dir, slot).cob = old_cob;
                    return Err(LocalWriteError::Abort(
                        AbortCode::ParameterIncompatibility.into(),
                    ));
                }

                // RFC §7.2: disabling a PDO discards runtime state encoded under current mapping.
                if was_enabled && !new_enabled {
                    match dir {
                        PdoDir::Tx => {
                            self.tpdo.discard_slot(slot);
                            self.disabled_tpdo_cob = Some(old_id);
                        }
                        PdoDir::Rx => {
                            self.rpdo.discard_slot(slot);
                        }
                    }
                }
                Ok(())
            }
            2 => {
                let raw = parse_u8(data)?;
                if (241..=253).contains(&raw) {
                    return Err(LocalWriteError::Abort(AbortCode::ValueRangeExceeded.into()));
                }
                let tt = TransmissionType::from_raw(raw)
                    .ok_or_else(|| LocalWriteError::Abort(AbortCode::ValueRangeExceeded.into()))?;
                self.comm.pdo_mut(dir, slot).transmission_type = tt;
                Ok(())
            }
            3 if dir == PdoDir::Tx => {
                let val = parse_u16(data)?;
                // RFC §7.2: inhibit time (sub 3) is refused while the PDO is valid.
                if self.comm.pdo(dir, slot).cob.is_enabled(self.node_id) {
                    return Err(LocalWriteError::Abort(
                        AbortCode::DataTransferDeviceState.into(),
                    ));
                }
                self.comm.pdo_mut(dir, slot).inhibit_100us = val;
                Ok(())
            }
            5 => {
                let val = parse_u16(data)?;
                self.comm.pdo_mut(dir, slot).timer_ms = val;
                Ok(())
            }
            _ => Err(LocalWriteError::NotFound),
        }
    }

    fn write_pdo_mapping(
        &mut self,
        dir: PdoDir,
        pdo_num: u16,
        subindex: u8,
        data: &[u8],
    ) -> Result<(), LocalWriteError> {
        let number = PdoNumber::new(pdo_num).ok_or(LocalWriteError::NotFound)?;
        let slot = self
            .comm
            .find_pdo_slot(dir, number)
            .ok_or(LocalWriteError::NotFound)?;

        // Check bounds & mutability first
        let (mutable, cap, active) = {
            let view = self.comm.mapping(dir, slot);
            (view.mutable, view.entries.len(), view.active)
        };
        if subindex > 0 && (subindex as usize) > cap {
            return Err(LocalWriteError::NotFound);
        }
        if !mutable {
            return Err(LocalWriteError::Od(OdError::ReadOnly));
        }

        self.check_pdo_nmt_state()?;

        // RFC §7.2 K52: every write to sub0 and mapping entries requires the PDO to be disabled.
        if self.comm.pdo(dir, slot).cob.is_enabled(self.node_id) {
            return Err(LocalWriteError::Abort(
                AbortCode::DataTransferDeviceState.into(),
            ));
        }

        if subindex == 0 {
            let count = parse_u8(data)?;
            if (count as usize) > cap {
                return Err(LocalWriteError::Abort(AbortCode::ValueTooHigh.into()));
            }
            // Validate entries 0..count against composed view
            let receive = dir == PdoDir::Rx;
            let mut total_bits = 0usize;
            {
                let view_od = self.as_ref();
                let mappings = self.comm.mapping(dir, slot);
                for m in &mappings.entries[..count as usize] {
                    let desc = m.to_mapping_value();
                    crate::pdo::engine::validate_mapping_target(&view_od, desc, receive)?;
                    total_bits += m.bit_length as usize;
                }
            }
            if total_bits > PDO_MAX_PAYLOAD_BITS {
                return Err(LocalWriteError::Abort(AbortCode::PdoLengthExceeded.into()));
            }
            if let Some((_, active_ref)) = self.comm.mapping_mut(dir, slot) {
                *active_ref = count;
            }
            Ok(())
        } else {
            if active != 0 {
                return Err(LocalWriteError::Od(OdError::ReadOnly));
            }
            let raw = parse_u32(data)?;
            if (raw & 0xFF) as usize > PDO_MAX_PAYLOAD_BITS {
                return Err(LocalWriteError::Abort(AbortCode::ValueRangeExceeded.into()));
            }
            if let Some((entries, _)) = self.comm.mapping_mut(dir, slot) {
                entries[(subindex - 1) as usize] = PdoMapping::from_mapping_value(raw);
            }
            Ok(())
        }
    }
}

fn check_stack_access(access: AccessType) -> Result<(), LocalWriteError> {
    if matches!(access, AccessType::Ro | AccessType::Const) {
        Err(LocalWriteError::Od(OdError::ReadOnly))
    } else {
        Ok(())
    }
}

fn parse_u8(data: &[u8]) -> Result<u8, LocalWriteError> {
    if data.len() != 1 {
        return Err(LocalWriteError::Od(OdError::DataTypeMismatch));
    }
    Ok(data[0])
}

fn parse_u16(data: &[u8]) -> Result<u16, LocalWriteError> {
    let arr: [u8; 2] = data
        .try_into()
        .map_err(|_| LocalWriteError::Od(OdError::DataTypeMismatch))?;
    Ok(u16::from_le_bytes(arr))
}

fn parse_u32(data: &[u8]) -> Result<u32, LocalWriteError> {
    let arr: [u8; 4] = data
        .try_into()
        .map_err(|_| LocalWriteError::Od(OdError::DataTypeMismatch))?;
    Ok(u32::from_le_bytes(arr))
}

/// Implement `ObjectDictionary` for `ComposedOdMut` so `SdoServer` can drive it
/// directly until Phase 2a.2 inverts the SDO server codec.
impl<OD: ObjectDictionary, const TPDO: usize, const RPDO: usize> ObjectDictionary
    for ComposedOdMut<'_, OD, TPDO, RPDO>
{
    type Comm = OD::Comm;

    fn lookup(&self, index: u16, subindex: u8) -> Option<&'static OdEntryMeta> {
        self.as_ref().lookup(index, subindex)
    }

    fn read(&self, index: u16, subindex: u8, buf: &mut [u8]) -> Result<usize, OdError> {
        self.as_ref().read(index, subindex, buf)
    }

    fn write(&mut self, index: u16, subindex: u8, data: &[u8]) -> Result<(), OdError> {
        self.write_entry(index, subindex, data).map_err(|e| match e {
            LocalWriteError::NotFound => OdError::NotFound,
            LocalWriteError::ReadOnlyStackObject(_) => OdError::ReadOnly,
            LocalWriteError::Od(o) => o,
            LocalWriteError::Abort(a) => OdError::Abort(a),
        })
    }

    fn sub_count(&self, index: u16) -> Option<u8> {
        self.as_ref().sub_count(index)
    }

    fn validate_write(&self, _index: u16, _subindex: u8, _data: &[u8]) -> Result<(), OdError> {
        // Validation runs inside `write_entry` for both stack and application objects.
        Ok(())
    }
}
