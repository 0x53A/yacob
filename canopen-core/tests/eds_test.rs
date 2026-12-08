use canopen_core::od::ObjectDictionary;
use canopen_derive::object_dictionary_from_eds;

object_dictionary_from_eds! {
    pub struct TestDeviceOd = "tests/test_device.eds";
}

#[test]
fn eds_od_read_device_type() {
    let od = TestDeviceOd::new();
    let mut buf = [0u8; 4];
    let len = od.read(0x1000, 0, &mut buf).unwrap();
    assert_eq!(len, 4);
    assert_eq!(u32::from_le_bytes(buf), 0xC8);
}

#[test]
fn eds_od_read_error_register() {
    let od = TestDeviceOd::new();
    let node_id = canopen_core::cobid::NodeId::new(1).unwrap();
    let node = TestDeviceOdNode::new(canopen_core::node::NodeConfig::from_od(&od, node_id), od);
    let mut buf = [0u8; 1];
    let len = node.read_local(0x1001, 0, &mut buf).unwrap();
    assert_eq!(len, 1);
    assert_eq!(buf[0], 0);
}

#[test]
fn eds_od_rw_heartbeat_time() {
    let od = TestDeviceOd::new();
    let node_id = canopen_core::cobid::NodeId::new(1).unwrap();
    let mut node = TestDeviceOdNode::new(canopen_core::node::NodeConfig::from_od(&od, node_id), od);
    // Read default
    let mut buf = [0u8; 2];
    let len = node.read_local(0x1017, 0, &mut buf).unwrap();
    assert_eq!(len, 2);
    assert_eq!(u16::from_le_bytes(buf), 1000);

    // Write new value
    node.write_local(0x1017, 0, &500u16.to_le_bytes()).unwrap();
    node.read_local(0x1017, 0, &mut buf).unwrap();
    assert_eq!(u16::from_le_bytes(buf), 500);
}

#[test]
fn eds_od_record_sub_entries() {
    let mut od = TestDeviceOd::new();

    // sub_count returns highest subindex
    assert_eq!(od.sub_count(0x2000), Some(2));

    // sensor_value is read-only
    let mut buf16 = [0u8; 2];
    od.read(0x2000, 1, &mut buf16).unwrap();
    assert!(od.write(0x2000, 1, &[0x01, 0x00]).is_err());

    // control_word is rw
    od.write(0x2000, 2, &0xABCDu16.to_le_bytes()).unwrap();
    od.read(0x2000, 2, &mut buf16).unwrap();
    assert_eq!(u16::from_le_bytes(buf16), 0xABCD);
}

#[test]
fn eds_od_lookup_pdo_mapping() {
    let od = TestDeviceOd::new();
    let meta = od.lookup(0x2000, 1).unwrap();
    assert!(meta.pdo_mappable);
    assert_eq!(meta.name, "application_data_sensor_value");

    let meta = od.lookup(0x1000, 0).unwrap();
    assert!(!meta.pdo_mappable);
}

// ---- EDS with PDOs, strings, and arrays ----

object_dictionary_from_eds! {
    pub struct PdoDeviceOd = "tests/test_pdo_device.eds"
    with {
        [0x1008] capacity = 32,
    };
}

object_dictionary_from_eds! {
    pub struct BoolMappedAsU8Od = "tests/test_bool_mapped_as_u8.eds";
}

object_dictionary_from_eds! {
    pub struct DummyMappedOd = "tests/test_dummy_mapping.eds";
}

#[test]
fn eds_pdo_device_string_default() {
    let od = PdoDeviceOd::new();

    // visible_string at 0x1008 should have the default from EDS
    let mut buf = [0u8; 64];
    let len = od.read(0x1008, 0, &mut buf).unwrap();
    assert_eq!(&buf[..len], b"TestPdoDevice");
}

#[test]
fn eds_import_preserves_declared_pdo_mapping_length() {
    let od = BoolMappedAsU8Od::new();
    let node_id = canopen_core::cobid::NodeId::new(1).unwrap();
    let node = BoolMappedAsU8OdNode::new(canopen_core::node::NodeConfig::from_od(&od, node_id), od);
    let mut buf = [0u8; 4];

    let len = node.read_local(0x1A00, 1, &mut buf).unwrap();
    assert_eq!(len, 4);
    assert_eq!(u32::from_le_bytes(buf), 0x2000_0008);

    let tpdo = &BoolMappedAsU8Od::COMM_DEFAULTS.tpdos[0];
    assert_eq!(tpdo.mapping[0].index, 0x2000);
    assert_eq!(tpdo.mapping[0].subindex, 0);
    assert_eq!(tpdo.mapping[0].bit_length, 8);
    assert!(!tpdo.comm.cob.is_enabled(node_id));
    assert_eq!(tpdo.comm.cob.cob_id(node_id), 0x181);

    assert_eq!(node.read_local(0x1800, 1, &mut buf), Ok(4));
    assert_eq!(u32::from_le_bytes(buf), 0xC000_0181);
}

#[test]
fn eds_import_preserves_dummy_pdo_mapping() {
    let od = DummyMappedOd::new();
    let node_id = canopen_core::cobid::NodeId::new(1).unwrap();
    let node = DummyMappedOdNode::new(canopen_core::node::NodeConfig::from_od(&od, node_id), od);
    let mut buf = [0u8; 4];

    assert_eq!(node.read_local(0x1A00, 1, &mut buf), Ok(4));
    assert_eq!(u32::from_le_bytes(buf), 0x2000_0001);
    assert_eq!(node.read_local(0x1A00, 2, &mut buf), Ok(4));
    assert_eq!(u32::from_le_bytes(buf), 0x0001_0007);
    assert_eq!(node.read_local(0x1A00, 3, &mut buf), Ok(4));
    assert_eq!(u32::from_le_bytes(buf), 0x2001_0008);

    let tpdo = &DummyMappedOd::COMM_DEFAULTS.tpdos[0];
    assert_eq!(tpdo.mapping.len(), 3);
    assert_eq!(tpdo.mapping[1].index, 0x0001);
    assert_eq!(tpdo.mapping[1].subindex, 0);
    assert_eq!(tpdo.mapping[1].bit_length, 7);
}

#[test]
fn eds_pdo_device_array() {
    let od = PdoDeviceOd::new();
    let mut buf = [0u8; 4];

    // 0x1003 is an array of u32 with 4 elements
    let len = od.read(0x1003, 0, &mut buf).unwrap();
    assert_eq!(len, 1);
    assert_eq!(buf[0], 4); // sub0 = count

    // Read element
    let len = od.read(0x1003, 1, &mut buf).unwrap();
    assert_eq!(len, 4);
    assert_eq!(u32::from_le_bytes(buf), 0);
}

#[test]
fn eds_pdo_device_tpdo_params() {
    let od = PdoDeviceOd::new();
    let node_id = canopen_core::cobid::NodeId::new(1).unwrap();
    let node = PdoDeviceOdNode::new(canopen_core::node::NodeConfig::from_od(&od, node_id), od);
    let mut buf = [0u8; 4];

    // TPDO1 comm params should exist (stack-owned from EDS PDO sections)
    let len = node.read_local(0x1800, 0, &mut buf).unwrap();
    assert_eq!(len, 1);
    assert_eq!(buf[0], 5);

    let len = node.read_local(0x1800, 2, &mut buf).unwrap();
    assert_eq!(len, 1);
    assert_eq!(buf[0], 0xFF);

    let len = node.read_local(0x1800, 3, &mut buf).unwrap();
    assert_eq!(len, 2);
    assert_eq!(u16::from_le_bytes([buf[0], buf[1]]), 0x1F4);

    let len = node.read_local(0x1800, 5, &mut buf).unwrap();
    assert_eq!(len, 2);
    assert_eq!(u16::from_le_bytes([buf[0], buf[1]]), 0x64);
}

#[test]
fn eds_pdo_device_tpdo_mapping() {
    let od = PdoDeviceOd::new();
    let node_id = canopen_core::cobid::NodeId::new(1).unwrap();
    let node = PdoDeviceOdNode::new(canopen_core::node::NodeConfig::from_od(&od, node_id), od);
    let mut buf = [0u8; 4];

    let len = node.read_local(0x1A00, 0, &mut buf).unwrap();
    assert_eq!(len, 1);
    assert_eq!(buf[0], 1);

    let len = node.read_local(0x1A00, 1, &mut buf).unwrap();
    assert_eq!(len, 4);
    assert_eq!(u32::from_le_bytes(buf), 0x6041_0010);
}

#[test]
fn eds_pdo_device_rpdo_mapping() {
    let od = PdoDeviceOd::new();
    let node_id = canopen_core::cobid::NodeId::new(1).unwrap();
    let node = PdoDeviceOdNode::new(canopen_core::node::NodeConfig::from_od(&od, node_id), od);
    let mut buf = [0u8; 4];

    let len = node.read_local(0x1400, 2, &mut buf).unwrap();
    assert_eq!(len, 1);
    assert_eq!(buf[0], 0xFF);

    let len = node.read_local(0x1400, 5, &mut buf).unwrap();
    assert_eq!(len, 2);
    assert_eq!(u16::from_le_bytes([buf[0], buf[1]]), 0x12C);

    let len = node.read_local(0x1600, 0, &mut buf).unwrap();
    assert_eq!(len, 1);
    assert_eq!(buf[0], 1);

    let len = node.read_local(0x1600, 1, &mut buf).unwrap();
    assert_eq!(len, 4);
    assert_eq!(u32::from_le_bytes(buf), 0x6040_0010);
}

#[test]
fn eds_pdo_device_configs() {
    let node_id = canopen_core::cobid::NodeId::new(5).unwrap();
    let tpdos = PdoDeviceOd::COMM_DEFAULTS.tpdos;
    assert_eq!(tpdos.len(), 2);
    assert_eq!(tpdos[0].number.raw(), 1);
    assert_eq!(tpdos[0].comm.cob.cob_id(node_id), 0x180 + 5);
    assert_eq!(tpdos[0].comm.transmission_type.raw(), 255);
    assert_eq!(tpdos[0].comm.inhibit_100us, 0x1F4);
    assert_eq!(tpdos[0].comm.timer_ms, 0x64);
    assert_eq!(tpdos[0].mapping.len(), 1);

    assert_eq!(tpdos[1].number.raw(), 7);
    assert_eq!(tpdos[1].comm.cob.cob_id(node_id), 0x1C7);
    assert_eq!(tpdos[1].mapping.len(), 1);

    let rpdos = PdoDeviceOd::COMM_DEFAULTS.rpdos;
    assert_eq!(rpdos.len(), 2);
    assert_eq!(rpdos[0].number.raw(), 1);
    assert_eq!(rpdos[0].comm.cob.cob_id(node_id), 0x200 + 5);
    assert_eq!(rpdos[0].comm.transmission_type.raw(), 255);
    assert_eq!(rpdos[0].comm.timer_ms, 0x12C);
    assert_eq!(rpdos[0].mapping.len(), 1);

    assert_eq!(rpdos[1].number.raw(), 2);
    assert_eq!(rpdos[1].comm.cob.cob_id(node_id), 0x300 + 5);
    assert_eq!(rpdos[1].comm.timer_ms, 0);
    assert_eq!(rpdos[1].mapping.len(), 0);
}

#[test]
fn eds_import_mapping_mutability() {
    let od = PdoDeviceOd::new();
    let node_id = canopen_core::cobid::NodeId::new(1).unwrap();
    let mut node = PdoDeviceOdNode::new(canopen_core::node::NodeConfig::from_od(&od, node_id), od);

    // RPDO1/TPDO1 mapping records are AccessType=ro in the EDS -> immutable.
    assert!(node.write_local(0x1600, 0, &[0]).is_err());
    assert!(node.write_local(0x1600, 1, &0x6040_0010u32.to_le_bytes()).is_err());
    assert!(node.write_local(0x1A00, 0, &[0]).is_err());

    // TPDO7's mapping record is AccessType=rw -> disable first (K52), then remap.
    let mut buf = [0u8; 4];
    node.read_local(0x1806, 1, &mut buf).unwrap();
    let cob7 = u32::from_le_bytes(buf);
    node.write_local(0x1806, 1, &(cob7 | 0x8000_0000).to_le_bytes()).unwrap();
    node.write_local(0x1A06, 0, &[0]).unwrap();
    node.write_local(0x1A06, 1, &0x6041_0010u32.to_le_bytes()).unwrap();
    node.write_local(0x1A06, 0, &[1]).unwrap();
    node.write_local(0x1806, 1, &cob7.to_le_bytes()).unwrap();

    // RPDO2 is comm-only (no mapping section): mutable, disable first then map.
    node.read_local(0x1401, 1, &mut buf).unwrap();
    let cob2 = u32::from_le_bytes(buf);
    node.write_local(0x1401, 1, &(cob2 | 0x8000_0000).to_le_bytes()).unwrap();
    node.write_local(0x1601, 1, &0x6040_0010u32.to_le_bytes()).unwrap();
    node.write_local(0x1601, 0, &[1]).unwrap();
    node.write_local(0x1401, 1, &cob2.to_le_bytes()).unwrap();
}
