//! Phase 2a.2 integration tests: SDO server inversion, `NodeHooks`, per-field
//! `RpdoDisposition`, streaming uploads with version checks (`const`/`versioned`/`snapshot`),
//! external objects (§7.4), and deferred SDO state machine (§8.3).

use canopen_core::sdo::{AbortCode, SdoAbort};
use canopen_core::{
    AbortReason, CanFrame, Chunk, Clock, EndDisposition, LocalWriteError, MailboxTransport,
    NodeConfig, NodeHooks, NodeId, ObjectId, OdError, ReadDisposition, RpdoDisposition,
    RpdoFieldReq, SdoCh, SdoOpState, SdoWriteReq, Stale, WriteDisposition,
};
use canopen_derive::object_dictionary;

struct TestClock(u64);
impl Clock for TestClock {
    fn now_us(&self) -> u64 {
        self.0
    }
}

fn drain(t: &mut MailboxTransport<64, 64>) -> Vec<CanFrame> {
    let mut out = Vec::new();
    while let Some(f) = t.next_to_transmit() {
        out.push(f);
    }
    out
}

fn abort_code(f: &CanFrame) -> u32 {
    assert_eq!(f.data()[0], 0x80, "expected SDO abort frame, got {f:?}");
    u32::from_le_bytes([f.data()[4], f.data()[5], f.data()[6], f.data()[7]])
}

fn sdo_tx(
    t: &mut MailboxTransport<64, 64>,
    req: [u8; 8],
    step: impl FnOnce(&mut MailboxTransport<64, 64>),
) -> Vec<CanFrame> {
    t.store_received(CanFrame::new(0x601, &req).unwrap()).unwrap();
    step(t);
    drain(t)
}

object_dictionary! {
    pub struct Phase2a2Od {
        [0x1000] device_type: u32 = 0x0000_0191, ro;
        [0x1017] heartbeat_ms: u16 = 0, rw;
        [0x2000] controlword: u16 = 0, rw, pdo;
        [0x2001] mode: u8 = 0, rw, pdo;
        [0x2002] target: i32 = 0, rw, pdo;
        [0x2010] versioned_blob: octet_string<32>, rw;
        [0x2011] snapshot_blob: octet_string<32>, rw, snapshot;
        [0x2012] const_blob: visible_string<16> = "FIXED_CONST_DATA", const;
        [0x1F50] program: record {
            [1] data: domain, rw, external;
        };

        rpdo[1](transmission_type = 255, deadline = 50ms) { controlword, mode, target };
    }
}

// ---- 1. on_sdo_write / on_sdo_read dispositions + stack isolation ----

struct DispositionHooks {
    sdo_write_calls: Vec<(u16, u8)>,
    sdo_read_calls: Vec<(u16, u8)>,
    write_disp: WriteDisposition,
    read_disp: ReadDisposition,
}

impl NodeHooks<Phase2a2Od> for DispositionHooks {
    fn on_sdo_write(
        &mut self,
        _od: &Phase2a2Od,
        _ch: SdoCh,
        req: &SdoWriteReq<'_>,
    ) -> WriteDisposition {
        self.sdo_write_calls.push((req.obj.index, req.obj.sub));
        self.write_disp
    }

    fn on_sdo_read(&mut self, _od: &Phase2a2Od, _ch: SdoCh, obj: ObjectId) -> ReadDisposition {
        self.sdo_read_calls.push((obj.index, obj.sub));
        self.read_disp
    }
}

#[test]
fn sdo_hooks_dispositions_and_stack_object_isolation() {
    let od = Phase2a2Od::new();
    let mut node = Phase2a2OdNode::new(NodeConfig::from_od(&od, NodeId::new(1).unwrap()), od);
    let mut t = MailboxTransport::<64, 64>::new();
    let mut hooks = DispositionHooks {
        sdo_write_calls: Vec::new(),
        sdo_read_calls: Vec::new(),
        write_disp: WriteDisposition::Handled,
        read_disp: ReadDisposition::Serve,
    };
    node.process(&mut t, &TestClock(0), &mut hooks);
    drain(&mut t);

    // Handled skips od.write while returning SDO OK (0x60)
    let frames = sdo_tx(&mut t, [0x2B, 0x00, 0x20, 0x00, 0x34, 0x12, 0, 0], |t| {
        node.process(t, &TestClock(1_000), &mut hooks);
    });
    assert_eq!(frames[0].data()[0], 0x60);
    assert_eq!(node.od().controlword, 0, "Handled must skip od.write");
    assert_eq!(hooks.sdo_write_calls, vec![(0x2000, 0)]);

    // Abort rejects write
    hooks.write_disp = WriteDisposition::Abort(SdoAbort::DATA_TRANSFER_DEVICE_STATE);
    let frames = sdo_tx(&mut t, [0x2B, 0x00, 0x20, 0x00, 0x34, 0x12, 0, 0], |t| {
        node.process(t, &TestClock(2_000), &mut hooks);
    });
    assert_eq!(abort_code(&frames[0]), AbortCode::DataTransferDeviceState as u32);

    // Stack objects (0x1017) never invoke on_sdo_write or on_sdo_read (RFC §5.3)
    hooks.sdo_write_calls.clear();
    hooks.sdo_read_calls.clear();
    hooks.read_disp = ReadDisposition::Abort(SdoAbort::GENERAL_ERROR);
    let frames = sdo_tx(&mut t, [0x2B, 0x17, 0x10, 0x00, 0x64, 0x00, 0, 0], |t| {
        node.process(t, &TestClock(3_000), &mut hooks);
    });
    assert_eq!(frames[0].data()[0], 0x60);
    let frames = sdo_tx(&mut t, [0x40, 0x17, 0x10, 0x00, 0, 0, 0, 0], |t| {
        node.process(t, &TestClock(4_000), &mut hooks);
    });
    assert_eq!(frames[0].data()[0] >> 5, 2); // upload response, not abort
    assert!(hooks.sdo_write_calls.is_empty());
    assert!(hooks.sdo_read_calls.is_empty());
}

// ---- 2. Per-field on_rpdo_write ----

struct RejectBadModeHooks;
impl NodeHooks<Phase2a2Od> for RejectBadModeHooks {
    fn on_rpdo_write(&mut self, _od: &Phase2a2Od, req: &RpdoFieldReq<'_>) -> RpdoDisposition {
        if req.obj == ObjectId::new(0x2001, 0) && req.data[0] == 0xFF {
            RpdoDisposition::Reject
        } else {
            RpdoDisposition::Commit
        }
    }
}

#[test]
fn per_field_rpdo_hook_rejects_one_field_leaves_others_writable_and_renews_deadline() {
    let od = Phase2a2Od::new();
    let mut cfg = NodeConfig::from_od(&od, NodeId::new(1).unwrap());
    cfg.auto_start = true;
    let mut node = Phase2a2OdNode::new(cfg, od);
    let mut t = MailboxTransport::<64, 64>::new();
    let mut hooks = RejectBadModeHooks;
    node.process(&mut t, &TestClock(0), &mut hooks);
    drain(&mut t);

    // Send RPDO1 (0x201): controlword=0x000F, mode=0xFF (rejected!), target=1000
    let mut payload = [0u8; 7];
    payload[0..2].copy_from_slice(&0x000Fu16.to_le_bytes());
    payload[2] = 0xFF;
    payload[3..7].copy_from_slice(&1000i32.to_le_bytes());
    t.store_received(CanFrame::new(0x201, &payload).unwrap()).unwrap();
    node.process(&mut t, &TestClock(10_000), &mut hooks);

    assert_eq!(node.od().controlword, 0x000F);
    assert_eq!(node.od().mode, 0, "rejected field must not be written");
    assert_eq!(node.od().target, 1000);
    assert!(!node.rpdo_deadline_expired(canopen_core::PdoNumber::new(1).unwrap()));
}

// ---- 3. Streaming uploads with version check (const / versioned / snapshot) ----

#[test]
fn streaming_upload_version_check_vs_const_and_snapshot() {
    let mut od = Phase2a2Od::new();
    let _ = od.versioned_blob.extend_from_slice(b"0123456789ABCDEF");
    let _ = od.snapshot_blob.extend_from_slice(b"AAAAAAAAAAAAAAAA");
    let mut node = Phase2a2OdNode::new(NodeConfig::from_od(&od, NodeId::new(1).unwrap()), od);
    let mut t = MailboxTransport::<64, 64>::new();
    node.process(&mut t, &TestClock(0), &mut ());
    drain(&mut t);

    // A) Versioned upload aborts with 0x0800_0020 if OD mutates mid-transfer
    let frames = sdo_tx(&mut t, [0x40, 0x10, 0x20, 0x00, 0, 0, 0, 0], |t| {
        node.process(t, &TestClock(1_000), &mut ());
    });
    assert_eq!(frames[0].data()[0], 0x41); // segmented initiate
    // First segment succeeds
    let frames = sdo_tx(&mut t, [0x60, 0, 0, 0, 0, 0, 0, 0], |t| {
        node.process(t, &TestClock(2_000), &mut ());
    });
    assert_eq!(&frames[0].data()[1..8], b"0123456");
    // Mutate OD via od_mut() -> bumps od_version
    node.od_mut().controlword = 7;
    // Next segment must abort 0x0800_0020 (DataTransferError)
    let frames = sdo_tx(&mut t, [0x70, 0, 0, 0, 0, 0, 0, 0], |t| {
        node.process(t, &TestClock(3_000), &mut ());
    });
    assert_eq!(abort_code(&frames[0]), AbortCode::DataTransferError as u32);

    // B) Const upload survives mid-transfer OD mutations
    let frames = sdo_tx(&mut t, [0x40, 0x12, 0x20, 0x00, 0, 0, 0, 0], |t| {
        node.process(t, &TestClock(4_000), &mut ());
    });
    assert_eq!(frames[0].data()[0], 0x41);
    node.od_mut().controlword = 8;
    let frames = sdo_tx(&mut t, [0x60, 0, 0, 0, 0, 0, 0, 0], |t| {
        node.process(t, &TestClock(5_000), &mut ());
    });
    assert_eq!(&frames[0].data()[1..8], b"FIXED_C");

    // C) Snapshot upload copies at initiate and ignores subsequent mutations to the same field
    let frames = sdo_tx(&mut t, [0x40, 0x11, 0x20, 0x00, 0, 0, 0, 0], |t| {
        node.process(t, &TestClock(6_000), &mut ());
    });
    assert_eq!(frames[0].data()[0], 0x41);
    {
        let mut g = node.od_mut();
        g.snapshot_blob.clear();
        let _ = g.snapshot_blob.extend_from_slice(b"BBBBBBBBBBBBBBBB");
    }
    let frames = sdo_tx(&mut t, [0x60, 0, 0, 0, 0, 0, 0, 0], |t| {
        node.process(t, &TestClock(7_000), &mut ());
    });
    assert_eq!(&frames[0].data()[1..8], b"AAAAAAA");
}

// ---- 4. External objects (§7.4) ----

struct ExternalFlashHooks {
    image: Vec<u8>,
    version: u32,
    written: Vec<u8>,
    fail_begin: bool,
    defer_end: bool,
    aborts: Vec<(ObjectId, AbortReason)>,
}

impl NodeHooks<Phase2a2Od> for ExternalFlashHooks {
    fn external_read(
        &mut self,
        _ch: SdoCh,
        _obj: ObjectId,
        offset: u32,
        buf: &mut [u8],
    ) -> Result<Chunk, SdoAbort> {
        let total = self.image.len();
        let off = (offset as usize).min(total);
        let n = (total - off).min(buf.len());
        buf[..n].copy_from_slice(&self.image[off..off + n]);
        Ok(Chunk {
            len: n,
            total: Some(total as u32),
            version: self.version,
        })
    }

    fn external_begin(
        &mut self,
        _ch: SdoCh,
        _obj: ObjectId,
        _total: Option<u32>,
    ) -> Result<(), SdoAbort> {
        if self.fail_begin {
            return Err(SdoAbort::DATA_TRANSFER_DEVICE_STATE);
        }
        self.written.clear();
        Ok(())
    }

    fn external_data(
        &mut self,
        _ch: SdoCh,
        _obj: ObjectId,
        _offset: u32,
        data: &[u8],
    ) -> Result<(), SdoAbort> {
        self.written.extend_from_slice(data);
        Ok(())
    }

    fn external_end(
        &mut self,
        _ch: SdoCh,
        _obj: ObjectId,
        _crc_ok: bool,
    ) -> EndDisposition {
        if self.defer_end {
            EndDisposition::Defer
        } else {
            EndDisposition::Commit
        }
    }

    fn external_abort(&mut self, _ch: SdoCh, obj: ObjectId, why: AbortReason) {
        self.aborts.push((obj, why));
    }
}

#[test]
fn external_object_streaming_read_and_write_transaction_lifecycle() {
    let od = Phase2a2Od::new();
    let mut node = Phase2a2OdNode::new(NodeConfig::from_od(&od, NodeId::new(1).unwrap()), od);
    let mut t = MailboxTransport::<64, 64>::new();
    let mut hooks = ExternalFlashHooks {
        image: (0..1000u32).map(|i| (i & 0xFF) as u8).collect(),
        version: 1,
        written: Vec::new(),
        fail_begin: false,
        defer_end: false,
        aborts: Vec::new(),
    };
    node.process(&mut t, &TestClock(0), &mut hooks);
    drain(&mut t);

    // read_local / write_local refuse external objects (RFC §7.4)
    let mut tmp = [0u8; 8];
    assert_eq!(
        node.read_local(0x1F50, 1, &mut tmp),
        Err(OdError::Abort(SdoAbort::UNSUPPORTED_ACCESS))
    );
    assert_eq!(
        node.write_local(0x1F50, 1, &[1, 2, 3, 4]),
        Err(LocalWriteError::Abort(SdoAbort::UNSUPPORTED_ACCESS))
    );

    // Streaming read > 889 bytes (1000 bytes) via segmented upload
    let frames = sdo_tx(&mut t, [0x40, 0x50, 0x1F, 0x01, 0, 0, 0, 0], |t| {
        node.process(t, &TestClock(1_000), &mut hooks);
    });
    assert_eq!(frames[0].data()[0], 0x41);
    assert_eq!(u32::from_le_bytes(frames[0].data()[4..8].try_into().unwrap()), 1000);
    let mut received = Vec::new();
    let mut toggle = false;
    loop {
        let cmd = 0x60 | if toggle { 0x10 } else { 0 };
        let frames = sdo_tx(&mut t, [cmd, 0, 0, 0, 0, 0, 0, 0], |t| {
            node.process(t, &TestClock(2_000), &mut hooks);
        });
        let b0 = frames[0].data()[0];
        let n = ((b0 >> 1) & 0x07) as usize;
        let last = (b0 & 0x01) != 0;
        received.extend_from_slice(&frames[0].data()[1..1 + (7 - n)]);
        toggle = !toggle;
        if last {
            break;
        }
    }
    assert_eq!(received, hooks.image);

    // external_begin failure opens no transaction -> no external_abort
    hooks.fail_begin = true;
    let frames = sdo_tx(&mut t, [0x23, 0x50, 0x1F, 0x01, 1, 2, 3, 4], |t| {
        node.process(t, &TestClock(3_000), &mut hooks);
    });
    assert_eq!(abort_code(&frames[0]), AbortCode::DataTransferDeviceState as u32);
    assert!(hooks.aborts.is_empty());

    // Deferred external_end + worker release queues external_abort(Rejected) on next process
    hooks.fail_begin = false;
    hooks.defer_end = true;
    let frames = sdo_tx(&mut t, [0x23, 0x50, 0x1F, 0x01, 0xAA, 0xBB, 0xCC, 0xDD], |t| {
        node.process(t, &TestClock(4_000), &mut hooks);
    });
    assert!(frames.is_empty());
    assert_eq!(hooks.written, vec![0xAA, 0xBB, 0xCC, 0xDD]);
    let claimed = node.take_deferred(SdoCh(0)).expect("deferred op");
    node.release(claimed).unwrap();
    // Next process delivers external_abort(Rejected) once and sends 0x0800_0020
    node.process(&mut t, &TestClock(5_000), &mut hooks);
    let frames = drain(&mut t);
    assert_eq!(abort_code(&frames[0]), AbortCode::DataTransferError as u32);
    assert_eq!(
        hooks.aborts,
        vec![(ObjectId::new(0x1F50, 1), AbortReason::Rejected)]
    );
}

// ---- 5. Deferred SDO state table (§8.3) ----

struct DeferAllHooks;
impl NodeHooks<Phase2a2Od> for DeferAllHooks {
    fn on_sdo_write(
        &mut self,
        _od: &Phase2a2Od,
        _ch: SdoCh,
        _req: &SdoWriteReq<'_>,
    ) -> WriteDisposition {
        WriteDisposition::Defer
    }

    fn on_sdo_read(&mut self, _od: &Phase2a2Od, _ch: SdoCh, _obj: ObjectId) -> ReadDisposition {
        ReadDisposition::Defer
    }
}

#[test]
fn deferred_sdo_coalescing_draining_slot_preservation_and_reset_staleness() {
    let od = Phase2a2Od::new();
    let mut node = Phase2a2OdNode::new(NodeConfig::from_od(&od, NodeId::new(1).unwrap()), od);
    let mut t = MailboxTransport::<64, 64>::new();
    let mut hooks = DeferAllHooks;
    node.process(&mut t, &TestClock(0), &mut hooks);
    drain(&mut t);

    // 1. Deferred write: Unclaimed -> identical retry coalesces -> Claimed -> complete -> reply
    let req = [0x2B, 0x00, 0x20, 0x00, 0x11, 0x22, 0, 0];
    let frames = sdo_tx(&mut t, req, |t| node.process(t, &TestClock(1_000), &mut hooks));
    assert!(frames.is_empty());
    assert_eq!(node.sdo_op_state(SdoCh(0)), Some(SdoOpState::Unclaimed));

    // Identical retry sets sticky retried and stays Unclaimed
    let frames = sdo_tx(&mut t, req, |t| node.process(t, &TestClock(2_000), &mut hooks));
    assert!(frames.is_empty());
    assert!(node.take_sdo_retried(SdoCh(0)));
    assert_eq!(node.sdo_op_state(SdoCh(0)), Some(SdoOpState::Unclaimed));

    // Inactivity timeout is suspended while Unclaimed (> 10s elapsed)
    node.process(&mut t, &TestClock(20_000_000), &mut hooks);
    assert!(drain(&mut t).is_empty());
    assert_eq!(node.sdo_op_state(SdoCh(0)), Some(SdoOpState::Unclaimed));

    // Claim & verify data
    let claimed = node.take_deferred(SdoCh(0)).unwrap();
    assert_eq!(node.claimed_data(&claimed).unwrap(), &[0x11, 0x22]);
    assert!(!node.is_cancelled(&claimed));

    // Complete -> ResponseReady -> flushed on next process -> Idle
    node.complete_sdo(claimed, Ok(())).unwrap();
    assert_eq!(node.sdo_op_state(SdoCh(0)), Some(SdoOpState::ResponseReady));
    node.process(&mut t, &TestClock(20_001_000), &mut hooks);
    let frames = drain(&mut t);
    assert_eq!(frames[0].data()[0], 0x60);
    assert_eq!(node.sdo_op_state(SdoCh(0)), Some(SdoOpState::Idle));

    // 2. Claimed + other initiate -> Draining with busy abort; completing Draining preserves busy abort (Invariant 9)
    let frames = sdo_tx(&mut t, req, |t| node.process(t, &TestClock(21_000_000), &mut hooks));
    assert!(frames.is_empty());
    let claimed = node.take_deferred(SdoCh(0)).unwrap();

    // Send a different initiate while Claimed (with full TX or normal TX):
    // First test with a different initiate -> busy abort 0x0800_0022 for NEW mux (0x2001:0)
    let other_req = [0x2F, 0x01, 0x20, 0x00, 0x05, 0, 0, 0];
    let frames = sdo_tx(&mut t, other_req, |t| {
        node.process(t, &TestClock(21_001_000), &mut hooks);
    });
    assert_eq!(abort_code(&frames[0]), AbortCode::DataTransferDeviceState as u32);
    assert_eq!(u16::from_le_bytes([frames[0].data()[1], frames[0].data()[2]]), 0x2001);
    assert_eq!(node.sdo_op_state(SdoCh(0)), Some(SdoOpState::Draining));
    assert!(node.is_cancelled(&claimed));

    // Worker completes late -> result dropped, state returns to Idle, no second reply
    node.complete_sdo(claimed, Ok(())).unwrap();
    assert_eq!(node.sdo_op_state(SdoCh(0)), Some(SdoOpState::Idle));
    node.process(&mut t, &TestClock(21_002_000), &mut hooks);
    assert!(drain(&mut t).is_empty());

    // 3. Deferred Read: worker updates OD then completes -> server serves fresh value
    let read_req = [0x40, 0x00, 0x20, 0x00, 0, 0, 0, 0];
    let frames = sdo_tx(&mut t, read_req, |t| {
        node.process(t, &TestClock(22_000_000), &mut hooks);
    });
    assert!(frames.is_empty());
    let claimed = node.take_deferred(SdoCh(0)).unwrap();
    node.od_mut().controlword = 0xBEEF;
    node.complete_sdo(claimed, Ok(())).unwrap();
    node.process(&mut t, &TestClock(22_001_000), &mut hooks);
    let frames = drain(&mut t);
    assert_eq!(frames[0].data()[0], 0x4B); // 2-byte expedited upload
    assert_eq!(u16::from_le_bytes([frames[0].data()[4], frames[0].data()[5]]), 0xBEEF);

    // 4. Client abort with mux 0x0000:00 (python-canopen style) cancels Claimed -> Draining
    let frames = sdo_tx(&mut t, req, |t| node.process(t, &TestClock(23_000_000), &mut hooks));
    assert!(frames.is_empty());
    let claimed = node.take_deferred(SdoCh(0)).unwrap();
    let abort_0000 = [0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x05];
    let frames = sdo_tx(&mut t, abort_0000, |t| {
        node.process(t, &TestClock(23_001_000), &mut hooks);
    });
    assert!(frames.is_empty());
    assert!(node.is_cancelled(&claimed));
    assert_eq!(node.sdo_op_state(SdoCh(0)), Some(SdoOpState::Draining));

    // 5. Reset makes ClaimedSdo stale (is_cancelled == true, complete_sdo -> Err(Stale))
    node.request_reset(canopen_core::ResetType::Communication);
    node.process(&mut t, &TestClock(23_002_000), &mut hooks);
    drain(&mut t);
    assert!(node.is_cancelled(&claimed));
    assert_eq!(node.complete_sdo(claimed, Ok(())), Err(Stale));
}

// ---- 6. Regressions from Phase 2a.2 review ----

#[test]
fn deferred_block_snapshot_upload_serves_fresh_snapshot_not_prior_download() {
    let mut od = Phase2a2Od::new();
    let _ = od.snapshot_blob.extend_from_slice(b"SNAP_DATA_123456");
    let mut node = Phase2a2OdNode::new(NodeConfig::from_od(&od, NodeId::new(1).unwrap()), od);
    let mut t = MailboxTransport::<64, 64>::new();
    node.process(&mut t, &TestClock(0), &mut ());
    drain(&mut t);

    // 1. Seed SdoServer::buf via a segmented download to 0x2010
    let _ = sdo_tx(&mut t, [0x21, 0x10, 0x20, 0x00, 14, 0, 0, 0], |t| {
        node.process(t, &TestClock(1_000), &mut ());
    });
    let _ = sdo_tx(&mut t, [0x00, b'P', b'O', b'I', b'S', b'O', b'N', b'1'], |t| {
        node.process(t, &TestClock(2_000), &mut ());
    });
    let _ = sdo_tx(&mut t, [0x11, b'P', b'O', b'I', b'S', b'O', b'N', b'2'], |t| {
        node.process(t, &TestClock(3_000), &mut ());
    });

    // 2. Initiate deferred block upload of snapshot object 0x2011:0
    let mut hooks = DeferAllHooks;
    let frames = sdo_tx(&mut t, [0xA4, 0x11, 0x20, 0x00, 4, 0, 0, 0], |t| {
        node.process(t, &TestClock(4_000), &mut hooks);
    });
    assert!(frames.is_empty());
    let claimed = node.take_deferred(SdoCh(0)).unwrap();
    node.complete_sdo(claimed, Ok(())).unwrap();
    node.process(&mut t, &TestClock(5_000), &mut hooks);
    let frames = drain(&mut t);
    assert_eq!(frames[0].data()[0] >> 5, 6); // block upload initiate response

    // Mutate snapshot_blob after completion; snapshot must serve the value captured at completion!
    {
        let mut g = node.od_mut();
        g.snapshot_blob.clear();
        let _ = g.snapshot_blob.extend_from_slice(b"LATER_MUTATED___");
    }

    // Start block upload -> must stream "SNAP_DATA_123456", never "POISON1..."
    let frames = sdo_tx(&mut t, [0xA3, 0, 0, 0, 0, 0, 0, 0], |t| {
        node.process(t, &TestClock(6_000), &mut hooks);
    });
    assert!(!frames.is_empty());
    assert_eq!(&frames[0].data()[1..8], b"SNAP_DA");
    assert_eq!(&frames[1].data()[1..8], b"TA_1234");
    assert_eq!(&frames[2].data()[1..3], b"56");
}

#[test]
fn deferred_segmented_upload_at_high_uptime_does_not_immediately_timeout() {
    let mut od = Phase2a2Od::new();
    let _ = od.versioned_blob.extend_from_slice(b"HELLO_WORLD_1234");
    let mut node = Phase2a2OdNode::new(NodeConfig::from_od(&od, NodeId::new(1).unwrap()), od);
    let mut t = MailboxTransport::<64, 64>::new();
    let mut hooks = DeferAllHooks;
    node.process(&mut t, &TestClock(0), &mut hooks);
    drain(&mut t);

    // At 20 seconds uptime, initiate deferred segmented upload of 0x2010:0
    let frames = sdo_tx(&mut t, [0x40, 0x10, 0x20, 0x00, 0, 0, 0, 0], |t| {
        node.process(t, &TestClock(20_000_000), &mut hooks);
    });
    assert!(frames.is_empty());
    let claimed = node.take_deferred(SdoCh(0)).unwrap();
    node.complete_sdo(claimed, Ok(())).unwrap();
    node.process(&mut t, &TestClock(20_000_500), &mut hooks);
    let frames = drain(&mut t);
    assert_eq!(frames[0].data()[0], 0x41); // segmented upload initiate

    // Segment request arrives 1 ms later -> must NOT abort with SdoProtocolTimeout!
    let frames = sdo_tx(&mut t, [0x60, 0, 0, 0, 0, 0, 0, 0], |t| {
        node.process(t, &TestClock(20_001_500), &mut hooks);
    });
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data()[0] >> 5, 0); // upload segment response
    assert_eq!(&frames[0].data()[1..8], b"HELLO_W");
}

object_dictionary! {
    pub struct OversizedSnapOd {
        [0x1000] device_type: u32 = 0, ro;
        [0x2000] big_snap: octet_string<900>, rw, snapshot;
    }
}

#[test]
fn oversized_snapshot_upload_aborts_out_of_memory_without_panicking() {
    let mut od = OversizedSnapOd::new();
    let _ = od.big_snap.resize(900, 0x5A);
    let mut node =
        OversizedSnapOdNode::new(NodeConfig::from_od(&od, NodeId::new(1).unwrap()), od);
    let mut t = MailboxTransport::<64, 64>::new();
    node.process(&mut t, &TestClock(0), &mut ());
    drain(&mut t);

    // Block upload of 900-byte snapshot (> 889 B DL_BUF) must cleanly abort OutOfMemory
    let frames = sdo_tx(&mut t, [0xA4, 0x00, 0x20, 0x00, 127, 0, 0, 0], |t| {
        node.process(t, &TestClock(1_000), &mut ());
    });
    assert_eq!(abort_code(&frames[0]), AbortCode::OutOfMemory as u32);

    // Segmented upload of 900-byte snapshot must also cleanly abort OutOfMemory
    let frames = sdo_tx(&mut t, [0x40, 0x00, 0x20, 0x00, 0, 0, 0, 0], |t| {
        node.process(t, &TestClock(2_000), &mut ());
    });
    assert_eq!(abort_code(&frames[0]), AbortCode::OutOfMemory as u32);
}

#[test]
fn superseded_block_upload_discards_refused_segment_on_one_frame_tx() {
    let mut od = Phase2a2Od::new();
    let _ = od.versioned_blob.extend_from_slice(b"0123456789ABCDEF0123456789AB");
    let mut node = Phase2a2OdNode::new(NodeConfig::from_od(&od, NodeId::new(1).unwrap()), od);
    // 1-frame TX queue so block upload segment 2 is refused and retained in block_frame
    let mut t = MailboxTransport::<1, 16>::new();
    node.process(&mut t, &TestClock(0), &mut ());
    let _ = t.next_to_transmit(); // drain boot-up

    // Initiate + start block upload of 0x2010:0 (28 bytes = 4 segments)
    t.store_received(CanFrame::new(0x601, &[0xA4, 0x10, 0x20, 0x00, 4, 0, 0, 0]).unwrap())
        .unwrap();
    node.process(&mut t, &TestClock(1_000), &mut ());
    let _ = t.next_to_transmit(); // drain block initiate response

    t.store_received(CanFrame::new(0x601, &[0xA3, 0, 0, 0, 0, 0, 0, 0]).unwrap())
        .unwrap();
    node.process(&mut t, &TestClock(2_000), &mut ());
    // Segment 1 filled the 1-frame TX queue; segment 2 was refused and stored in block_frame
    let seg1 = t.next_to_transmit().expect("segment 1");
    assert_eq!(seg1.data()[0], 1);

    // Now replace the block upload with an expedited upload of 0x1000:0
    t.store_received(CanFrame::new(0x601, &[0x40, 0x00, 0x10, 0x00, 0, 0, 0, 0]).unwrap())
        .unwrap();
    node.process(&mut t, &TestClock(3_000), &mut ());
    let reply = t.next_to_transmit().expect("expedited upload reply");
    assert_eq!(reply.data()[0], 0x43); // expedited 4-byte upload of 0x1000:0

    // Next poll must NOT emit the retained segment 2 from the superseded block upload!
    node.process(&mut t, &TestClock(4_000), &mut ());
    assert!(
        t.next_to_transmit().is_none(),
        "stale block segment must not be transmitted after replacement upload"
    );
}
