//! Stack-owned communication configuration storage (RFC §6.3).
//!
//! `Node` owns all communication objects (`0x1001`, `0x1005`–`0x1007`, `0x1014`–`0x1019`,
//! `0x1021`–`0x1022`, `0x1200`–`0x127F`, `0x1400`–`0x1BFF`). Application ODs hold only
//! application objects and expose their initial communication configuration via
//! [`ObjectDictionary::COMM_DEFAULTS`](crate::od::ObjectDictionary::COMM_DEFAULTS).

use crate::cobid::NodeId;
use crate::lss::LssIdentity;
use crate::od::AccessType;
use crate::pdo::{PdoMapping, PdoNumber, TransmissionType};

/// Default mapping capacity for newly declared mutable PDOs (RFC §6.3).
/// Covers any byte-granular mapping of a 64-bit classic CAN PDO.
pub const DEFAULT_MUTABLE_PDO_MAPPINGS: usize = 8;

/// PDO direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum PdoDir {
    Tx,
    Rx,
}

/// COB-ID provenance (RFC §6.3): distinguishes node-relative COB-IDs (which move
/// when LSS changes the node ID at `ResetCommunication`) from fixed absolute IDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum CobIdSource {
    /// Base 11-bit ID added to `node_id.raw()`, plus upper flag bits (bit 31 = invalid/disabled,
    /// bit 30 = no-RTR, bit 29 = 29-bit frame).
    NodeRelative { base: u16, flags: u32 },
    /// Full 32-bit raw COB-ID value (bits 0..11 = 11-bit ID, upper bits = flags).
    Absolute(u32),
}

impl CobIdSource {
    /// Disabled placeholder COB-ID (bit 31 set, ID 0).
    pub const DISABLED: Self = Self::Absolute(0x8000_0000);

    /// Resolve to the full 32-bit wire COB-ID value for `node_id`.
    #[inline]
    pub const fn resolve(self, node_id: NodeId) -> u32 {
        match self {
            Self::NodeRelative { base, flags } => {
                let id = (base as u32) + (node_id.raw() as u32);
                (id & 0x7FF) | (flags & 0xE000_0000)
            }
            Self::Absolute(raw) => raw,
        }
    }

    /// Resolve the 11-bit CAN ID for `node_id`.
    #[inline]
    pub const fn cob_id(self, node_id: NodeId) -> u16 {
        (self.resolve(node_id) & 0x7FF) as u16
    }

    /// True if valid (bit 31 clear) and the resolved 11-bit ID is non-zero.
    #[inline]
    pub const fn is_enabled(self, node_id: NodeId) -> bool {
        let raw = self.resolve(node_id);
        (raw & 0x8000_0000) == 0 && (raw & 0x7FF) != 0
    }

    /// Apply a raw 32-bit wire write (from SDO or `write_local`).
    /// If `self` is `NodeRelative` and only the upper flag bits changed (keeping the
    /// resolved 11-bit ID identical), provenance stays `NodeRelative`. Otherwise it
    /// becomes `Absolute(raw)`.
    #[inline]
    pub const fn with_raw_write(self, raw: u32, node_id: NodeId) -> Self {
        match self {
            Self::NodeRelative { base, .. }
                if ((base as u32 + node_id.raw() as u32) & 0x7FF) == (raw & 0x7FF) =>
            {
                Self::NodeRelative {
                    base,
                    flags: raw & 0xE000_0000,
                }
            }
            _ => Self::Absolute(raw),
        }
    }
}

/// Runtime communication parameters for one TPDO or RPDO.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PdoComm {
    pub cob: CobIdSource,
    pub transmission_type: TransmissionType,
    /// Inhibit time in 100µs units (TPDO sub 3; unused for RPDO).
    pub inhibit_100us: u16,
    /// Event timer in ms (TPDO sub 5) or reception deadline in ms (RPDO sub 5).
    pub timer_ms: u16,
    /// SYNC start value (TPDO sub 6; unused for RPDO).
    pub sync_start: u8,
}

impl PdoComm {
    /// Disabled placeholder comm parameters.
    pub const DISABLED: Self = Self {
        cob: CobIdSource::DISABLED,
        transmission_type: TransmissionType::EventDriven,
        inhibit_100us: 0,
        timer_ms: 0,
        sync_start: 0,
    };
}

/// Borrowed view of one PDO's mapping table.
#[derive(Clone, Copy, Debug)]
pub struct MappingView<'a> {
    /// Full mapping capacity, including inactive entries beyond `active`.
    pub entries: &'a [PdoMapping],
    /// Number of active mapping entries (`sub0`).
    pub active: u8,
    /// Whether the mapping record accepts writes (`sub0` and entries).
    pub mutable: bool,
}

impl<'a> MappingView<'a> {
    /// Active mapping prefix (`entries[..active]`).
    #[inline]
    pub fn active_entries(&self) -> &'a [PdoMapping] {
        let len = (self.active as usize).min(self.entries.len());
        &self.entries[..len]
    }
}

/// Whether a PDO's mapping table is immutable (stored in flash) or mutable (RAM table
/// with a fixed per-PDO capacity).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MappingKindDefault {
    Immutable,
    Mutable { max: u8 },
}

/// Static default description of one PDO, stored in `OD::COMM_DEFAULTS` (flash).
#[derive(Clone, Copy, Debug)]
pub struct PdoDefault {
    pub number: PdoNumber,
    pub comm: PdoComm,
    pub mapping: &'static [PdoMapping],
    pub kind: MappingKindDefault,
}

/// Static parameters of one additional SDO server (`0x1201`–`0x127F`), stored in flash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SdoServerParams {
    /// 1-based CANopen server number (2..=128), mapping to OD `0x1200 + number - 1`.
    pub number: u16,
    /// Client→server COB-ID (sub 1).
    pub cob_rx: CobIdSource,
    /// Server→client COB-ID (sub 2).
    pub cob_tx: CobIdSource,
}

/// Presence and PDO-mappability of `0x1001` (Error Register).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ErrorRegisterDefault {
    pub pdo_mappable: bool,
}

/// Presence and initial values of `0x1018` (Identity Object).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdentityDefault {
    /// Highest subindex supported (`1..=4`). Subindices above this return SubindexNotExist.
    pub max_sub: u8,
    /// Bitmask of declared subindices `1..=4` (bit `sub - 1` set if `sub` is declared).
    pub present_mask: u8,
    pub identity: LssIdentity,
}

impl IdentityDefault {
    /// True if `sub` (`1..=4`) is declared in this identity record.
    #[inline]
    pub const fn has_sub(self, sub: u8) -> bool {
        sub >= 1 && sub <= 4 && sub <= self.max_sub && (self.present_mask & (1u8 << (sub - 1))) != 0
    }
}

/// Initial communication configuration for a device, emitted as a `const` in flash
/// by `object_dictionary!` / `object_dictionary_from_eds!` (or written by hand for
/// custom `ObjectDictionary` impls).
///
/// Presence is explicit: optional stack objects set to `None` are absent on the wire
/// (SDO returns `ObjectDoesNotExist`) and omitted from EDS export.
#[derive(Clone, Copy, Debug)]
pub struct CommDefaults {
    /// `0x1001` Error Register (value lives in `EmcyProducer`).
    pub error_register: Option<ErrorRegisterDefault>,
    /// `0x1005` COB-ID SYNC message (default value, wire access).
    pub sync_cob_id: Option<(u32, AccessType)>,
    /// `0x1006` Communication cycle period in µs.
    pub sync_period_us: Option<(u32, AccessType)>,
    /// `0x1007` Synchronous window length in µs.
    pub sync_window_us: Option<(u32, AccessType)>,
    /// `0x1019` Synchronous counter overflow value.
    pub sync_counter_overflow: Option<(u8, AccessType)>,
    /// `0x1014` COB-ID EMCY (node-relative by default: `0x80 + node_id`).
    pub emcy_cob_id: Option<(CobIdSource, AccessType)>,
    /// `0x1015` Inhibit time EMCY (in 100µs units).
    pub emcy_inhibit_100us: Option<(u16, AccessType)>,
    /// `0x1017` Producer heartbeat time in ms.
    pub hb_producer: Option<(u16, AccessType)>,
    /// `0x1016` Consumer heartbeat time uniform access type (present iff `Some`).
    pub hb_consumer_access: Option<AccessType>,
    /// Optional per-subindex presence & access for record-declared `0x1016` (1-based: index `sub - 1`).
    /// When `Some`, overrides `hb_consumer_access` so sparse subindices and per-slot `ro`/`rw` are preserved.
    pub hb_consumer_slot_access: Option<&'static [Option<AccessType>]>,
    /// `0x1018` Identity object presence and defaults.
    pub identity: Option<IdentityDefault>,
    /// `0x1021` / `0x1022` Store EDS / Store Format presence.
    pub has_store_eds: bool,
    /// `0x1200` Default SDO server parameter record presence (explicitly declared).
    pub has_default_sdo: bool,
    /// TPDO initial configurations (in dense slot order).
    pub tpdos: &'static [PdoDefault],
    /// RPDO initial configurations (in dense slot order).
    pub rpdos: &'static [PdoDefault],
    /// `0x1016` Consumer heartbeat default raw entries.
    pub hb_consumers: &'static [u32],
    /// `0x1201+` Additional SDO server parameters (const in flash).
    pub sdo_servers: &'static [SdoServerParams],
}

impl CommDefaults {
    /// Empty defaults: no optional stack objects declared.
    pub const EMPTY: Self = Self {
        error_register: None,
        sync_cob_id: None,
        sync_period_us: None,
        sync_window_us: None,
        sync_counter_overflow: None,
        emcy_cob_id: None,
        emcy_inhibit_100us: None,
        hb_producer: None,
        hb_consumer_access: None,
        hb_consumer_slot_access: None,
        identity: None,
        has_store_eds: false,
        has_default_sdo: false,
        tpdos: &[],
        rpdos: &[],
        hb_consumers: &[],
        sdo_servers: &[],
    };
}

/// Stack-owned storage for variable-count communication tables (PDOs, `0x1016` heartbeat
/// consumers, and `0x1201+` SDO server parameters).
///
/// Generated ODs provide a device-specific `Comm` struct with exact per-PDO mapping
/// capacities and immutable mappings kept in flash. Hand-written ODs select
/// [`FixedCommStorage`] as `type Comm`.
pub trait CommStorage {
    const TPDO: usize;
    const RPDO: usize;
    const SDO: usize;
    const HB: usize;

    /// Build initial configuration from `OD::COMM_DEFAULTS`.
    fn defaults(d: &'static CommDefaults) -> Self
    where
        Self: Sized;

    /// Restore initial configuration in place (reset, RFC §10.4).
    fn restore_defaults(&mut self, d: &'static CommDefaults);

    /// 1-based CANopen PDO number for `slot` (`0..TPDO` or `0..RPDO`).
    /// Returns `None` only for an unused placeholder slot in [`FixedCommStorage`].
    fn pdo_number(&self, dir: PdoDir, slot: usize) -> Option<PdoNumber>;

    fn pdo(&self, dir: PdoDir, slot: usize) -> &PdoComm;
    fn pdo_mut(&mut self, dir: PdoDir, slot: usize) -> &mut PdoComm;

    /// Full mapping table view, including inactive entries beyond `active`.
    fn mapping(&self, dir: PdoDir, slot: usize) -> MappingView<'_>;

    /// Mutable mapping table and active count, or `None` for an immutable mapping.
    fn mapping_mut(&mut self, dir: PdoDir, slot: usize) -> Option<(&mut [PdoMapping], &mut u8)>;

    /// `0x1016` consumer heartbeat entries (raw `u32`).
    fn hb_consumers(&self) -> &[u32];
    fn hb_consumers_mut(&mut self) -> &mut [u32];

    /// `0x1201+` additional SDO server parameters (const).
    fn sdo_servers(&self) -> &[SdoServerParams];

    /// Find the dense slot for a given CANopen PDO number.
    fn find_pdo_slot(&self, dir: PdoDir, number: PdoNumber) -> Option<usize> {
        let count = match dir {
            PdoDir::Tx => Self::TPDO,
            PdoDir::Rx => Self::RPDO,
        };
        (0..count).find(|&slot| self.pdo_number(dir, slot) == Some(number))
    }
}

/// Generic fixed-capacity [`CommStorage`] implementation for hand-written
/// [`ObjectDictionary`](crate::od::ObjectDictionary) types.
pub struct FixedCommStorage<
    const TPDO: usize = 0,
    const RPDO: usize = 0,
    const SDO: usize = 0,
    const HB: usize = 0,
    const MAP: usize = DEFAULT_MUTABLE_PDO_MAPPINGS,
> {
    tpdo_numbers: [Option<PdoNumber>; TPDO],
    tpdo_comm: [PdoComm; TPDO],
    tpdo_mappings: [[PdoMapping; MAP]; TPDO],
    tpdo_active: [u8; TPDO],
    tpdo_cap: [u8; TPDO],
    tpdo_mutable: [bool; TPDO],

    rpdo_numbers: [Option<PdoNumber>; RPDO],
    rpdo_comm: [PdoComm; RPDO],
    rpdo_mappings: [[PdoMapping; MAP]; RPDO],
    rpdo_active: [u8; RPDO],
    rpdo_cap: [u8; RPDO],
    rpdo_mutable: [bool; RPDO],

    hb_consumers: [u32; HB],
    sdo_servers: &'static [SdoServerParams],
}

impl<
        const TPDO: usize,
        const RPDO: usize,
        const SDO: usize,
        const HB: usize,
        const MAP: usize,
    > CommStorage for FixedCommStorage<TPDO, RPDO, SDO, HB, MAP>
{
    const TPDO: usize = TPDO;
    const RPDO: usize = RPDO;
    const SDO: usize = SDO;
    const HB: usize = HB;

    fn defaults(d: &'static CommDefaults) -> Self {
        let mut storage = Self {
            tpdo_numbers: [None; TPDO],
            tpdo_comm: [PdoComm::DISABLED; TPDO],
            tpdo_mappings: [[PdoMapping::default(); MAP]; TPDO],
            tpdo_active: [0; TPDO],
            tpdo_cap: [0; TPDO],
            tpdo_mutable: [false; TPDO],

            rpdo_numbers: [None; RPDO],
            rpdo_comm: [PdoComm::DISABLED; RPDO],
            rpdo_mappings: [[PdoMapping::default(); MAP]; RPDO],
            rpdo_active: [0; RPDO],
            rpdo_cap: [0; RPDO],
            rpdo_mutable: [false; RPDO],

            hb_consumers: [0; HB],
            sdo_servers: &[],
        };
        storage.restore_defaults(d);
        storage
    }

    fn restore_defaults(&mut self, d: &'static CommDefaults) {
        assert!(
            d.tpdos.len() <= TPDO,
            "CommDefaults.tpdos exceeds FixedCommStorage TPDO capacity"
        );
        assert!(
            d.rpdos.len() <= RPDO,
            "CommDefaults.rpdos exceeds FixedCommStorage RPDO capacity"
        );
        assert!(
            d.hb_consumers.len() <= HB,
            "CommDefaults.hb_consumers exceeds FixedCommStorage HB capacity"
        );
        assert!(
            d.sdo_servers.len() <= SDO,
            "CommDefaults.sdo_servers exceeds FixedCommStorage SDO capacity"
        );

        for slot in 0..TPDO {
            if let Some(def) = d.tpdos.get(slot) {
                let (mutable, cap) = match def.kind {
                    MappingKindDefault::Immutable => (false, def.mapping.len()),
                    MappingKindDefault::Mutable { max } => (true, max as usize),
                };
                assert!(
                    def.mapping.len() <= cap && cap <= MAP,
                    "TPDO default mapping exceeds FixedCommStorage MAP capacity"
                );
                self.tpdo_numbers[slot] = Some(def.number);
                self.tpdo_comm[slot] = def.comm;
                self.tpdo_mappings[slot] = [PdoMapping::default(); MAP];
                self.tpdo_mappings[slot][..def.mapping.len()].copy_from_slice(def.mapping);
                self.tpdo_active[slot] = def.mapping.len() as u8;
                self.tpdo_cap[slot] = cap as u8;
                self.tpdo_mutable[slot] = mutable;
            } else {
                self.tpdo_numbers[slot] = None;
                self.tpdo_comm[slot] = PdoComm::DISABLED;
                self.tpdo_mappings[slot] = [PdoMapping::default(); MAP];
                self.tpdo_active[slot] = 0;
                self.tpdo_cap[slot] = 0;
                self.tpdo_mutable[slot] = false;
            }
        }

        for slot in 0..RPDO {
            if let Some(def) = d.rpdos.get(slot) {
                let (mutable, cap) = match def.kind {
                    MappingKindDefault::Immutable => (false, def.mapping.len()),
                    MappingKindDefault::Mutable { max } => (true, max as usize),
                };
                assert!(
                    def.mapping.len() <= cap && cap <= MAP,
                    "RPDO default mapping exceeds FixedCommStorage MAP capacity"
                );
                self.rpdo_numbers[slot] = Some(def.number);
                self.rpdo_comm[slot] = def.comm;
                self.rpdo_mappings[slot] = [PdoMapping::default(); MAP];
                self.rpdo_mappings[slot][..def.mapping.len()].copy_from_slice(def.mapping);
                self.rpdo_active[slot] = def.mapping.len() as u8;
                self.rpdo_cap[slot] = cap as u8;
                self.rpdo_mutable[slot] = mutable;
            } else {
                self.rpdo_numbers[slot] = None;
                self.rpdo_comm[slot] = PdoComm::DISABLED;
                self.rpdo_mappings[slot] = [PdoMapping::default(); MAP];
                self.rpdo_active[slot] = 0;
                self.rpdo_cap[slot] = 0;
                self.rpdo_mutable[slot] = false;
            }
        }

        self.hb_consumers = [0; HB];
        for (i, &val) in d.hb_consumers.iter().enumerate() {
            self.hb_consumers[i] = val;
        }
        self.sdo_servers = d.sdo_servers;
    }

    fn pdo_number(&self, dir: PdoDir, slot: usize) -> Option<PdoNumber> {
        match dir {
            PdoDir::Tx => self.tpdo_numbers[slot],
            PdoDir::Rx => self.rpdo_numbers[slot],
        }
    }

    fn pdo(&self, dir: PdoDir, slot: usize) -> &PdoComm {
        match dir {
            PdoDir::Tx => &self.tpdo_comm[slot],
            PdoDir::Rx => &self.rpdo_comm[slot],
        }
    }

    fn pdo_mut(&mut self, dir: PdoDir, slot: usize) -> &mut PdoComm {
        match dir {
            PdoDir::Tx => &mut self.tpdo_comm[slot],
            PdoDir::Rx => &mut self.rpdo_comm[slot],
        }
    }

    fn mapping(&self, dir: PdoDir, slot: usize) -> MappingView<'_> {
        match dir {
            PdoDir::Tx => MappingView {
                entries: &self.tpdo_mappings[slot][..self.tpdo_cap[slot] as usize],
                active: self.tpdo_active[slot],
                mutable: self.tpdo_mutable[slot],
            },
            PdoDir::Rx => MappingView {
                entries: &self.rpdo_mappings[slot][..self.rpdo_cap[slot] as usize],
                active: self.rpdo_active[slot],
                mutable: self.rpdo_mutable[slot],
            },
        }
    }

    fn mapping_mut(&mut self, dir: PdoDir, slot: usize) -> Option<(&mut [PdoMapping], &mut u8)> {
        match dir {
            PdoDir::Tx if self.tpdo_mutable[slot] => {
                let cap = self.tpdo_cap[slot] as usize;
                Some((&mut self.tpdo_mappings[slot][..cap], &mut self.tpdo_active[slot]))
            }
            PdoDir::Rx if self.rpdo_mutable[slot] => {
                let cap = self.rpdo_cap[slot] as usize;
                Some((&mut self.rpdo_mappings[slot][..cap], &mut self.rpdo_active[slot]))
            }
            _ => None,
        }
    }

    fn hb_consumers(&self) -> &[u32] {
        &self.hb_consumers
    }

    fn hb_consumers_mut(&mut self) -> &mut [u32] {
        &mut self.hb_consumers
    }

    fn sdo_servers(&self) -> &[SdoServerParams] {
        self.sdo_servers
    }
}
