//! Phase 2a.1 required traces (RFC §11):
//! 1. Dynamic PDO remapping (K52 disabled-only, inactive-entry readback, K09, K10,
//!    discard on disable, reset restores defaults, 0x1019 vs 0x1006).
//! 2. `0x1001` Error Register in TPDOs (static DSL mapping + dynamic mapping; RPDO rejected).
//! 3. Deployment-plan reset (success, pre-boot `write_local` erased by power-on reset,
//!    post-boot SDO edit erased by reset, failed replay -> faulted mode -> LSS recovery,
//!    LSS provisional candidate rejection).

use canopen_core::cobid::NodeId;
use canopen_core::emcy::error_register;
use canopen_core::hooks::{LocalWriteError, NodeHooks, ResetCause, ResetCtx, ResetError};
use canopen_core::lss::LssIdentity;
use canopen_core::nmt::{NmtCommand, NmtState};
use canopen_core::node::{NodeConfig, ResetType};
use canopen_core::sdo::AbortCode;
use canopen_core::time::Clock;
use canopen_core::transport::{CanFrame, MailboxTransport};
use canopen_derive::object_dictionary;

struct TestClock(u64);
impl Clock for TestClock {
    fn now_us(&self) -> u64 {
        self.0
    }
}

fn drain(transport: &MailboxTransport<32, 32>) -> Vec<CanFrame> {
    let mut out = Vec::new();
    while let Some(f) = transport.next_to_transmit() {
        out.push(f);
    }
    out
}

fn sdo_download(
    node_rx: u16,
    node_tx: u16,
    req: [u8; 8],
    transport: &mut MailboxTransport<32, 32>,
    step: impl FnOnce(&mut MailboxTransport<32, 32>),
) -> CanFrame {
    transport
        .store_received(CanFrame::new(node_rx, &req).unwrap())
        .unwrap();
    step(transport);
    drain(transport)
        .into_iter()
        .find(|f| f.raw_id() == node_tx)
        .expect("expected SDO response")
}

fn abort_code(resp: &CanFrame) -> u32 {
    assert_eq!(resp.data()[0], 0x80, "expected SDO abort, got {resp:?}");
    u32::from_le_bytes(resp.data()[4..8].try_into().unwrap())
}

// ============================================================================
// 1. Dynamic remapping, K52, K09, K10, discard-on-disable, 0x1019 vs 0x1006
// ============================================================================

object_dictionary! {
    pub struct RemapOd {
        [0x1000] device_type: u32 = 0x0000_0191, ro;
        [0x1001] error_register: u8 = 0, ro, pdo;
        [0x1005] sync_cob_id: u32 = 0x080, rw;
        [0x1006] sync_period: u32 = 0, rw;
        [0x1019] sync_overflow: u8 = 0, rw;
        [0x2000] a: u8 = 0x11, rw, pdo;
        [0x2001] b: u8 = 0x22, rw, pdo;
        [0x2002] c: u8 = 0x33, rw, pdo;

        tpdo[1](transmission_type = event_driven, mapping = mutable(max = 4)) {
            a,
        };
        rpdo[1](transmission_type = sync_cyclic(1), mapping = mutable(max = 4)) {
            a,
        };
        rpdo[2](transmission_type = event_driven, mapping = mutable(max = 4)) {
            b,
        };
    }
}

#[test]
fn dynamic_remapping_trace_and_rules() {
    let od = RemapOd::new();
    let node_id = NodeId::new(1).unwrap();
    let mut node = RemapOdNode::new(NodeConfig::from_od(&od, node_id), od);
    let mut transport = MailboxTransport::<32, 32>::new();

    // Boot into Pre-Operational
    node.process(&mut transport, &TestClock(0), &mut ());
    drain(&mut transport);
    assert_eq!(node.state(), NmtState::PreOperational);

    // K52: Remapping while TPDO1 is enabled aborts 0x0800_0022 via both SDO and write_local.
    assert_eq!(
        node.write_local(0x1A00, 0, &[0]),
        Err(LocalWriteError::Abort(AbortCode::DataTransferDeviceState.into()))
    );
    let resp = sdo_download(
        0x601,
        0x581,
        [0x2F, 0x00, 0x1A, 0x00, 0, 0, 0, 0],
        &mut transport,
        |t| node.process(t, &TestClock(1_000), &mut ()),
    );
    assert_eq!(abort_code(&resp), AbortCode::DataTransferDeviceState as u32);

    // K09: Changing COB-ID while enabled aborts 0x0609_0030; inhibit time (sub 3) while enabled aborts 0x0800_0022.
    assert_eq!(
        node.write_local(0x1800, 1, &0x0000_0199u32.to_le_bytes()),
        Err(LocalWriteError::Abort(AbortCode::ValueRangeExceeded.into()))
    );
    assert_eq!(
        node.write_local(0x1800, 3, &100u16.to_le_bytes()),
        Err(LocalWriteError::Abort(AbortCode::DataTransferDeviceState.into()))
    );

    // Disable TPDO1 (set bit 31), unlock mapping (sub0 = 0), edit entries, read inactive entry.
    let resp = sdo_download(
        0x601,
        0x581,
        [0x23, 0x00, 0x18, 0x01, 0x81, 0x01, 0x00, 0x80],
        &mut transport,
        |t| node.process(t, &TestClock(2_000), &mut ()),
    );
    assert_eq!(resp.data()[0], 0x60);

    // sub0 = 0
    let resp = sdo_download(
        0x601,
        0x581,
        [0x2F, 0x00, 0x1A, 0x00, 0, 0, 0, 0],
        &mut transport,
        |t| node.process(t, &TestClock(3_000), &mut ()),
    );
    assert_eq!(resp.data()[0], 0x60);

    // Write entries 1 (b = 0x2001:0 8b) and 2 (c = 0x2002:0 8b)
    node.write_local(0x1A00, 1, &0x2001_0008u32.to_le_bytes())
        .unwrap();
    node.write_local(0x1A00, 2, &0x2002_0008u32.to_le_bytes())
        .unwrap();

    // Inactive entry 2 is readable even while sub0 == 0
    let mut buf = [0u8; 4];
    node.read_local(0x1A00, 2, &mut buf).unwrap();
    assert_eq!(u32::from_le_bytes(buf), 0x2002_0008);

    // sub0 > max (max = 4) aborts ValueTooHigh (0x0609_0031)
    assert_eq!(
        node.write_local(0x1A00, 0, &[5]),
        Err(LocalWriteError::Abort(AbortCode::ValueTooHigh.into()))
    );

    // Activate 2 entries, re-enable TPDO1
    node.write_local(0x1A00, 0, &[2]).unwrap();
    node.write_local(0x1800, 1, &0x0000_0181u32.to_le_bytes())
        .unwrap();

    // Start Operational and verify remapped TPDO1 transmits [b, c] = [0x22, 0x33]
    transport
        .store_received(NmtCommand::StartRemoteNode.to_frame(1))
        .unwrap();
    node.process(&mut transport, &TestClock(4_000), &mut ());
    drain(&mut transport);

    node.notify_changed(0x2001, 0);
    node.process(&mut transport, &TestClock(5_000), &mut ());
    let frames = drain(&mut transport);
    let tpdo = frames.iter().find(|f| f.raw_id() == 0x181).expect("TPDO1");
    assert_eq!(tpdo.data(), &[0x22, 0x33]);

    // 0x1019 while 0x1006 != 0 aborts 0x0800_0022
    node.write_local(0x1006, 0, &10_000u32.to_le_bytes())
        .unwrap();
    assert_eq!(
        node.write_local(0x1019, 0, &[4]),
        Err(LocalWriteError::Abort(AbortCode::DataTransferDeviceState.into()))
    );
    node.write_local(0x1006, 0, &0u32.to_le_bytes()).unwrap();
    node.write_local(0x1019, 0, &[4]).unwrap();

    // ResetCommunication restores default mapping (1 entry: 0x2000:0 8b)
    node.request_reset(ResetType::Communication);
    node.process(&mut transport, &TestClock(6_000), &mut ());
    drain(&mut transport);
    node.read_local(0x1A00, 0, &mut buf).unwrap();
    assert_eq!(buf[0], 1);
    node.read_local(0x1A00, 1, &mut buf).unwrap();
    assert_eq!(u32::from_le_bytes(buf), 0x2000_0008);
}

#[test]
fn disabling_rpdo_discards_buffered_sync_frame_and_k10_shared_rpdo_cob_id() {
    let od = RemapOd::new();
    let node_id = NodeId::new(1).unwrap();
    let mut node = RemapOdNode::new(NodeConfig::from_od(&od, node_id), od);
    let mut transport = MailboxTransport::<32, 32>::new();

    // Boot into Pre-Op
    node.process(&mut transport, &TestClock(0), &mut ());
    drain(&mut transport);

    // K10: Point RPDO2 at the same COB-ID as RPDO1 (0x201), both event-driven
    node.write_local(0x1400, 2, &[255]).unwrap();
    node.write_local(0x1401, 1, &0x8000_0301u32.to_le_bytes())
        .unwrap();
    node.write_local(0x1401, 1, &0x0000_0201u32.to_le_bytes())
        .unwrap();

    transport
        .store_received(NmtCommand::StartRemoteNode.to_frame(1))
        .unwrap();
    node.process(&mut transport, &TestClock(1_000), &mut ());

    // Single frame on 0x201 must update BOTH RPDO1 (a) and RPDO2 (b)
    transport
        .store_received(CanFrame::new(0x201, &[0x99]).unwrap())
        .unwrap();
    node.process(&mut transport, &TestClock(2_000), &mut ());
    assert_eq!(node.od().a, 0x99);
    assert_eq!(node.od().b, 0x99);

    // Reset back to defaults (RPDO1 is sync_cyclic(1) on 0x201, RPDO2 on 0x301)
    node.request_reset(ResetType::Communication);
    node.process(&mut transport, &TestClock(3_000), &mut ());
    transport
        .store_received(NmtCommand::StartRemoteNode.to_frame(1))
        .unwrap();
    node.process(&mut transport, &TestClock(4_000), &mut ());

    // Buffer a synchronous RPDO1 frame (0x77) without SYNC
    transport
        .store_received(CanFrame::new(0x201, &[0x77]).unwrap())
        .unwrap();
    node.process(&mut transport, &TestClock(5_000), &mut ());
    assert_eq!(node.od().a, 0x99, "not yet committed before SYNC");

    // Go Pre-Op, disable RPDO1 (discards buffered frame), re-enable, go Operational, send SYNC
    transport
        .store_received(NmtCommand::EnterPreOperational.to_frame(1))
        .unwrap();
    node.process(&mut transport, &TestClock(6_000), &mut ());
    node.write_local(0x1400, 1, &0x8000_0201u32.to_le_bytes())
        .unwrap();
    node.write_local(0x1400, 1, &0x0000_0201u32.to_le_bytes())
        .unwrap();
    transport
        .store_received(NmtCommand::StartRemoteNode.to_frame(1))
        .unwrap();
    node.process(&mut transport, &TestClock(7_000), &mut ());
    transport
        .store_received(CanFrame::new(0x080, &[]).unwrap())
        .unwrap();
    node.process(&mut transport, &TestClock(8_000), &mut ());
    assert_eq!(node.od().a, 0x99, "buffered frame should have been discarded");
}

// ============================================================================
// 2. 0x1001 Error Register in TPDOs (static + dynamic) & rejected in RPDOs
// ============================================================================

object_dictionary! {
    pub struct ErrRegPdoOd {
        [0x1000] device_type: u32 = 0x0000_0191, ro;
        [0x1001] error_register: u8 = 0, ro, pdo;
        [0x2000] status: u8 = 0x5A, ro, pdo;

        // Static DSL mapping of 0x1001 by declared name
        tpdo[1](transmission_type = event_driven) {
            error_register,
            status,
        };
        // Mutable TPDO2 for dynamic 0x1001 mapping
        tpdo[2](transmission_type = event_driven, mapping = mutable(max = 4)) {
            status,
        };
        // Mutable RPDO1 to verify 0x1001 is rejected in RPDO mapping
        rpdo[1](transmission_type = event_driven, mapping = mutable(max = 4)) {
            
        };
    }
}

#[test]
fn error_register_tpdo_static_and_dynamic_and_rpdo_rejected() {
    let od = ErrRegPdoOd::new();
    let node_id = NodeId::new(1).unwrap();
    let mut node = ErrRegPdoOdNode::new(NodeConfig::from_od(&od, node_id), od);
    let mut transport = MailboxTransport::<32, 32>::new();

    // Boot into Pre-Op
    node.process(&mut transport, &TestClock(0), &mut ());
    drain(&mut transport);

    // Dynamic TPDO2 mapping of 0x1001:0 (8 bits) succeeds
    node.write_local(0x1801, 1, &0x8000_0281u32.to_le_bytes())
        .unwrap();
    node.write_local(0x1A01, 0, &[0]).unwrap();
    node.write_local(0x1A01, 1, &0x1001_0008u32.to_le_bytes())
        .unwrap();
    node.write_local(0x1A01, 0, &[1]).unwrap();
    node.write_local(0x1801, 1, &0x0000_0281u32.to_le_bytes())
        .unwrap();

    // Dynamic RPDO1 mapping of 0x1001:0 is rejected with PdoCannotMap (0x0604_0041)
    node.write_local(0x1400, 1, &0x8000_0201u32.to_le_bytes())
        .unwrap();
    node.write_local(0x1600, 0, &[0]).unwrap();
    node.write_local(0x1600, 1, &0x1001_0008u32.to_le_bytes())
        .unwrap();
    assert_eq!(
        node.write_local(0x1600, 0, &[1]),
        Err(LocalWriteError::Abort(AbortCode::ObjectCannotBeMapped.into()))
    );

    // Go Operational
    transport
        .store_received(NmtCommand::StartRemoteNode.to_frame(1))
        .unwrap();
    node.process(&mut transport, &TestClock(1_000), &mut ());
    drain(&mut transport);

    // set_error latches and transmits BOTH static TPDO1 and dynamic TPDO2
    node.set_error(0x4210, error_register::TEMPERATURE, &[]);
    node.process(&mut transport, &TestClock(2_000), &mut ());
    let frames = drain(&mut transport);
    let expected_reg = error_register::TEMPERATURE | error_register::GENERIC;
    let tpdo1 = frames.iter().find(|f| f.raw_id() == 0x181).expect("TPDO1");
    assert_eq!(tpdo1.data(), &[expected_reg, 0x5A]);
    let tpdo2 = frames.iter().find(|f| f.raw_id() == 0x281).expect("TPDO2");
    assert_eq!(tpdo2.data(), &[expected_reg]);

    // clear_error transmits updated 0x00 on both TPDO1 and TPDO2
    node.clear_error(error_register::TEMPERATURE);
    node.process(&mut transport, &TestClock(3_000), &mut ());
    let frames = drain(&mut transport);
    let tpdo1 = frames.iter().find(|f| f.raw_id() == 0x181).expect("TPDO1");
    assert_eq!(tpdo1.data(), &[0x00, 0x5A]);
    let tpdo2 = frames.iter().find(|f| f.raw_id() == 0x281).expect("TPDO2");
    assert_eq!(tpdo2.data(), &[0x00]);
}

// ============================================================================
// 3. Deployment-plan reset: success, pre-boot wipe, failed replay + LSS recovery
// ============================================================================

object_dictionary! {
    pub struct DeployOd {
        [0x1000] device_type: u32 = 0x0000_0191, ro;
        [0x1005] sync_cob_id: u32 = 0x080, rw;
        [0x1017] hb_time: u16 = 0, rw;
        [0x1018] identity: record {
            [1] vendor_id: u32 = 0x0000_1234, ro;
            [2] product_code: u32 = 0x0000_0001, ro;
            [3] revision: u32 = 0x0001_0000, ro;
            [4] serial_number: u32 = 0x0000_0042, ro;
        };
        [0x2000] val: u8 = 0, rw, pdo;

        tpdo[1](transmission_type = event_driven) {
            val,
        };
    }
}

struct DeployHooks {
    sync_cob_id: u32,
    hb_ms: u16,
    causes: Vec<ResetCause>,
}

impl NodeHooks<DeployOd> for DeployHooks {
    fn on_reset(
        &mut self,
        cause: ResetCause,
        ctx: &mut ResetCtx<'_, DeployOd>,
    ) -> Result<(), ResetError> {
        self.causes.push(cause);
        ctx.write_local(0x1017, 0, &self.hb_ms.to_le_bytes())?;
        ctx.write_local(0x1005, 0, &self.sync_cob_id.to_le_bytes())?;
        Ok(())
    }
}

#[test]
fn deployment_plan_survives_reset_and_pre_boot_write_is_erased() {
    let od = DeployOd::new();
    let node_id = NodeId::new(1).unwrap();
    let mut node = DeployOdNode::new(NodeConfig::from_od(&od, node_id), od);
    let mut transport = MailboxTransport::<32, 32>::new();

    // Write between Node::new and first process(): must be erased by power-on reset
    node.write_local(0x1017, 0, &999u16.to_le_bytes()).unwrap();
    assert_eq!(node.heartbeat_interval_ms(), 999);

    let mut hooks = DeployHooks {
        sync_cob_id: 0x080,
        hb_ms: 250,
        causes: Vec::new(),
    };
    node.process(&mut transport, &TestClock(0), &mut hooks);
    assert_eq!(hooks.causes, vec![ResetCause::PowerOn]);
    assert_eq!(node.heartbeat_interval_ms(), 250);
    assert!(node.config_fault().is_none());
    drain(&mut transport);

    // Post-boot SDO edit changes 0x1017 to 500ms
    let resp = sdo_download(
        0x601,
        0x581,
        [0x2B, 0x17, 0x10, 0x00, 0xF4, 0x01, 0, 0],
        &mut transport,
        |t| node.process(t, &TestClock(1_000), &mut hooks),
    );
    assert_eq!(resp.data()[0], 0x60);
    assert_eq!(node.heartbeat_interval_ms(), 500);

    // NMT ResetCommunication erases post-boot SDO edit and replays deployment plan (250ms)
    transport
        .store_received(NmtCommand::ResetCommunication.to_frame(1))
        .unwrap();
    node.process(&mut transport, &TestClock(2_000), &mut hooks);
    node.process(&mut transport, &TestClock(3_000), &mut hooks);
    assert_eq!(
        hooks.causes,
        vec![ResetCause::PowerOn, ResetCause::Communication]
    );
    assert_eq!(node.heartbeat_interval_ms(), 250);
    assert_eq!(node.state(), NmtState::PreOperational);
}

#[test]
fn failed_reset_replay_enters_config_fault_and_recovers_via_lss() {
    let od = DeployOd::new();
    let node_id = NodeId::new(1).unwrap();
    let mut node = DeployOdNode::new(NodeConfig::from_od(&od, node_id), od);
    let mut transport = MailboxTransport::<32, 32>::new();

    // Deployment plan sets SYNC to 0x190. For node 1 (TPDO1 = 0x181) this is fine.
    // For node 16 (TPDO1 = 0x180 + 16 = 0x190) it will collide!
    let mut hooks = DeployHooks {
        sync_cob_id: 0x190,
        hb_ms: 0,
        causes: Vec::new(),
    };
    node.process(&mut transport, &TestClock(0), &mut hooks);
    assert!(node.config_fault().is_none());
    assert_eq!(node.state(), NmtState::PreOperational);
    drain(&mut transport);

    let lss_send = |transport: &mut MailboxTransport<32, 32>,
                    node: &mut DeployOdNode,
                    hooks: &mut DeployHooks,
                    data: [u8; 8],
                    t: u64|
     -> Option<CanFrame> {
        transport
            .store_received(CanFrame::new(0x7E5, &data).unwrap())
            .unwrap();
        node.process(transport, &TestClock(t), hooks);
        drain(transport).into_iter().find(|f| f.raw_id() == 0x7E4)
    };

    // Switch LSS global to Configuration mode and set node ID = 16.
    // Provisional check against COMM_DEFAULTS (SYNC = 0x080, TPDO1 = 0x190) succeeds!
    lss_send(
        &mut transport,
        &mut node,
        &mut hooks,
        [0x04, 1, 0, 0, 0, 0, 0, 0], // SwitchModeGlobal -> Configuration
        1_000,
    );
    let reply = lss_send(
        &mut transport,
        &mut node,
        &mut hooks,
        [0x11, 16, 0, 0, 0, 0, 0, 0], // ConfigureNodeId = 16
        2_000,
    )
    .expect("LSS ConfigureNodeId reply");
    assert_eq!(reply.data()[1], 0, "LSS provisionally accepts node 16");

    // NMT ResetCommunication: node ID becomes 16, on_reset tries to set SYNC = 0x190 -> COLLISION!
    transport
        .store_received(NmtCommand::ResetCommunication.to_frame(0))
        .unwrap();
    node.process(&mut transport, &TestClock(3_000), &mut hooks);
    // Next process runs apply_reset -> fails!
    node.process(&mut transport, &TestClock(4_000), &mut hooks);
    assert!(node.config_fault().is_some(), "must be in config fault");
    assert_eq!(node.state(), NmtState::Initializing);
    assert!(
        drain(&transport).is_empty(),
        "no boot-up frame while config_fault is active"
    );

    // While faulted: SDO and NMT Start are ignored, LSS is still served!
    transport
        .store_received(NmtCommand::StartRemoteNode.to_frame(0))
        .unwrap();
    transport
        .store_received(CanFrame::new(0x610, &[0x40, 0x00, 0x10, 0x00, 0, 0, 0, 0]).unwrap())
        .unwrap();
    node.process(&mut transport, &TestClock(5_000), &mut hooks);
    assert_eq!(node.state(), NmtState::Initializing);
    assert!(drain(&transport).is_empty(), "SDO must be ignored while faulted");

    // LSS recovery: switch back to Configuration mode (reset returned LSS to Waiting),
    // change node ID to 17 (TPDO1 = 0x191 != 0x190), then NMT ResetCommunication
    lss_send(
        &mut transport,
        &mut node,
        &mut hooks,
        [0x04, 1, 0, 0, 0, 0, 0, 0], // SwitchModeGlobal -> Configuration
        5_500,
    );
    let reply = lss_send(
        &mut transport,
        &mut node,
        &mut hooks,
        [0x11, 17, 0, 0, 0, 0, 0, 0], // ConfigureNodeId = 17
        6_000,
    )
    .expect("LSS still served while faulted");
    assert_eq!(reply.data()[1], 0, "LSS accepts node 17");

    transport
        .store_received(NmtCommand::ResetCommunication.to_frame(0))
        .unwrap();
    node.process(&mut transport, &TestClock(7_000), &mut hooks);
    node.process(&mut transport, &TestClock(8_000), &mut hooks);
    assert!(node.config_fault().is_none(), "fault cleared after recovery");
    assert_eq!(node.node_id(), NodeId::new(17).unwrap());
    assert_eq!(node.state(), NmtState::PreOperational);
    let frames = drain(&transport);
    assert!(
        frames.iter().any(|f| f.raw_id() == 0x711 && f.data() == &[0]),
        "boot-up emitted on 0x711 for node 17"
    );
}

object_dictionary! {
    pub struct FixedCollisionOd {
        [0x1000] device_type: u32 = 0x0000_0191, ro;
        [0x2000] val: u8 = 0, rw, pdo;

        tpdo[1](transmission_type = event_driven) {
            val,
        };
        // Fixed RPDO5 at 0x18A collides with TPDO1 (0x180 + node_id) when node_id == 10!
        rpdo[5](cob_id = 0x18A, transmission_type = event_driven) {
            val,
        };
    }
}

#[test]
fn lss_provisional_validation_rejects_colliding_candidate_node_id() {
    let od = FixedCollisionOd::new();
    let node_id = NodeId::new(1).unwrap();
    let mut config = NodeConfig::from_od(&od, node_id);
    config.identity = LssIdentity {
        vendor_id: 1,
        product_code: 2,
        revision: 3,
        serial: 4,
    };
    let mut node = FixedCollisionOdNode::new(config, od);
    let mut transport = MailboxTransport::<32, 32>::new();
    node.process(&mut transport, &TestClock(0), &mut ());
    drain(&mut transport);

    // Switch LSS global to Configuration mode
    transport
        .store_received(CanFrame::new(0x7E5, &[0x04, 1, 0, 0, 0, 0, 0, 0]).unwrap())
        .unwrap();
    node.process(&mut transport, &TestClock(1_000), &mut ());
    drain(&mut transport);

    // Candidate node ID 10 collides with fixed RPDO5 (0x18A) -> rejected!
    transport
        .store_received(CanFrame::new(0x7E5, &[0x11, 10, 0, 0, 0, 0, 0, 0]).unwrap())
        .unwrap();
    node.process(&mut transport, &TestClock(2_000), &mut ());
    let reply = drain(&transport)
        .into_iter()
        .find(|f| f.raw_id() == 0x7E4)
        .expect("LSS reply");
    assert_ne!(reply.data()[1], 0, "colliding node ID 10 must be rejected");

    // ResetCommunication keeps original node ID 1
    transport
        .store_received(NmtCommand::ResetCommunication.to_frame(0))
        .unwrap();
    node.process(&mut transport, &TestClock(3_000), &mut ());
    node.process(&mut transport, &TestClock(4_000), &mut ());
    assert_eq!(node.node_id(), NodeId::new(1).unwrap());
}

// ============================================================================
// 4. Review regressions (EMCY collisions/inhibit/EDS, static PDO check,
//    sparse 0x1016 + explicit 0x1200, single-write PDO disable+retarget)
// ============================================================================

object_dictionary! {
    pub struct EmcyReviewOd {
        [0x1000] device_type: u32 = 0x0000_0191, ro;
        [0x1001] error_register: u8 = 0, ro;
        [0x1014] cob_id_emcy: u32 = 0x80, rw;
        [0x1015] inhibit_time_emcy: u16 = 0, rw;
        [0x1016] hb_consumers: array<u32, 2>, rw;
    }
}

#[test]
fn emcy_cob_id_collision_and_disable_discards_queued_frames() {
    let od = EmcyReviewOd::new();
    let mut node = EmcyReviewOdNode::new(NodeConfig::from_od(&od, NodeId::new(1).unwrap()), od);
    let mut transport = MailboxTransport::<32, 32>::new();
    node.process(&mut transport, &TestClock(0), &mut ());
    drain(&mut transport);

    // Monitor node 5 on 0x1016:1 (heartbeat COB-ID 0x705)
    node.write_local(0x1016, 1, &((5u32 << 16) | 200).to_le_bytes())
        .unwrap();

    // Disable EMCY first (0x8000_0081), then verify every colliding COB-ID is rejected
    node.write_local(0x1014, 0, &0x8000_0081u32.to_le_bytes())
        .unwrap();
    for bad in [
        0x581u32, // default SDO TX
        0x601,    // default SDO RX
        0x701,    // own heartbeat
        0x7E4,    // LSS TX
        0x7E5,    // LSS RX
        0x705,    // monitored HB producer 5
    ] {
        assert_eq!(
            node.write_local(0x1014, 0, &bad.to_le_bytes()),
            Err(LocalWriteError::Abort(AbortCode::ParameterIncompatibility.into())),
            "EMCY must reject colliding COB-ID {bad:#X}"
        );
    }

    // Re-enable on 0x081, queue an EMCY, then disable 0x1014 before process() -> must NOT send
    node.write_local(0x1014, 0, &0x0000_0081u32.to_le_bytes())
        .unwrap();
    node.set_error(0x1000, error_register::GENERIC, &[]);
    node.write_local(0x1014, 0, &0x8000_0081u32.to_le_bytes())
        .unwrap();
    node.process(&mut transport, &TestClock(1_000), &mut ());
    assert!(
        drain(&transport).is_empty(),
        "EMCY queued before disable must not be transmitted"
    );
}

#[test]
fn emcy_inhibit_time_1015_spaces_consecutive_frames() {
    let od = EmcyReviewOd::new();
    let mut node = EmcyReviewOdNode::new(NodeConfig::from_od(&od, NodeId::new(1).unwrap()), od);
    let mut transport = MailboxTransport::<32, 32>::new();
    node.process(&mut transport, &TestClock(0), &mut ());
    drain(&mut transport);

    // 100 * 100us = 10ms inhibit interval
    node.write_local(0x1015, 0, &100u16.to_le_bytes()).unwrap();

    node.set_error(0x3000, error_register::VOLTAGE, &[]);
    node.set_error(0x4000, error_register::TEMPERATURE, &[]);

    // At t = 1_000: only the first EMCY goes out
    node.process(&mut transport, &TestClock(1_000), &mut ());
    let f1 = drain(&transport);
    assert_eq!(f1.len(), 1);
    assert_eq!(f1[0].raw_id(), 0x081);

    // At t = 10_999 (9.999ms later): still inhibited
    node.process(&mut transport, &TestClock(10_999), &mut ());
    assert!(drain(&transport).is_empty());

    // At t = 11_000 (10ms later): second EMCY goes out
    node.process(&mut transport, &TestClock(11_000), &mut ());
    let f2 = drain(&transport);
    assert_eq!(f2.len(), 1);
    assert_eq!(f2[0].raw_id(), 0x081);
}

canopen_derive::object_dictionary_from_eds! {
    pub struct EdsEmcyOd = "tests/test_emcy.eds";
}

#[test]
fn eds_import_1014_nodeid_expression_keeps_emcy_enabled() {
    let od = EdsEmcyOd::new();
    let mut node = EdsEmcyOdNode::new(NodeConfig::from_od(&od, NodeId::new(1).unwrap()), od);
    let mut transport = MailboxTransport::<32, 32>::new();
    node.process(&mut transport, &TestClock(0), &mut ());
    drain(&mut transport);

    let mut buf = [0u8; 4];
    node.read_local(0x1014, 0, &mut buf).unwrap();
    assert_eq!(u32::from_le_bytes(buf), 0x81);

    node.set_error(0x1000, error_register::GENERIC, &[]);
    node.process(&mut transport, &TestClock(1_000), &mut ());
    let frames = drain(&transport);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].raw_id(), 0x081);
}

#[test]
#[should_panic(expected = "initial PDO mapping")]
fn node_new_panics_on_invalid_static_rpdo_mapping_1001() {
    use canopen_core::comm::{
        CobIdSource, CommDefaults, ErrorRegisterDefault, FixedCommStorage, MappingKindDefault,
        PdoComm, PdoDefault,
    };
    use canopen_core::od::{ObjectDictionary, OdEntryMeta, OdError};
    use canopen_core::pdo::{PdoMapping, PdoNumber, TransmissionType};

    struct BadRpdo1001Od;
    static BAD_MAP: &[PdoMapping] = &[PdoMapping {
        index: 0x1001,
        subindex: 0,
        bit_length: 8,
    }];
    static BAD_RPDO: &[PdoDefault] = &[PdoDefault {
        number: PdoNumber::of::<1>(),
        comm: PdoComm {
            cob: CobIdSource::NodeRelative {
                base: 0x200,
                flags: 0,
            },
            transmission_type: TransmissionType::EventDriven,
            inhibit_100us: 0,
            timer_ms: 0,
            sync_start: 0,
        },
        mapping: BAD_MAP,
        kind: MappingKindDefault::Immutable,
    }];
    impl ObjectDictionary for BadRpdo1001Od {
        type Comm = FixedCommStorage<0, 1, 0, 0, 1>;
        const COMM_DEFAULTS: CommDefaults = CommDefaults {
            error_register: Some(ErrorRegisterDefault { pdo_mappable: true }),
            rpdos: BAD_RPDO,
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
    let _node: canopen_core::node::Node<BadRpdo1001Od, 0, 1> = canopen_core::node::Node::new(
        NodeConfig::from_od(&BadRpdo1001Od, NodeId::new(1).unwrap()),
        BadRpdo1001Od,
    );
}

object_dictionary! {
    pub struct SparseHbAnd1200Od {
        [0x1000] device_type: u32 = 0x0000_0191, ro;
        [0x1016] hb_consumers: record {
            [1] c1: u32 = 0, rw;
            [3] c3: u32 = 0x0005_00C8, ro;
        };
        [0x1200] default_sdo: record {
            [1] cob_rx: u32 = 0x600, ro;
            [2] cob_tx: u32 = 0x580, ro;
        };
    }
}

#[test]
fn sparse_1016_and_explicit_1200_preserve_declared_presence_and_access() {
    let od = SparseHbAnd1200Od::new();
    let mut node =
        SparseHbAnd1200OdNode::new(NodeConfig::from_od(&od, NodeId::new(1).unwrap()), od);
    let mut transport = MailboxTransport::<32, 32>::new();
    node.process(&mut transport, &TestClock(0), &mut ());
    drain(&mut transport);

    // 0x1016:2 was NOT declared -> NotFound on read_local & SDO SubindexNotFound
    let mut buf = [0u8; 4];
    assert!(node.read_local(0x1016, 2, &mut buf).is_err());
    let resp = sdo_download(
        0x601,
        0x581,
        [0x40, 0x16, 0x10, 0x02, 0, 0, 0, 0],
        &mut transport,
        |t| node.process(t, &TestClock(1_000), &mut ()),
    );
    assert_eq!(abort_code(&resp), AbortCode::SubindexNotFound as u32);

    // 0x1016:3 is ro -> readable, SDO download aborts ReadOnlyObject
    node.read_local(0x1016, 3, &mut buf).unwrap();
    assert_eq!(u32::from_le_bytes(buf), 0x0005_00C8);
    let resp = sdo_download(
        0x601,
        0x581,
        [0x23, 0x16, 0x10, 0x03, 0, 0, 0, 0],
        &mut transport,
        |t| node.process(t, &TestClock(2_000), &mut ()),
    );
    assert_eq!(abort_code(&resp), AbortCode::ReadOnlyObject as u32);

    // 0x1016:1 is rw -> accepts SDO download
    let resp = sdo_download(
        0x601,
        0x581,
        [0x23, 0x16, 0x10, 0x01, 0x64, 0x00, 0x02, 0x00],
        &mut transport,
        |t| node.process(t, &TestClock(3_000), &mut ()),
    );
    assert_eq!(resp.data()[0], 0x60);

    // Explicit 0x1200 is present and read-only with resolved COB-IDs
    node.read_local(0x1200, 0, &mut buf).unwrap();
    assert_eq!(buf[0], 2);
    node.read_local(0x1200, 1, &mut buf).unwrap();
    assert_eq!(u32::from_le_bytes(buf), 0x601);
    node.read_local(0x1200, 2, &mut buf).unwrap();
    assert_eq!(u32::from_le_bytes(buf), 0x581);
    let resp = sdo_download(
        0x601,
        0x581,
        [0x23, 0x00, 0x12, 0x01, 0x05, 0x06, 0x00, 0x00],
        &mut transport,
        |t| node.process(t, &TestClock(4_000), &mut ()),
    );
    assert_eq!(abort_code(&resp), AbortCode::ReadOnlyObject as u32);
}

#[test]
fn enabled_pdo_cannot_disable_and_retarget_in_one_write() {
    let od = RemapOd::new();
    let mut node = RemapOdNode::new(NodeConfig::from_od(&od, NodeId::new(1).unwrap()), od);
    let mut transport = MailboxTransport::<32, 32>::new();
    node.process(&mut transport, &TestClock(0), &mut ());
    drain(&mut transport);

    // TPDO1 is enabled on 0x181. Writing 0x8000_0199 tries to both disable AND change COB-ID -> abort 0x0609_0030!
    assert_eq!(
        node.write_local(0x1800, 1, &0x8000_0199u32.to_le_bytes()),
        Err(LocalWriteError::Abort(AbortCode::ValueRangeExceeded.into()))
    );
    let resp = sdo_download(
        0x601,
        0x581,
        [0x23, 0x00, 0x18, 0x01, 0x99, 0x01, 0x00, 0x80],
        &mut transport,
        |t| node.process(t, &TestClock(1_000), &mut ()),
    );
    assert_eq!(abort_code(&resp), AbortCode::ValueRangeExceeded as u32);
    // COB-ID remains 0x181 and enabled
    let mut buf = [0u8; 4];
    node.read_local(0x1800, 1, &mut buf).unwrap();
    assert_eq!(u32::from_le_bytes(buf), 0x0000_0181);
}

#[test]
fn emcy_relocation_uses_new_cob_id_for_queued_frames() {
    let od = EdsEmcyOd::new();
    let mut node = EdsEmcyOdNode::new(NodeConfig::from_od(&od, NodeId::new(1).unwrap()), od);
    let mut transport = MailboxTransport::<32, 32>::new();
    node.process(&mut transport, &TestClock(0), &mut ());
    drain(&mut transport);

    // Queue an EMCY while 0x1014 is at default 0x081, then relocate to 0x105 before TX
    node.set_error(0x3100, 0x01, &[0xDE, 0xAD]);
    node.write_local(0x1014, 0, &0x0000_0105u32.to_le_bytes()).unwrap();

    node.process(&mut transport, &TestClock(1_000), &mut ());
    let frames = drain(&mut transport);
    assert!(
        !frames.iter().any(|f| f.raw_id() == 0x081),
        "queued EMCY must not be transmitted on old COB-ID 0x081: {frames:?}"
    );
    assert!(
        frames.iter().any(|f| f.raw_id() == 0x105 && f.data()[0..2] == [0x00, 0x31]),
        "queued EMCY should transmit on relocated COB-ID 0x105: {frames:?}"
    );
}

object_dictionary! {
    pub struct SparseIdentityOd {
        [0x1000] device_type: u32 = 0x0000_0000, ro;
        [0x1018] identity: record {
            [1] vendor_id: u32 = 0x1122_3344, ro;
            [4] serial_number: u32 = 0xAABB_CCDD, ro;
        };
    }
}

#[test]
fn sparse_1018_identity_rejects_undeclared_subindices() {
    let od = SparseIdentityOd::new();
    let mut node =
        SparseIdentityOdNode::new(NodeConfig::from_od(&od, NodeId::new(1).unwrap()), od);
    let mut transport = MailboxTransport::<32, 32>::new();
    node.process(&mut transport, &TestClock(0), &mut ());
    drain(&mut transport);

    let mut buf = [0u8; 4];
    node.read_local(0x1018, 0, &mut buf).unwrap();
    assert_eq!(buf[0], 4);
    node.read_local(0x1018, 1, &mut buf).unwrap();
    assert_eq!(u32::from_le_bytes(buf), 0x1122_3344);
    node.read_local(0x1018, 4, &mut buf).unwrap();
    assert_eq!(u32::from_le_bytes(buf), 0xAABB_CCDD);

    // Undeclared subindices 2 and 3 must return NotFound locally and SubindexNotFound via SDO
    assert_eq!(node.read_local(0x1018, 2, &mut buf), Err(canopen_core::OdError::NotFound));
    assert_eq!(node.read_local(0x1018, 3, &mut buf), Err(canopen_core::OdError::NotFound));
    let resp = sdo_download(
        0x601,
        0x581,
        [0x40, 0x18, 0x10, 0x02, 0, 0, 0, 0],
        &mut transport,
        |t| node.process(t, &TestClock(1_000), &mut ()),
    );
    assert_eq!(abort_code(&resp), AbortCode::SubindexNotFound as u32);
    let resp = sdo_download(
        0x601,
        0x581,
        [0x23, 0x18, 0x10, 0x02, 0, 0, 0, 0],
        &mut transport,
        |t| node.process(t, &TestClock(2_000), &mut ()),
    );
    assert_eq!(abort_code(&resp), AbortCode::SubindexNotFound as u32);
}
