use crate::cobid::NodeId;
use crate::comm::{CommStorage, PdoDir};
use crate::hooks::{NodeHooks, ObjectId, RpdoDisposition, RpdoFieldReq};
use crate::od::{AccessType, ObjectDictionary, OdEntryMeta, OdError, OdEvent, OdEventSource};
use crate::transport::CanFrame;
use heapless::{Deque, Vec};

/// Read-only view of the composed OD used by TPDO sampling and mapping validation.
///
/// Implemented for every [`ObjectDictionary`] (application-only) and for `Node`'s
/// composed view (which additionally exposes `0x1001` from `EmcyProducer`).
pub trait PdoReadView {
    fn lookup(&self, index: u16, subindex: u8) -> Option<&'static OdEntryMeta>;
    fn read(&self, index: u16, subindex: u8, buf: &mut [u8]) -> Result<usize, OdError>;
}

impl<T: ObjectDictionary> PdoReadView for T {
    fn lookup(&self, index: u16, subindex: u8) -> Option<&'static OdEntryMeta> {
        ObjectDictionary::lookup(self, index, subindex)
    }

    fn read(&self, index: u16, subindex: u8, buf: &mut [u8]) -> Result<usize, OdError> {
        ObjectDictionary::read(self, index, subindex, buf)
    }
}

/// True if `index` is a stack-owned communication object (RFC §6.1).
/// Stack objects are never valid RPDO targets (RFC §6.5).
pub const fn is_stack_index(index: u16) -> bool {
    matches!(
        index,
        0x1001
            | 0x1005..=0x1007
            | 0x1014..=0x1019
            | 0x1021..=0x1022
            | 0x1200..=0x127F
            | 0x1400..=0x1BFF
    )
}

/// Maximum PDO payload size in bits.
///
/// A classic CANopen PDO carries at most 8 data bytes = 64 bits. This is a
/// fixed CiA 301 / classic-CAN fact, independent of how many mapping entries a
/// PDO holds. Enforced against the sum of mapped entry bit lengths.
pub const PDO_MAX_PAYLOAD_BITS: usize = 64;

/// Default storage capacity for PDO mapping records.
///
/// With bit-granular mapping, the [`PDO_MAX_PAYLOAD_BITS`] budget permits up to
/// 64 one-bit mapped objects in one PDO, so mapping storage defaults to that
/// worst case. The payload-size limit is still enforced separately (a full 64
/// entries only fits if every entry is one bit).
///
/// This must equal the `PDO_MAX_MAPPINGS` in `canopen-derive`'s `dsl.rs`: the
/// derive crate sizes generated arrays against this constant but uses its own
/// copy for the parse-time entry-count check.
pub const PDO_MAX_MAPPINGS: usize = 64;

/// One PDO mapping entry: which OD entry maps to which bits in the PDO frame.
#[derive(Clone, Copy, Debug, Default)]
pub struct PdoMapping {
    /// OD index
    pub index: u16,
    /// OD subindex
    pub subindex: u8,
    /// Length in bits.
    pub bit_length: u8,
}

impl PdoMapping {
    /// Decode a CANopen PDO mapping value (0xIIIISSLL).
    pub const fn from_mapping_value(val: u32) -> Self {
        Self {
            index: (val >> 16) as u16,
            subindex: (val >> 8) as u8,
            bit_length: val as u8,
        }
    }

    /// Encode to CANopen PDO mapping value.
    pub const fn to_mapping_value(self) -> u32 {
        (self.index as u32) << 16 | (self.subindex as u32) << 8 | self.bit_length as u32
    }
}

/// CiA 301 dummy mapping: entries mapping a static data type carry no data —
/// TPDOs emit zero bits, RPDOs skip the bits without an OD write. Keep in
/// sync with the same range check in canopen-derive/src/eds_parser.rs.
const fn is_dummy_mapping_index(index: u16) -> bool {
    matches!(index, 0x0001..=0x0007)
}

const fn bytes_for_bits(bits: usize) -> usize {
    (bits + 7) / 8
}

// ---- Transmission type constants (CiA 301) ----

/// Synchronous, acyclic — sent only when triggered, on the next SYNC.
pub const SYNC_ACYCLIC: u8 = 0;
/// Synchronous, cyclic — sent every N SYNC messages. Use [`sync_cyclic`] to construct.
pub const SYNC_CYCLIC_1: u8 = 1;
/// Event-driven, manufacturer-specific trigger.
pub const EVENT_DRIVEN_MANUFACTURER: u8 = 254;
/// Event-driven, device-profile-specific trigger.
pub const EVENT_DRIVEN: u8 = 255;

/// Synchronous, cyclic transmission type: send every `n` SYNCs (1..=240).
pub const fn sync_cyclic(n: u8) -> u8 {
    assert!(n >= 1 && n <= 240, "sync_cyclic: n must be 1..=240");
    n
}

/// [`TransmissionType::is_synchronous`] on the raw wire value, for the engines
/// (which store transmission types as the `u8` the OD holds).
const fn raw_is_synchronous(raw: u8) -> bool {
    raw <= 240
}

/// PDO transmission type (CiA 301 §7.5.2.31).
///
/// Typed view of the raw `u8` transmission type. Both forms are accepted
/// everywhere: use the enum for readability, or raw values if you speak
/// fluent CANopen (`TransmissionType::from_raw(255)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum TransmissionType {
    /// 0 — synchronous acyclic: transmitted on the next SYNC after a trigger.
    SyncAcyclic,
    /// 1..=240 — synchronous cyclic: transmitted every N SYNC messages.
    SyncCyclic(u8),
    /// 252 — RTR-only, sampled on SYNC (TPDO only).
    RtrSync,
    /// 253 — RTR-only, event-driven (TPDO only).
    RtrEvent,
    /// 254 — event-driven, manufacturer-specific trigger.
    EventDrivenManufacturer,
    /// 255 — event-driven, device-profile-specific trigger.
    EventDriven,
}

impl TransmissionType {
    /// The raw CiA 301 wire value.
    pub const fn raw(self) -> u8 {
        match self {
            Self::SyncAcyclic => SYNC_ACYCLIC,
            Self::SyncCyclic(n) => {
                assert!(n >= 1 && n <= 240, "SyncCyclic: n must be 1..=240");
                n
            }
            Self::RtrSync => 252,
            Self::RtrEvent => 253,
            Self::EventDrivenManufacturer => EVENT_DRIVEN_MANUFACTURER,
            Self::EventDriven => EVENT_DRIVEN,
        }
    }

    /// True for the synchronous types (0..=240), which are the ones tied to
    /// the SYNC pulse: a TPDO transmits on it, an RPDO buffers received data
    /// until it. Everything else is event-driven or RTR.
    pub const fn is_synchronous(self) -> bool {
        matches!(self, Self::SyncAcyclic | Self::SyncCyclic(_))
    }

    /// Decode a raw CiA 301 value. Returns `None` for the reserved
    /// range 241..=251.
    pub const fn from_raw(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::SyncAcyclic),
            1..=240 => Some(Self::SyncCyclic(raw)),
            252 => Some(Self::RtrSync),
            253 => Some(Self::RtrEvent),
            254 => Some(Self::EventDrivenManufacturer),
            255 => Some(Self::EventDriven),
            _ => None,
        }
    }
}

impl From<TransmissionType> for u8 {
    fn from(tt: TransmissionType) -> u8 {
        tt.raw()
    }
}

/// CANopen PDO number (1..=512) — the `N` in `tpdo[N]`/`rpdo[N]`, the number
/// that determines the OD comm/mapping record addresses (`0x1400 + N - 1`,
/// …), and the numbering used by every public API.
///
/// Not to be confused with the dense engine slot: with sparse declarations
/// (`rpdo[1]` and `rpdo[79]`), RPDO79 sits in engine slot 1 but is always
/// addressed as PDO number 79. Slots are an internal storage detail.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PdoNumber(u16);

impl PdoNumber {
    pub const fn new(n: u16) -> Option<Self> {
        if n >= 1 && n <= 512 {
            Some(Self(n))
        } else {
            None
        }
    }

    /// Compile-time-checked constructor for literals: `PdoNumber::of::<79>()`.
    /// An out-of-range `N` fails the build, so no unwrap is needed.
    pub const fn of<const N: u16>() -> Self {
        const {
            assert!(N >= 1 && N <= 512, "PDO number must be 1..=512");
        }
        Self(N)
    }

    /// The raw 1-based CANopen PDO number.
    pub const fn raw(self) -> u16 {
        self.0
    }

    /// 0-based offset from the comm/mapping record range base
    /// (0x1400/0x1600/0x1800/0x1A00).
    pub const fn od_offset(self) -> u16 {
        self.0 - 1
    }
}

impl TryFrom<u16> for PdoNumber {
    type Error = ();
    fn try_from(n: u16) -> Result<Self, ()> {
        Self::new(n).ok_or(())
    }
}

impl From<PdoNumber> for u16 {
    fn from(n: PdoNumber) -> u16 {
        n.0
    }
}

/// Validate the object eligibility of a dynamic mapping at activation.
/// Existing dummy/partial-width handling is deliberately not redefined here.
/// Stack objects are never valid RPDO targets (RFC §6.5); `0x1001` is valid
/// for TPDOs when declared with `pdo_mappable`.
#[doc(hidden)]
pub fn validate_mapping_target(
    od: &impl PdoReadView,
    descriptor: u32,
    receive: bool,
) -> Result<(), crate::od::OdError> {
    let index = (descriptor >> 16) as u16;
    let bits = (descriptor & 0xff) as usize;
    if receive && is_stack_index(index) {
        return Err(crate::od::OdError::Abort(
            crate::sdo::AbortCode::ObjectCannotBeMapped.into(),
        ));
    }
    let eligible = if is_dummy_mapping_index(index) {
        (1..=PDO_MAX_PAYLOAD_BITS).contains(&bits)
    } else {
        od.lookup(index, (descriptor >> 8) as u8).is_some_and(|meta| {
            bits != 0
                && meta.data_type.size().is_some_and(|size| bits <= size * 8)
                && meta.pdo_mappable
                && if receive {
                    matches!(
                        meta.access,
                        crate::od::AccessType::Wo | crate::od::AccessType::Rw
                    )
                } else {
                    !matches!(meta.access, crate::od::AccessType::Wo)
                }
        })
    };
    if eligible {
        Ok(())
    } else {
        Err(crate::od::OdError::Abort(
            crate::sdo::AbortCode::ObjectCannotBeMapped.into(),
        ))
    }
}

/// TPDO runtime engine. Manages runtime transmission state for up to `N` transmit PDOs;
/// configuration and mappings live in [`CommStorage`] (RFC §6.3).
pub struct TpdoEngine<const N: usize = 4> {
    sync_counter: [u8; N],
    timer_base_us: [u64; N],
    timer_started: [bool; N],
    has_sent: [bool; N],
    /// Application event latched for a synchronous acyclic TPDO (type 0),
    /// waiting for the SYNC that will transmit it.
    sync_event_pending: [bool; N],
    /// Application event latched for an asynchronous event-driven TPDO
    /// (types 254/255), waiting for inhibit time to expire.
    async_event_pending: [bool; N],
}

impl<const N: usize> Default for TpdoEngine<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> TpdoEngine<N> {
    pub const fn new() -> Self {
        Self {
            sync_counter: [0; N],
            timer_base_us: [0; N],
            timer_started: [false; N],
            has_sent: [false; N],
            sync_event_pending: [false; N],
            async_event_pending: [false; N],
        }
    }

    /// Latch an application change in every enabled TPDO which maps `(index, subindex)`.
    pub fn notify_changed(
        &mut self,
        comm: &impl CommStorage,
        node_id: NodeId,
        index: u16,
        subindex: u8,
    ) {
        for slot in 0..N {
            if comm.pdo_number(PdoDir::Tx, slot).is_none() {
                continue;
            }
            let pdo = comm.pdo(PdoDir::Tx, slot);
            if pdo.cob.is_enabled(node_id)
                && comm
                    .mapping(PdoDir::Tx, slot)
                    .active_entries()
                    .iter()
                    .any(|m| m.index == index && m.subindex == subindex)
            {
                self.latch_slot_event(comm, node_id, slot);
            }
        }
    }

    /// Latch an already mapping-resolved TPDO event (used by `OdGuard`).
    pub(crate) fn latch_slot_event(
        &mut self,
        comm: &impl CommStorage,
        node_id: NodeId,
        slot: usize,
    ) {
        if slot >= N || comm.pdo_number(PdoDir::Tx, slot).is_none() {
            return;
        }
        let pdo = comm.pdo(PdoDir::Tx, slot);
        if !pdo.cob.is_enabled(node_id) {
            return;
        }
        match pdo.transmission_type.raw() {
            0 => self.sync_event_pending[slot] = true,
            254 | 255 => self.async_event_pending[slot] = true,
            _ => {}
        }
    }

    /// Discard runtime state for a single TPDO slot when it is disabled (RFC §7.2).
    pub fn discard_slot(&mut self, slot: usize) {
        if slot < N {
            self.sync_counter[slot] = 0;
            self.sync_event_pending[slot] = false;
            self.async_event_pending[slot] = false;
            self.timer_started[slot] = false;
            self.has_sent[slot] = false;
        }
    }

    /// Drop every latched synchronous acyclic trigger (leaving Operational).
    pub fn discard_sync_events(&mut self) {
        self.sync_event_pending = [false; N];
    }

    /// Drop asynchronous application events which never became eligible (leaving Operational).
    pub fn discard_async_events(&mut self) {
        self.async_event_pending = [false; N];
        self.timer_started = [false; N];
        self.has_sent = [false; N];
    }

    /// Reset all runtime transmission state on CANopen reset.
    pub(crate) fn reset_communication_state(&mut self) {
        self.sync_counter = [0; N];
        self.sync_event_pending = [false; N];
        self.discard_async_events();
    }

    /// Called on SYNC reception. Returns frames to transmit for sync-triggered PDOs.
    pub fn on_sync(
        &mut self,
        comm: &impl CommStorage,
        node_id: NodeId,
        od: &impl PdoReadView,
        out: &mut Vec<CanFrame, N>,
    ) {
        for i in 0..N {
            if comm.pdo_number(PdoDir::Tx, i).is_none() {
                continue;
            }
            let pdo = comm.pdo(PdoDir::Tx, i);
            if !pdo.cob.is_enabled(node_id) {
                continue;
            }
            let tt = pdo.transmission_type.raw();
            if tt == 0 {
                if core::mem::take(&mut self.sync_event_pending[i]) {
                    if let Some(frame) = Self::build_pdo_frame(comm, node_id, i, od) {
                        let _ = out.push(frame);
                    }
                }
                continue;
            }
            if (1..=240).contains(&tt) {
                self.sync_counter[i] += 1;
                if self.sync_counter[i] >= tt {
                    self.sync_counter[i] = 0;
                    if let Some(frame) = Self::build_pdo_frame(comm, node_id, i, od) {
                        let _ = out.push(frame);
                    }
                }
            }
        }
    }

    /// Poll application triggers and event timers for asynchronous TPDOs.
    pub fn poll(
        &mut self,
        comm: &impl CommStorage,
        node_id: NodeId,
        od: &impl PdoReadView,
        now_us: u64,
        out: &mut Vec<CanFrame, N>,
    ) {
        self.poll_with(comm, node_id, od, now_us, |frame| out.push(*frame).is_ok());
    }

    /// Node's immediate transmit path: retain the trigger and timing state
    /// until the transport accepts the latest process image.
    pub(crate) fn poll_with(
        &mut self,
        comm: &impl CommStorage,
        node_id: NodeId,
        od: &impl PdoReadView,
        now_us: u64,
        mut accept: impl FnMut(&CanFrame) -> bool,
    ) {
        for i in 0..N {
            if comm.pdo_number(PdoDir::Tx, i).is_none() {
                continue;
            }
            let pdo = comm.pdo(PdoDir::Tx, i);
            if !pdo.cob.is_enabled(node_id) {
                continue;
            }
            let tt = pdo.transmission_type.raw();
            if tt != 254 && tt != 255 {
                continue;
            }

            let inhibit_us = pdo.inhibit_100us as u64 * 100;
            if !self.timer_started[i] {
                self.timer_base_us[i] = now_us;
                self.timer_started[i] = true;
            }
            let elapsed = now_us.wrapping_sub(self.timer_base_us[i]);

            let timer_trigger = pdo.timer_ms > 0 && {
                let interval_us = pdo.timer_ms as u64 * 1000;
                elapsed >= interval_us
            };

            let application_trigger = self.async_event_pending[i];
            if (application_trigger || timer_trigger)
                && (!self.has_sent[i] || elapsed >= inhibit_us)
            {
                if let Some(frame) = Self::build_pdo_frame(comm, node_id, i, od) {
                    if accept(&frame) {
                        self.timer_base_us[i] = now_us;
                        self.has_sent[i] = true;
                        self.async_event_pending[i] = false;
                    }
                }
            }
        }
    }

    pub(crate) fn event_payload(
        &self,
        comm: &impl CommStorage,
        node_id: NodeId,
        slot: usize,
        od: &impl PdoReadView,
    ) -> Option<u64> {
        if slot >= N || comm.pdo_number(PdoDir::Tx, slot).is_none() {
            return None;
        }
        let pdo = comm.pdo(PdoDir::Tx, slot);
        if pdo.cob.is_enabled(node_id) && matches!(pdo.transmission_type.raw(), 0 | 254 | 255) {
            let mappings = comm.mapping(PdoDir::Tx, slot);
            Self::pack_pdo_payload(mappings.active_entries(), od)
                .map(|(bytes, _)| u64::from_le_bytes(bytes))
        } else {
            None
        }
    }

    fn build_pdo_frame(
        comm: &impl CommStorage,
        node_id: NodeId,
        slot: usize,
        od: &impl PdoReadView,
    ) -> Option<CanFrame> {
        let pdo = comm.pdo(PdoDir::Tx, slot);
        let cob_id = pdo.cob.cob_id(node_id);
        if cob_id == 0 {
            return None; // Reserved for NMT.
        }
        let mappings = comm.mapping(PdoDir::Tx, slot);
        let (bytes, len) = Self::pack_pdo_payload(mappings.active_entries(), od)?;
        CanFrame::new(cob_id, &bytes[..len])
    }

    fn pack_pdo_payload(
        mappings: &[PdoMapping],
        od: &impl PdoReadView,
    ) -> Option<([u8; 8], usize)> {
        let mut data = [0u8; 8];
        let mut object_data = [0u8; 8];
        let mut bit_offset: usize = 0;

        for mapping in mappings {
            let bit_len = mapping.bit_length as usize;
            let end_bit = bit_offset + bit_len;
            if end_bit > 64 {
                return None; // PDO too long
            }
            if is_dummy_mapping_index(mapping.index) {
                bit_offset = end_bit;
                continue;
            }
            let Ok(read_len) = od.read(mapping.index, mapping.subindex, &mut object_data) else {
                return None;
            };
            if read_len * 8 < bit_len {
                return None;
            }
            super::copy_pdo_bits(&object_data, 0, &mut data, bit_offset, bit_len);
            object_data.fill(0);
            bit_offset = end_bit;
        }

        Some((data, bit_offset.div_ceil(8)))
    }
}

/// Unpack a received RPDO frame into the OD along `pdo`'s mappings, pushing
/// one `OdEvent` per entry successfully written. Returns the number of events
/// dropped because the queue was full.
///
/// Shared by immediate (event-driven) and deferred (synchronous, applied on
/// SYNC) commits so both produce identical OD writes and events.
fn apply_mapped<OD: ObjectDictionary, const EVT_QUEUE: usize>(
    pdo_number: PdoNumber,
    mappings: &[PdoMapping],
    data: &[u8],
    od: &mut OD,
    events: &mut Deque<OdEvent, EVT_QUEUE>,
    hooks: &mut impl NodeHooks<OD>,
) -> (u32, bool) {
    let mut bit_offset: usize = 0;
    let mut object_data = [0u8; 8];
    let mut dropped = 0u32;
    let mut any_written = false;

    for mapping in mappings {
        let bit_len = mapping.bit_length as usize;
        let end_bit = bit_offset + bit_len;
        let object_len = bytes_for_bits(bit_len);
        if end_bit > data.len() * 8 || object_len > object_data.len() {
            break;
        }
        if is_dummy_mapping_index(mapping.index) {
            bit_offset = end_bit;
            continue;
        }
        if is_stack_index(mapping.index) || od.is_external(mapping.index, mapping.subindex) {
            // Stack and external objects are never valid RPDO targets (RFC §6.5, §7.4).
            bit_offset = end_bit;
            continue;
        }
        let Some(meta) = od.lookup(mapping.index, mapping.subindex) else {
            bit_offset = end_bit;
            continue;
        };
        if matches!(meta.access, AccessType::Ro | AccessType::Const) {
            bit_offset = end_bit;
            continue;
        }
        super::copy_pdo_bits(data, bit_offset, &mut object_data, 0, bit_len);
        let write_len = match meta.data_type.size() {
            Some(size) if size >= object_len && size <= object_data.len() => {
                if is_signed_integer(meta.data_type) {
                    super::sign_extend_pdo_bits(&mut object_data[..size], bit_len);
                }
                size
            }
            _ => object_len,
        };
        let req = RpdoFieldReq {
            pdo: pdo_number,
            obj: ObjectId::new(mapping.index, mapping.subindex),
            data: &object_data[..write_len],
        };
        if hooks.on_rpdo_write(od, &req) == RpdoDisposition::Commit
            && od
                .write(mapping.index, mapping.subindex, &object_data[..write_len])
                .is_ok()
        {
            any_written = true;
            if events.is_full() {
                let _ = events.pop_front();
                dropped = dropped.saturating_add(1);
            }
            let _ = events.push_back(OdEvent {
                index: mapping.index,
                subindex: mapping.subindex,
                source: OdEventSource::Rpdo,
            });
        }
        object_data.fill(0);
        bit_offset = end_bit;
    }
    (dropped, any_written)
}

fn is_signed_integer(data_type: crate::datatypes::DataType) -> bool {
    use crate::datatypes::DataType;
    matches!(
        data_type,
        DataType::I8 | DataType::I16 | DataType::I24 | DataType::I32 | DataType::I64
    )
}

/// Exact classic-CAN payload length implied by an RPDO mapping.
fn mapped_payload_len(mappings: &[PdoMapping]) -> Option<usize> {
    let total_bits = mappings
        .iter()
        .map(|mapping| mapping.bit_length as usize)
        .sum::<usize>();
    (total_bits <= PDO_MAX_PAYLOAD_BITS).then_some(bytes_for_bits(total_bits))
}

/// RPDO runtime engine. Manages runtime reception/deadline state for up to `N` receive PDOs;
/// configuration and mappings live in [`CommStorage`] (RFC §6.3).
pub struct RpdoEngine<const N: usize = 4> {
    /// Frame received by a synchronous RPDO, awaiting the next SYNC.
    pending: [Option<CanFrame>; N],
    /// Timestamp of the last received frame per slot (valid when `armed`).
    last_rx_us: [u64; N],
    /// Deadline monitoring armed: at least one frame received since entering Operational.
    armed: [bool; N],
    /// Deadline currently expired (set by `check_deadlines`, cleared by next reception).
    expired: [bool; N],
    /// Matching frames dropped because they were shorter than the mapping.
    length_errors: u32,
}

impl<const N: usize> Default for RpdoEngine<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> RpdoEngine<N> {
    pub const fn new() -> Self {
        Self {
            pending: [None; N],
            last_rx_us: [0; N],
            armed: [false; N],
            expired: [false; N],
            length_errors: 0,
        }
    }

    /// Number of RPDO frames not processed because they carried fewer bytes
    /// than their mapping requires (CiA 301 EMCY 0x8210 condition).
    pub fn length_errors(&self) -> u32 {
        self.length_errors
    }

    /// Discard buffered frame and deadline state for a single RPDO slot when it
    /// is disabled (RFC §7.2).
    pub fn discard_slot(&mut self, slot: usize) {
        if slot < N {
            self.pending[slot] = None;
            self.armed[slot] = false;
            self.expired[slot] = false;
        }
    }

    /// Process an incoming CAN frame against all matching enabled RPDOs (RFC §7.2 K10).
    pub fn process<OD: ObjectDictionary, const EVT_QUEUE: usize>(
        &mut self,
        comm: &impl CommStorage,
        node_id: NodeId,
        frame: &CanFrame,
        od: &mut OD,
        events: &mut Deque<OdEvent, EVT_QUEUE>,
        now_us: u64,
    ) -> bool {
        self.process_with_drop_count(comm, node_id, frame, od, events, now_us)
            .0
    }

    pub fn process_with_drop_count<OD: ObjectDictionary, const EVT_QUEUE: usize>(
        &mut self,
        comm: &impl CommStorage,
        node_id: NodeId,
        frame: &CanFrame,
        od: &mut OD,
        events: &mut Deque<OdEvent, EVT_QUEUE>,
        now_us: u64,
    ) -> (bool, u32) {
        let (m, d, _) = self.on_frame_with_hooks(comm, node_id, frame, now_us, od, events, &mut ());
        (m, d)
    }

    /// Process an incoming CAN frame against all enabled RPDOs with per-field hooks (RFC §5.3).
    /// Returns `(matched, dropped_events, any_od_written)`.
    pub fn on_frame_with_hooks<OD: ObjectDictionary, const EVT_QUEUE: usize>(
        &mut self,
        comm: &impl CommStorage,
        node_id: NodeId,
        frame: &CanFrame,
        now_us: u64,
        od: &mut OD,
        events: &mut Deque<OdEvent, EVT_QUEUE>,
        hooks: &mut impl NodeHooks<OD>,
    ) -> (bool, u32, bool) {
        let mut matched = false;
        let mut dropped = 0u32;
        let mut any_written = false;

        for slot in 0..N {
            let pdo = comm.pdo(PdoDir::Rx, slot);
            if !pdo.cob.is_enabled(node_id) || frame.raw_id() != pdo.cob.cob_id(node_id) {
                continue;
            }
            let Some(pdo_number) = comm.pdo_number(PdoDir::Rx, slot) else {
                continue;
            };
            matched = true;
            let mappings = comm.mapping(PdoDir::Rx, slot);
            let active = mappings.active_entries();

            if mapped_payload_len(active).is_none_or(|len| frame.data().len() < len) {
                self.length_errors = self.length_errors.saturating_add(1);
                continue;
            }

            self.last_rx_us[slot] = now_us;
            self.armed[slot] = true;
            self.expired[slot] = false;

            if raw_is_synchronous(pdo.transmission_type.raw()) {
                self.pending[slot] = Some(*frame);
                continue;
            }

            let (d, w) = apply_mapped(pdo_number, active, frame.data(), od, events, hooks);
            dropped = dropped.saturating_add(d);
            any_written |= w;
        }

        (matched, dropped, any_written)
    }

    /// Process an incoming CAN frame against all enabled RPDOs (without hooks).
    pub fn on_frame<OD: ObjectDictionary, const EVT_QUEUE: usize>(
        &mut self,
        comm: &impl CommStorage,
        node_id: NodeId,
        frame: &CanFrame,
        now_us: u64,
        od: &mut OD,
        events: &mut Deque<OdEvent, EVT_QUEUE>,
    ) -> (bool, u32) {
        let (m, d, _) = self.on_frame_with_hooks(comm, node_id, frame, now_us, od, events, &mut ());
        (m, d)
    }

    /// Commit every buffered synchronous RPDO to the OD with per-field hooks (RFC §5.3).
    /// Returns `(dropped_events, any_od_written)`.
    pub fn on_sync_with_hooks<OD: ObjectDictionary, const EVT_QUEUE: usize>(
        &mut self,
        comm: &impl CommStorage,
        od: &mut OD,
        events: &mut Deque<OdEvent, EVT_QUEUE>,
        hooks: &mut impl NodeHooks<OD>,
    ) -> (u32, bool) {
        let mut dropped = 0u32;
        let mut any_written = false;
        for slot in 0..N {
            let Some(frame) = self.pending[slot].take() else {
                continue;
            };
            let Some(pdo_number) = comm.pdo_number(PdoDir::Rx, slot) else {
                continue;
            };
            let mappings = comm.mapping(PdoDir::Rx, slot);
            let (d, w) = apply_mapped(
                pdo_number,
                mappings.active_entries(),
                frame.data(),
                od,
                events,
                hooks,
            );
            dropped = dropped.saturating_add(d);
            any_written |= w;
        }
        (dropped, any_written)
    }

    /// Commit every buffered synchronous RPDO to the OD, in slot order (without hooks).
    pub fn on_sync<OD: ObjectDictionary, const EVT_QUEUE: usize>(
        &mut self,
        comm: &impl CommStorage,
        od: &mut OD,
        events: &mut Deque<OdEvent, EVT_QUEUE>,
    ) -> u32 {
        self.on_sync_with_hooks(comm, od, events, &mut ()).0
    }

    /// Is a frame buffered for the RPDO with the given CANopen number?
    pub fn has_pending(&self, comm: &impl CommStorage, number: PdoNumber) -> bool {
        match comm.find_pdo_slot(PdoDir::Rx, number) {
            Some(slot) if slot < N => self.pending[slot].is_some(),
            _ => false,
        }
    }

    /// Drop every buffered synchronous RPDO without applying it.
    pub fn discard_pending(&mut self) {
        self.pending = [None; N];
    }

    /// Check all RPDOs for expired deadlines.
    pub fn check_deadlines(
        &mut self,
        comm: &impl CommStorage,
        node_id: NodeId,
        now_us: u64,
        out: &mut Vec<PdoNumber, N>,
    ) {
        for slot in 0..N {
            let Some(number) = comm.pdo_number(PdoDir::Rx, slot) else {
                continue;
            };
            let pdo = comm.pdo(PdoDir::Rx, slot);
            if !pdo.cob.is_enabled(node_id)
                || pdo.timer_ms == 0
                || !self.armed[slot]
                || self.expired[slot]
            {
                continue;
            }
            let deadline_us = pdo.timer_ms as u64 * 1000;
            if now_us.wrapping_sub(self.last_rx_us[slot]) > deadline_us {
                self.expired[slot] = true;
                let _ = out.push(number);
            }
        }
    }

    /// Level query: does the RPDO with the given CANopen number lack an
    /// in-deadline reception?
    pub fn deadline_expired(
        &self,
        comm: &impl CommStorage,
        node_id: NodeId,
        number: PdoNumber,
    ) -> bool {
        match comm.find_pdo_slot(PdoDir::Rx, number) {
            Some(slot) => self.deadline_expired_slot(comm, node_id, slot),
            None => false,
        }
    }

    pub(crate) fn deadline_expired_slot(
        &self,
        comm: &impl CommStorage,
        node_id: NodeId,
        slot: usize,
    ) -> bool {
        if slot >= N || comm.pdo_number(PdoDir::Rx, slot).is_none() {
            return false;
        }
        let pdo = comm.pdo(PdoDir::Rx, slot);
        pdo.cob.is_enabled(node_id) && pdo.timer_ms > 0 && (!self.armed[slot] || self.expired[slot])
    }

    /// Forget all deadline monitoring state (arm flags, expiry flags).
    pub fn reset_deadline_monitoring(&mut self) {
        self.armed = [false; N];
        self.expired = [false; N];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::datatypes::DataType;
    use crate::od::*;

    /// An empty dirty set, for TPDO tests that do not exercise the
    /// application-event trigger (sync-cyclic and event-timer paths).
    /// A dirty set naming a single OD entry.
    struct PdoTestOd {
        input1: u8,
        input2: u16,
        input_flag1: bool,
        input_flag2: bool,
        output1: u8,
        output_flag1: bool,
        output_flag2: bool,
    }

    static PDO_TEST_META: &[OdEntryMeta] = &[
        OdEntryMeta {
            index: 0x6000,
            subindex: 1,
            data_type: DataType::U8,
            access: AccessType::Ro,
            pdo_mappable: true,
            name: "input1",
            max_size: None,
        },
        OdEntryMeta {
            index: 0x6000,
            subindex: 2,
            data_type: DataType::U16,
            access: AccessType::Ro,
            pdo_mappable: true,
            name: "input2",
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
            index: 0x6001,
            subindex: 1,
            data_type: DataType::Boolean,
            access: AccessType::Ro,
            pdo_mappable: true,
            name: "input_flag1",
            max_size: None,
        },
        OdEntryMeta {
            index: 0x6001,
            subindex: 2,
            data_type: DataType::Boolean,
            access: AccessType::Ro,
            pdo_mappable: true,
            name: "input_flag2",
            max_size: None,
        },
        OdEntryMeta {
            index: 0x6201,
            subindex: 1,
            data_type: DataType::Boolean,
            access: AccessType::Rw,
            pdo_mappable: true,
            name: "output_flag1",
            max_size: None,
        },
        OdEntryMeta {
            index: 0x6201,
            subindex: 2,
            data_type: DataType::Boolean,
            access: AccessType::Rw,
            pdo_mappable: true,
            name: "output_flag2",
            max_size: None,
        },
    ];

    impl ObjectDictionary for PdoTestOd {
        type Comm = crate::comm::FixedCommStorage<0, 0, 0, 0, 0>;

        fn lookup(&self, index: u16, subindex: u8) -> Option<&'static OdEntryMeta> {
            PDO_TEST_META
                .iter()
                .find(|e| e.index == index && e.subindex == subindex)
        }
        fn read(&self, index: u16, subindex: u8, buf: &mut [u8]) -> Result<usize, OdError> {
            match (index, subindex) {
                (0x6000, 1) => {
                    buf[0] = self.input1;
                    Ok(1)
                }
                (0x6000, 2) => {
                    buf[..2].copy_from_slice(&self.input2.to_le_bytes());
                    Ok(2)
                }
                (0x6200, 1) => {
                    buf[0] = self.output1;
                    Ok(1)
                }
                (0x6001, 1) => {
                    buf[0] = u8::from(self.input_flag1);
                    Ok(1)
                }
                (0x6001, 2) => {
                    buf[0] = u8::from(self.input_flag2);
                    Ok(1)
                }
                (0x6201, 1) => {
                    buf[0] = u8::from(self.output_flag1);
                    Ok(1)
                }
                (0x6201, 2) => {
                    buf[0] = u8::from(self.output_flag2);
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
                (0x6201, 1) => {
                    self.output_flag1 = data[0] != 0;
                    Ok(())
                }
                (0x6201, 2) => {
                    self.output_flag2 = data[0] != 0;
                    Ok(())
                }
                _ => Err(OdError::ReadOnly),
            }
        }
        fn sub_count(&self, _index: u16) -> Option<u8> {
            None
        }
    }

    struct TestPdoSlot {
        number: Option<PdoNumber>,
        comm: crate::comm::PdoComm,
        mappings: Vec<PdoMapping, PDO_MAX_MAPPINGS>,
    }

    struct TestComm<const TPDO: usize, const RPDO: usize> {
        tpdo: [TestPdoSlot; TPDO],
        rpdo: [TestPdoSlot; RPDO],
    }

    impl<const TPDO: usize, const RPDO: usize> CommStorage for TestComm<TPDO, RPDO> {
        const TPDO: usize = TPDO;
        const RPDO: usize = RPDO;
        const SDO: usize = 0;
        const HB: usize = 0;

        fn defaults(_d: &'static crate::comm::CommDefaults) -> Self {
            unreachable!()
        }
        fn restore_defaults(&mut self, _d: &'static crate::comm::CommDefaults) {
            unreachable!()
        }
        fn pdo_number(&self, dir: PdoDir, slot: usize) -> Option<PdoNumber> {
            match dir {
                PdoDir::Tx => self.tpdo[slot].number,
                PdoDir::Rx => self.rpdo[slot].number,
            }
        }
        fn pdo(&self, dir: PdoDir, slot: usize) -> &crate::comm::PdoComm {
            match dir {
                PdoDir::Tx => &self.tpdo[slot].comm,
                PdoDir::Rx => &self.rpdo[slot].comm,
            }
        }
        fn pdo_mut(&mut self, dir: PdoDir, slot: usize) -> &mut crate::comm::PdoComm {
            match dir {
                PdoDir::Tx => &mut self.tpdo[slot].comm,
                PdoDir::Rx => &mut self.rpdo[slot].comm,
            }
        }
        fn mapping(&self, dir: PdoDir, slot: usize) -> crate::comm::MappingView<'_> {
            let m = match dir {
                PdoDir::Tx => &self.tpdo[slot].mappings,
                PdoDir::Rx => &self.rpdo[slot].mappings,
            };
            crate::comm::MappingView {
                entries: m.as_slice(),
                active: m.len() as u8,
                mutable: false,
            }
        }
        fn mapping_mut(&mut self, _dir: PdoDir, _slot: usize) -> Option<(&mut [PdoMapping], &mut u8)> {
            None
        }
        fn hb_consumers(&self) -> &[u32] {
            &[]
        }
        fn hb_consumers_mut(&mut self) -> &mut [u32] {
            &mut []
        }
        fn sdo_servers(&self) -> &[crate::comm::SdoServerParams] {
            &[]
        }
    }

    fn node1() -> NodeId {
        NodeId::new(1).unwrap()
    }

    fn single_tpdo_comm(
        cob_id: u32,
        transmission_type: u8,
        inhibit_time_100us: u16,
        event_timer_ms: u16,
        mappings: &[PdoMapping],
    ) -> TestComm<1, 0> {
        let mut m = Vec::new();
        for &entry in mappings {
            m.push(entry).unwrap();
        }
        TestComm {
            tpdo: [TestPdoSlot {
                number: Some(PdoNumber::of::<1>()),
                comm: crate::comm::PdoComm {
                    cob: crate::comm::CobIdSource::Absolute(cob_id),
                    transmission_type: super::TransmissionType::from_raw(transmission_type).unwrap(),
                    inhibit_100us: inhibit_time_100us,
                    timer_ms: event_timer_ms,
                    sync_start: 0,
                },
                mappings: m,
            }],
            rpdo: [],
        }
    }

    fn single_rpdo_comm(
        cob_id: u32,
        transmission_type: u8,
        deadline_ms: u16,
        mappings: &[PdoMapping],
    ) -> TestComm<0, 1> {
        let mut m = Vec::new();
        for &entry in mappings {
            m.push(entry).unwrap();
        }
        TestComm {
            tpdo: [],
            rpdo: [TestPdoSlot {
                number: Some(PdoNumber::of::<1>()),
                comm: crate::comm::PdoComm {
                    cob: crate::comm::CobIdSource::Absolute(cob_id),
                    transmission_type: super::TransmissionType::from_raw(transmission_type).unwrap(),
                    inhibit_100us: 0,
                    timer_ms: deadline_ms,
                    sync_start: 0,
                },
                mappings: m,
            }],
        }
    }

    #[test]
    fn tpdo_sync_cyclic() {
        let comm = single_tpdo_comm(
            0x181,
            1, // every SYNC
            0,
            0,
            &[
                PdoMapping {
                    index: 0x6000,
                    subindex: 1,
                    bit_length: 8,
                },
                PdoMapping {
                    index: 0x6000,
                    subindex: 2,
                    bit_length: 16,
                },
            ],
        );

        let mut engine = TpdoEngine::<1>::new();
        let od = PdoTestOd {
            input1: 0x42,
            input2: 0x1234,
            input_flag1: false,
            input_flag2: false,
            output1: 0,
            output_flag1: false,
            output_flag2: false,
        };
        let mut out = Vec::<CanFrame, 1>::new();

        engine.on_sync(&comm, node1(), &od, &mut out);
        assert_eq!(out.len(), 1);

        let frame = &out[0];
        assert_eq!(frame.raw_id(), 0x181);
        assert_eq!(frame.data(), &[0x42, 0x34, 0x12]); // u8 + u16 LE
    }

    #[test]
    fn rpdo_process() {
        let comm = single_rpdo_comm(
            0x201,
            255,
            0,
            &[PdoMapping {
                index: 0x6200,
                subindex: 1,
                bit_length: 8,
            }],
        );

        let mut engine = RpdoEngine::<1>::new();
        let mut od = PdoTestOd {
            input1: 0,
            input2: 0,
            input_flag1: false,
            input_flag2: false,
            output1: 0,
            output_flag1: false,
            output_flag2: false,
        };
        let mut events: Deque<OdEvent, 16> = Deque::new();

        let frame = CanFrame::new(0x201, &[0xFF]).unwrap();
        assert!(engine.process(&comm, node1(), &frame, &mut od, &mut events, 0));
        assert_eq!(od.output1, 0xFF);

        // Should have generated an RPDO event
        let evt = events.pop_front().unwrap();
        assert_eq!(evt.index, 0x6200);
        assert_eq!(evt.subindex, 1);
        assert_eq!(evt.source, OdEventSource::Rpdo);

        // Non-matching frame
        let frame2 = CanFrame::new(0x301, &[0x00]).unwrap();
        assert!(!engine.process(&comm, node1(), &frame2, &mut od, &mut events, 0));
        assert_eq!(od.output1, 0xFF); // unchanged
    }

    #[test]
    fn tpdo_packs_boolean_mappings_as_bits() {
        let comm = single_tpdo_comm(
            0x181,
            1,
            0,
            0,
            &[
                PdoMapping {
                    index: 0x6001,
                    subindex: 1,
                    bit_length: 1,
                },
                PdoMapping {
                    index: 0x6001,
                    subindex: 2,
                    bit_length: 1,
                },
                PdoMapping {
                    index: 0x6000,
                    subindex: 1,
                    bit_length: 8,
                },
            ],
        );

        let mut engine = TpdoEngine::<1>::new();
        let od = PdoTestOd {
            input1: 0b1010_1100,
            input2: 0,
            input_flag1: true,
            input_flag2: false,
            output1: 0,
            output_flag1: false,
            output_flag2: false,
        };
        let mut out = Vec::<CanFrame, 1>::new();

        engine.on_sync(&comm, node1(), &od, &mut out);

        assert_eq!(out[0].data(), &[0b1011_0001, 0b0000_0010]);
    }

    #[test]
    fn rpdo_unpacks_boolean_mappings_from_bits() {
        let comm = single_rpdo_comm(
            0x201,
            255,
            0,
            &[
                PdoMapping {
                    index: 0x6201,
                    subindex: 1,
                    bit_length: 1,
                },
                PdoMapping {
                    index: 0x6201,
                    subindex: 2,
                    bit_length: 1,
                },
                PdoMapping {
                    index: 0x6200,
                    subindex: 1,
                    bit_length: 8,
                },
            ],
        );

        let mut engine = RpdoEngine::<1>::new();
        let mut od = PdoTestOd {
            input1: 0,
            input2: 0,
            input_flag1: false,
            input_flag2: false,
            output1: 0,
            output_flag1: false,
            output_flag2: false,
        };
        let mut events: Deque<OdEvent, 16> = Deque::new();
        let frame = CanFrame::new(0x201, &[0b1110_0101, 0b0000_0010]).unwrap();

        assert!(engine.process(&comm, node1(), &frame, &mut od, &mut events, 0));

        assert!(od.output_flag1);
        assert!(!od.output_flag2);
        assert_eq!(od.output1, 0b1011_1001);
    }

    #[test]
    fn tpdo_dummy_mapping_pads_with_zero_bits() {
        let comm = single_tpdo_comm(
            0x181,
            1,
            0,
            0,
            &[
                PdoMapping {
                    index: 0x6001,
                    subindex: 1,
                    bit_length: 1,
                },
                PdoMapping {
                    index: 0x0001,
                    subindex: 0,
                    bit_length: 7,
                },
                PdoMapping {
                    index: 0x6000,
                    subindex: 1,
                    bit_length: 8,
                },
            ],
        );

        let mut engine = TpdoEngine::<1>::new();
        let od = PdoTestOd {
            input1: 0xA5,
            input2: 0,
            input_flag1: true,
            input_flag2: false,
            output1: 0,
            output_flag1: false,
            output_flag2: false,
        };
        let mut out = Vec::<CanFrame, 1>::new();

        engine.on_sync(&comm, node1(), &od, &mut out);

        assert_eq!(out[0].data(), &[0x01, 0xA5]);
    }

    #[test]
    fn rpdo_dummy_mapping_skips_padding_bits() {
        let comm = single_rpdo_comm(
            0x201,
            255,
            0,
            &[
                PdoMapping {
                    index: 0x6201,
                    subindex: 1,
                    bit_length: 1,
                },
                PdoMapping {
                    index: 0x0001,
                    subindex: 0,
                    bit_length: 7,
                },
                PdoMapping {
                    index: 0x6200,
                    subindex: 1,
                    bit_length: 8,
                },
            ],
        );

        let mut engine = RpdoEngine::<1>::new();
        let mut od = PdoTestOd {
            input1: 0,
            input2: 0,
            input_flag1: false,
            input_flag2: false,
            output1: 0,
            output_flag1: false,
            output_flag2: false,
        };
        let mut events: Deque<OdEvent, 16> = Deque::new();
        let frame = CanFrame::new(0x201, &[0x01, 0xA5]).unwrap();

        assert!(engine.process(&comm, node1(), &frame, &mut od, &mut events, 0));

        assert!(od.output_flag1);
        assert_eq!(od.output1, 0xA5);
        assert_eq!(events.len(), 2);
    }

    fn deadline_test_comm(deadline_ms: u16) -> TestComm<0, 1> {
        single_rpdo_comm(
            0x201,
            255,
            deadline_ms,
            &[PdoMapping {
                index: 0x6200,
                subindex: 1,
                bit_length: 8,
            }],
        )
    }

    fn deadline_test_od() -> PdoTestOd {
        PdoTestOd {
            input1: 0,
            input2: 0,
            input_flag1: false,
            input_flag2: false,
            output1: 0,
            output_flag1: false,
            output_flag2: false,
        }
    }

    fn two_entry_rpdo_comm(transmission_type: u8, deadline_ms: u16) -> TestComm<0, 1> {
        single_rpdo_comm(
            0x201,
            transmission_type,
            deadline_ms,
            &[
                PdoMapping {
                    index: 0x6200,
                    subindex: 1,
                    bit_length: 8,
                },
                PdoMapping {
                    index: 0x6201,
                    subindex: 1,
                    bit_length: 8,
                },
            ],
        )
    }

    #[test]
    fn short_rpdo_changes_nothing_and_does_not_refresh_deadline() {
        let comm = two_entry_rpdo_comm(EVENT_DRIVEN, 100);
        let mut engine = RpdoEngine::<1>::new();
        let mut od = deadline_test_od();
        let mut events: Deque<OdEvent, 16> = Deque::new();

        let valid = CanFrame::new(0x201, &[0x11, 1]).unwrap();
        assert!(engine.process(&comm, node1(), &valid, &mut od, &mut events, 0));
        assert_eq!(od.output1, 0x11);
        assert!(od.output_flag1);
        events.clear();

        let mut expired = Vec::<PdoNumber, 1>::new();
        engine.check_deadlines(&comm, node1(), 100_001, &mut expired);
        assert!(engine.deadline_expired(&comm, node1(), PdoNumber::of::<1>()));

        // The frame matches the RPDO COB-ID and is consumed, but is not a
        // complete two-byte process image.
        let short = CanFrame::new(0x201, &[0x22]).unwrap();
        assert!(engine.process(&comm, node1(), &short, &mut od, &mut events, 200_000));

        assert_eq!(od.output1, 0x11);
        assert!(od.output_flag1);
        assert!(events.is_empty());
        assert!(engine.deadline_expired(&comm, node1(), PdoNumber::of::<1>()));
        assert_eq!(engine.length_errors(), 1);
    }

    #[test]
    fn long_rpdo_is_processed_using_the_leading_bytes() {
        let comm = two_entry_rpdo_comm(EVENT_DRIVEN, 100);
        let mut engine = RpdoEngine::<1>::new();
        let mut od = deadline_test_od();
        let mut events: Deque<OdEvent, 16> = Deque::new();
        // Mapping is two bytes; masters may pad PDOs to eight.
        let long = CanFrame::new(0x201, &[0x33, 0, 0x44, 0, 0, 0, 0, 0]).unwrap();
        assert!(engine.process(&comm, node1(), &long, &mut od, &mut events, 0));
        assert_eq!(od.output1, 0x33);
        assert!(!od.output_flag1);
        assert_eq!(events.len(), 2);
        assert_eq!(engine.length_errors(), 0);
    }

    #[test]
    fn structurally_valid_rpdo_continues_after_one_od_write_is_rejected() {
        let comm = single_rpdo_comm(
            0x201,
            EVENT_DRIVEN,
            100,
            &[
                PdoMapping {
                    // PdoTestOd rejects writes to this read-only input.
                    index: 0x6000,
                    subindex: 1,
                    bit_length: 8,
                },
                PdoMapping {
                    index: 0x6200,
                    subindex: 1,
                    bit_length: 8,
                },
            ],
        );
        let mut engine = RpdoEngine::<1>::new();
        let mut od = deadline_test_od();
        let mut events: Deque<OdEvent, 16> = Deque::new();

        let frame = CanFrame::new(0x201, &[0xAA, 0x55]).unwrap();
        assert!(engine.process(&comm, node1(), &frame, &mut od, &mut events, 10_000));

        assert_eq!(od.input1, 0);
        assert_eq!(od.output1, 0x55);
        assert_eq!(events.len(), 1);
        let event = events.pop_front().unwrap();
        assert_eq!((event.index, event.subindex), (0x6200, 1));
        assert!(!engine.deadline_expired(&comm, node1(), PdoNumber::of::<1>()));
    }

    #[test]
    fn pdo_number_bounds_and_offset() {
        assert!(PdoNumber::new(0).is_none());
        assert!(PdoNumber::new(513).is_none());
        assert_eq!(PdoNumber::new(1).unwrap().raw(), 1);
        assert_eq!(PdoNumber::of::<512>().od_offset(), 511);
        assert_eq!(PdoNumber::try_from(79u16).unwrap(), PdoNumber::of::<79>());
        assert_eq!(u16::from(PdoNumber::of::<79>()), 79);
    }

    #[test]
    fn sparse_rpdo_addressed_by_number_not_slot() {
        // Slot 0 = RPDO1, slot 1 = RPDO79 (sparse). Number-based lookups must
        // hit the right slot; undeclared numbers answer None.
        let comm = TestComm {
            tpdo: [],
            rpdo: [
                TestPdoSlot {
                    number: Some(PdoNumber::of::<1>()),
                    comm: crate::comm::PdoComm {
                        cob: crate::comm::CobIdSource::Absolute(0x201),
                        transmission_type: super::TransmissionType::EventDriven,
                        inhibit_100us: 0,
                        timer_ms: 0,
                        sync_start: 0,
                    },
                    mappings: Vec::new(),
                },
                TestPdoSlot {
                    number: Some(PdoNumber::of::<79>()),
                    comm: crate::comm::PdoComm {
                        cob: crate::comm::CobIdSource::Absolute(0x351),
                        transmission_type: super::TransmissionType::EventDriven,
                        inhibit_100us: 0,
                        timer_ms: 100,
                        sync_start: 0,
                    },
                    mappings: Vec::new(),
                },
            ],
        };
        let engine = RpdoEngine::<2>::new();

        assert_eq!(comm.find_pdo_slot(PdoDir::Rx, PdoNumber::of::<1>()), Some(0));
        assert_eq!(comm.find_pdo_slot(PdoDir::Rx, PdoNumber::of::<79>()), Some(1));
        assert_eq!(comm.find_pdo_slot(PdoDir::Rx, PdoNumber::of::<2>()), None);

        // RPDO79 is monitored and unarmed -> flag up; RPDO1 unmonitored.
        assert!(engine.deadline_expired(&comm, node1(), PdoNumber::of::<79>()));
        assert!(!engine.deadline_expired(&comm, node1(), PdoNumber::of::<1>()));
    }

    #[test]
    fn placeholder_slots_not_addressable_by_number() {
        // Hand-built capacity array: one real RPDO + one None placeholder slot.
        let comm = TestComm {
            tpdo: [],
            rpdo: [
                TestPdoSlot {
                    number: Some(PdoNumber::of::<1>()),
                    comm: crate::comm::PdoComm {
                        cob: crate::comm::CobIdSource::Absolute(0x201),
                        transmission_type: super::TransmissionType::EventDriven,
                        inhibit_100us: 0,
                        timer_ms: 0,
                        sync_start: 0,
                    },
                    mappings: Vec::new(),
                },
                TestPdoSlot {
                    number: None,
                    comm: crate::comm::PdoComm::DISABLED,
                    mappings: Vec::new(),
                },
            ],
        };
        let engine = RpdoEngine::<2>::new();
        assert!(comm.find_pdo_slot(PdoDir::Rx, PdoNumber::of::<1>()).is_some());
        assert!(comm.find_pdo_slot(PdoDir::Rx, PdoNumber::of::<2>()).is_none());
        assert!(!engine.deadline_expired(&comm, node1(), PdoNumber::of::<2>()));
    }

    #[test]
    fn rpdo_deadline_not_armed_before_first_reception() {
        let comm = deadline_test_comm(100);
        let mut engine = RpdoEngine::<1>::new();
        let mut expired = Vec::<PdoNumber, 1>::new();

        assert!(engine.deadline_expired(&comm, node1(), PdoNumber::of::<1>()));
        engine.check_deadlines(&comm, node1(), 10_000_000, &mut expired);
        assert!(expired.is_empty());
        assert!(engine.deadline_expired(&comm, node1(), PdoNumber::of::<1>()));
    }

    #[test]
    fn rpdo_deadline_edge_triggers_once_and_rearms_on_reception() {
        let comm = deadline_test_comm(100);
        let mut engine = RpdoEngine::<1>::new();
        let mut od = deadline_test_od();
        let mut events: Deque<OdEvent, 16> = Deque::new();
        let frame = CanFrame::new(0x201, &[0x11]).unwrap();

        // First reception at t=0 arms monitoring.
        assert!(engine.process(&comm, node1(), &frame, &mut od, &mut events, 0));

        // Exactly at the deadline: not expired (strictly greater than).
        let mut expired = Vec::<PdoNumber, 1>::new();
        engine.check_deadlines(&comm, node1(), 100_000, &mut expired);
        assert!(expired.is_empty());

        // Past the deadline: fires once...
        engine.check_deadlines(&comm, node1(), 100_001, &mut expired);
        assert_eq!(expired.as_slice(), &[PdoNumber::of::<1>()]);
        assert!(engine.deadline_expired(&comm, node1(), PdoNumber::of::<1>()));

        // ...and only once per silence period (edge-triggered).
        expired.clear();
        engine.check_deadlines(&comm, node1(), 200_000, &mut expired);
        assert!(expired.is_empty());
        assert!(engine.deadline_expired(&comm, node1(), PdoNumber::of::<1>()));

        // OD keeps the last received value throughout the timeout.
        assert_eq!(od.output1, 0x11);

        // Reception clears the flag and re-arms monitoring.
        assert!(engine.process(&comm, node1(), &frame, &mut od, &mut events, 300_000));
        assert!(!engine.deadline_expired(&comm, node1(), PdoNumber::of::<1>()));
        engine.check_deadlines(&comm, node1(), 350_000, &mut expired);
        assert!(expired.is_empty());

        // A second silence period fires again.
        engine.check_deadlines(&comm, node1(), 400_001, &mut expired);
        assert_eq!(expired.as_slice(), &[PdoNumber::of::<1>()]);
    }

    #[test]
    fn rpdo_deadline_disabled_when_timer_zero() {
        let comm = deadline_test_comm(0);
        let mut engine = RpdoEngine::<1>::new();
        let mut od = deadline_test_od();
        let mut events: Deque<OdEvent, 16> = Deque::new();
        let frame = CanFrame::new(0x201, &[0x22]).unwrap();

        assert!(engine.process(&comm, node1(), &frame, &mut od, &mut events, 0));
        let mut expired = Vec::<PdoNumber, 1>::new();
        engine.check_deadlines(&comm, node1(), 10_000_000, &mut expired);
        assert!(expired.is_empty());
        assert!(!engine.deadline_expired(&comm, node1(), PdoNumber::of::<1>()));
    }

    #[test]
    fn rpdo_deadline_reset_disarms_monitoring() {
        let comm = deadline_test_comm(100);
        let mut engine = RpdoEngine::<1>::new();
        let mut od = deadline_test_od();
        let mut events: Deque<OdEvent, 16> = Deque::new();
        let frame = CanFrame::new(0x201, &[0x33]).unwrap();

        assert!(engine.process(&comm, node1(), &frame, &mut od, &mut events, 0));
        let mut expired = Vec::<PdoNumber, 1>::new();
        engine.check_deadlines(&comm, node1(), 200_000, &mut expired);
        assert!(engine.deadline_expired(&comm, node1(), PdoNumber::of::<1>()));

        engine.reset_deadline_monitoring();
        assert!(engine.deadline_expired(&comm, node1(), PdoNumber::of::<1>()));
        expired.clear();
        engine.check_deadlines(&comm, node1(), 10_000_000, &mut expired);
        assert!(expired.is_empty());
    }

    #[test]
    fn tpdo_event_timer() {
        let mut comm = single_tpdo_comm(
            0x181,
            255, // event-driven
            0,
            100, // every 100ms
            &[PdoMapping {
                index: 0x6000,
                subindex: 1,
                bit_length: 8,
            }],
        );

        let mut engine = TpdoEngine::<1>::new();
        let od = PdoTestOd {
            input1: 0x99,
            input2: 0,
            input_flag1: false,
            input_flag2: false,
            output1: 0,
            output_flag1: false,
            output_flag2: false,
        };

        // The first poll starts the timer at the current clock epoch.
        let mut out = Vec::<CanFrame, 1>::new();
        engine.poll(&comm, node1(), &od, 5_000_000, &mut out);
        assert_eq!(out.len(), 0);

        // At t=100ms - first send
        engine.poll(&comm, node1(), &od, 5_100_000, &mut out);
        assert_eq!(out.len(), 1);

        // 150ms later - too early
        out.clear();
        engine.poll(&comm, node1(), &od, 5_150_000, &mut out);
        assert_eq!(out.len(), 0);

        // 200ms - due again
        out.clear();
        engine.poll(&comm, node1(), &od, 5_200_000, &mut out);
        assert_eq!(out.len(), 1);

        comm.tpdo[0].comm.cob = crate::comm::CobIdSource::Absolute(0);
        out.clear();
        engine.poll(&comm, node1(), &od, 5_300_000, &mut out);
        assert!(out.is_empty(), "PDO must never emit on the NMT COB-ID");
    }

    // ---- SYNC: synchronous RPDO buffering, synchronous acyclic TPDOs ----

    fn zeroed_od() -> PdoTestOd {
        PdoTestOd {
            input1: 0,
            input2: 0,
            input_flag1: false,
            input_flag2: false,
            output1: 0,
            output_flag1: false,
            output_flag2: false,
        }
    }

    /// One RPDO on 0x201 mapping 0x6200:1 (u8), with the given transmission
    /// type and deadline.
    fn rpdo_on_output1_comm(transmission_type: u8, deadline_ms: u16) -> TestComm<0, 1> {
        single_rpdo_comm(
            0x201,
            transmission_type,
            deadline_ms,
            &[PdoMapping {
                index: 0x6200,
                subindex: 1,
                bit_length: 8,
            }],
        )
    }

    #[test]
    fn rpdo_synchronous_defers_od_write_until_sync() {
        let comm = rpdo_on_output1_comm(SYNC_CYCLIC_1, 0);
        let mut engine = RpdoEngine::<1>::new();
        let mut od = zeroed_od();
        let mut events: Deque<OdEvent, 16> = Deque::new();

        let frame = CanFrame::new(0x201, &[0xFF]).unwrap();
        assert!(engine.process(&comm, node1(), &frame, &mut od, &mut events, 0));
        assert_eq!(od.output1, 0);
        assert!(events.is_empty());
        assert!(engine.has_pending(&comm, PdoNumber::of::<1>()));

        assert_eq!(engine.on_sync(&comm, &mut od, &mut events), 0);
        assert_eq!(od.output1, 0xFF);
        assert_eq!(events.pop_front().unwrap().index, 0x6200);
        assert!(!engine.has_pending(&comm, PdoNumber::of::<1>()));

        // A second SYNC with nothing buffered is a no-op.
        od.output1 = 0x11;
        engine.on_sync(&comm, &mut od, &mut events);
        assert_eq!(od.output1, 0x11);
        assert!(events.is_empty());
    }

    #[test]
    fn rpdo_synchronous_keeps_only_the_latest_frame() {
        let comm = rpdo_on_output1_comm(SYNC_ACYCLIC, 0);
        let mut engine = RpdoEngine::<1>::new();
        let mut od = zeroed_od();
        let mut events: Deque<OdEvent, 16> = Deque::new();

        for value in [0x11u8, 0x22, 0x33] {
            let frame = CanFrame::new(0x201, &[value]).unwrap();
            assert!(engine.process(&comm, node1(), &frame, &mut od, &mut events, 0));
        }
        engine.on_sync(&comm, &mut od, &mut events);

        assert_eq!(od.output1, 0x33);
        assert_eq!(events.len(), 1);
    }

    #[test]
    fn malformed_synchronous_rpdo_does_not_replace_pending_or_refresh_deadline() {
        let comm = two_entry_rpdo_comm(SYNC_CYCLIC_1, 100);
        let mut engine = RpdoEngine::<1>::new();
        let mut od = zeroed_od();
        let mut events: Deque<OdEvent, 16> = Deque::new();

        let valid = CanFrame::new(0x201, &[0x11, 1]).unwrap();
        assert!(engine.process(&comm, node1(), &valid, &mut od, &mut events, 0));
        let short = CanFrame::new(0x201, &[0x22]).unwrap();
        assert!(engine.process(&comm, node1(), &short, &mut od, &mut events, 50_000));

        assert!(engine.has_pending(&comm, PdoNumber::of::<1>()));
        engine.on_sync(&comm, &mut od, &mut events);
        assert_eq!(od.output1, 0x11);
        assert!(od.output_flag1);
        assert_eq!(events.len(), 2);

        let mut expired = Vec::<PdoNumber, 1>::new();
        engine.check_deadlines(&comm, node1(), 100_001, &mut expired);
        assert_eq!(expired.as_slice(), &[PdoNumber::of::<1>()]);
    }

    #[test]
    fn rpdo_event_driven_still_commits_immediately() {
        let comm = rpdo_on_output1_comm(EVENT_DRIVEN, 0);
        let mut engine = RpdoEngine::<1>::new();
        let mut od = zeroed_od();
        let mut events: Deque<OdEvent, 16> = Deque::new();

        let frame = CanFrame::new(0x201, &[0xAB]).unwrap();
        assert!(engine.process(&comm, node1(), &frame, &mut od, &mut events, 0));
        assert_eq!(od.output1, 0xAB);
        assert!(!engine.has_pending(&comm, PdoNumber::of::<1>()));
        assert_eq!(events.len(), 1);
    }

    #[test]
    fn rpdo_discard_pending_drops_uncommitted_data() {
        let comm = rpdo_on_output1_comm(SYNC_CYCLIC_1, 0);
        let mut engine = RpdoEngine::<1>::new();
        let mut od = zeroed_od();
        let mut events: Deque<OdEvent, 16> = Deque::new();

        let frame = CanFrame::new(0x201, &[0xFF]).unwrap();
        engine.process(&comm, node1(), &frame, &mut od, &mut events, 0);
        engine.discard_pending();

        engine.on_sync(&comm, &mut od, &mut events);
        assert_eq!(od.output1, 0);
        assert!(events.is_empty());
    }

    #[test]
    fn rpdo_deadline_is_stamped_at_reception_not_at_sync() {
        let comm = rpdo_on_output1_comm(SYNC_CYCLIC_1, 100);
        let mut engine = RpdoEngine::<1>::new();
        let mut od = zeroed_od();
        let mut events: Deque<OdEvent, 16> = Deque::new();

        let frame = CanFrame::new(0x201, &[0x01]).unwrap();
        engine.process(&comm, node1(), &frame, &mut od, &mut events, 1_000_000);

        let mut expired = Vec::<PdoNumber, 1>::new();
        engine.check_deadlines(&comm, node1(), 1_050_000, &mut expired);
        assert!(expired.is_empty());
        assert!(!engine.deadline_expired(&comm, node1(), PdoNumber::of::<1>()));

        engine.check_deadlines(&comm, node1(), 1_200_000, &mut expired);
        assert_eq!(expired.as_slice(), &[PdoNumber::of::<1>()]);
    }

    #[test]
    fn tpdo_sync_acyclic_fires_only_after_an_application_event() {
        let comm = single_tpdo_comm(
            0x181,
            SYNC_ACYCLIC,
            0,
            0,
            &[PdoMapping {
                index: 0x6000,
                subindex: 1,
                bit_length: 8,
            }],
        );
        let mut engine = TpdoEngine::<1>::new();
        let mut od = zeroed_od();
        od.input1 = 0x42;

        let mut out = Vec::<CanFrame, 1>::new();
        engine.on_sync(&comm, node1(), &od, &mut out);
        assert!(out.is_empty());

        engine.notify_changed(&comm, node1(), 0x6000, 2);
        engine.on_sync(&comm, node1(), &od, &mut out);
        assert!(out.is_empty());

        engine.notify_changed(&comm, node1(), 0x6000, 1);
        engine.on_sync(&comm, node1(), &od, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].raw_id(), 0x181);
        assert_eq!(out[0].data(), &[0x42]);

        out.clear();
        engine.on_sync(&comm, node1(), &od, &mut out);
        assert!(out.is_empty(), "type 0 repeated without a new event");
    }

    #[test]
    fn tpdo_sync_acyclic_trigger_survives_cycles_without_a_sync() {
        let comm = single_tpdo_comm(
            0x181,
            SYNC_ACYCLIC,
            0,
            0,
            &[PdoMapping {
                index: 0x6000,
                subindex: 1,
                bit_length: 8,
            }],
        );
        let mut engine = TpdoEngine::<1>::new();
        let mut od = zeroed_od();
        od.input1 = 0x42;

        engine.notify_changed(&comm, node1(), 0x6000, 1);

        let mut out = Vec::<CanFrame, 1>::new();
        engine.poll(&comm, node1(), &od, 100, &mut out);
        engine.poll(&comm, node1(), &od, 200, &mut out);
        assert!(out.is_empty());

        engine.on_sync(&comm, node1(), &od, &mut out);
        assert_eq!(out.len(), 1, "trigger lost between pulses");
        assert_eq!(out[0].data(), &[0x42]);
    }

    #[test]
    fn tpdo_discard_sync_events_drops_latched_triggers() {
        let comm = single_tpdo_comm(
            0x181,
            SYNC_ACYCLIC,
            0,
            0,
            &[PdoMapping {
                index: 0x6000,
                subindex: 1,
                bit_length: 8,
            }],
        );
        let mut engine = TpdoEngine::<1>::new();
        let od = zeroed_od();

        engine.notify_changed(&comm, node1(), 0x6000, 1);
        engine.discard_sync_events();

        let mut out = Vec::<CanFrame, 1>::new();
        engine.on_sync(&comm, node1(), &od, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn tpdo_reset_communication_state_restarts_the_cyclic_divisor() {
        let comm = single_tpdo_comm(
            0x181,
            2,
            0,
            0,
            &[PdoMapping {
                index: 0x6000,
                subindex: 1,
                bit_length: 8,
            }],
        );
        let mut engine = TpdoEngine::<1>::new();
        let od = zeroed_od();
        let mut out = Vec::<CanFrame, 1>::new();

        engine.on_sync(&comm, node1(), &od, &mut out);
        assert!(out.is_empty());

        engine.reset_communication_state();

        engine.on_sync(&comm, node1(), &od, &mut out);
        assert!(out.is_empty());
        engine.on_sync(&comm, node1(), &od, &mut out);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn tpdo_reset_communication_state_drops_an_inhibited_async_event() {
        let comm = single_tpdo_comm(
            0x181,
            255,
            500, // 50 ms
            0,
            &[PdoMapping {
                index: 0x6000,
                subindex: 1,
                bit_length: 8,
            }],
        );
        let mut engine = TpdoEngine::<1>::new();
        let od = zeroed_od();
        let mut out = Vec::<CanFrame, 1>::new();

        engine.notify_changed(&comm, node1(), 0x6000, 1);
        engine.poll(&comm, node1(), &od, 100_000, &mut out);
        assert_eq!(out.len(), 1);
        out.clear();

        engine.notify_changed(&comm, node1(), 0x6000, 1);
        engine.poll(&comm, node1(), &od, 110_000, &mut out);
        assert!(out.is_empty());

        engine.reset_communication_state();

        engine.poll(&comm, node1(), &od, 400_000, &mut out);
        assert!(
            out.is_empty(),
            "pre-reset asynchronous event transmitted after reset: {out:?}"
        );
    }
}
