//! PDO mapping widths: partial mappings carry the low bits of an object.

use canopen_core::cobid::NodeId;
use canopen_core::comm::{
    CobIdSource, CommDefaults, CommStorage, FixedCommStorage, MappingKindDefault, PdoComm,
    PdoDefault,
};
use canopen_core::pdo::engine::{PdoMapping, PdoNumber, RpdoEngine, TpdoEngine, TransmissionType};
use canopen_core::transport::CanFrame;
use canopen_derive::object_dictionary;

object_dictionary! {
    pub struct PartialOd {
        [0x1000] device_type: u32 = 0x191, ro;
        [0x6000] wide: u32 = 0, rw, pdo;
        [0x6001] half: u16 = 0, rw, pdo;
        [0x6002] signed: i16 = 0, rw, pdo;
        [0x6003] nibble: i8 = 0, rw, pdo;
    }
}

const fn mapping(index: u16, bits: u8) -> PdoMapping {
    PdoMapping {
        index,
        subindex: 0,
        bit_length: bits,
    }
}

#[test]
fn rpdo_partial_mappings_widen_into_the_object() {
    static DEFAULTS: CommDefaults = CommDefaults {
        rpdos: &[PdoDefault {
            number: PdoNumber::of::<1>(),
            comm: PdoComm {
                cob: CobIdSource::Absolute(0x201),
                transmission_type: TransmissionType::EventDriven,
                inhibit_100us: 0,
                timer_ms: 0,
                sync_start: 0,
            },
            mapping: &[
                mapping(0x6000, 16),
                mapping(0x6001, 8),
                mapping(0x6002, 12),
                mapping(0x6003, 4),
            ],
            kind: MappingKindDefault::Immutable,
        }],
        ..CommDefaults::EMPTY
    };

    let mut od = PartialOd::new();
    od.wide = 0xFFFF_FFFF;
    let comm = FixedCommStorage::<0, 1, 0, 0, 8>::defaults(&DEFAULTS);
    let node_id = NodeId::new(1).unwrap();
    let mut engine = RpdoEngine::<1>::new();
    let mut events = heapless::Deque::<_, 8>::new();
    // 16 bits 0x1234 | 8 bits 0x56 | 12 bits 0xFFE (-2) | 4 bits 0x9 (-7)
    // (40 bits = 5 bytes).
    let frame = CanFrame::new(0x201, &[0x34, 0x12, 0x56, 0xFE, 0x9F]).unwrap();
    assert!(engine.process(&comm, node_id, &frame, &mut od, &mut events, 0));
    assert_eq!(od.wide, 0x0000_1234, "upper bits are replaced, not kept");
    assert_eq!(od.half, 0x56);
    assert_eq!(od.signed, -2);
    assert_eq!(od.nibble, -7);
    assert_eq!(events.len(), 4);
}

#[test]
fn tpdo_partial_mapping_transmits_low_bits() {
    static DEFAULTS: CommDefaults = CommDefaults {
        tpdos: &[PdoDefault {
            number: PdoNumber::of::<1>(),
            comm: PdoComm {
                cob: CobIdSource::Absolute(0x181),
                transmission_type: TransmissionType::EventDriven,
                inhibit_100us: 0,
                timer_ms: 1,
                sync_start: 0,
            },
            mapping: &[mapping(0x6000, 16), mapping(0x6002, 12)],
            kind: MappingKindDefault::Immutable,
        }],
        ..CommDefaults::EMPTY
    };

    let mut od = PartialOd::new();
    od.wide = 0xAABB_1234;
    od.signed = -2;
    let comm = FixedCommStorage::<1, 0, 0, 0, 8>::defaults(&DEFAULTS);
    let node_id = NodeId::new(1).unwrap();
    let mut engine = TpdoEngine::<1>::new();
    let mut out = heapless::Vec::<CanFrame, 1>::new();
    engine.poll(&comm, node_id, &od, 0, &mut out);
    engine.poll(&comm, node_id, &od, 10_000, &mut out);
    assert_eq!(out.len(), 1, "partial TPDO mapping must be built");
    assert_eq!(out[0].data(), &[0x34, 0x12, 0xFE, 0x0F]);
}
