//! Generic CANopen monitor example using timed SDO transfers and raw frames.
//!
//! Run with `CAN_TRANSPORT=udp cargo run --example vcan_node` in one terminal
//! and `CAN_TRANSPORT=udp cargo run --example async_master` in another.

use canopen_core::can_router::SdoPort;
use canopen_core::cobid::{CobId, NodeId, ParsedCobId};
use canopen_core::nmt::{NmtCommand, NmtState};
use canopen_core::sdo::driver::{AsyncCan, NbCanAsync, SdoDriver, SdoError};
use canopen_core::time::Clock;
use canopen_core::transport::CanFrame;
use canopen_linux::{SocketcanTransport, UdpMulticastTransport};
use std::time::{Duration, Instant};

struct StdClock(Instant);

impl StdClock {
    fn new() -> Self {
        Self(Instant::now())
    }
}

impl Clock for StdClock {
    fn now_us(&self) -> u64 {
        self.0.elapsed().as_micros() as u64
    }
}

/// Minimal block_on executor (same pattern as sdo_helpers).
fn block_on<F: core::future::Future>(f: F) -> F::Output {
    use core::pin::pin;
    use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

    fn raw_waker() -> RawWaker {
        fn no_op(_: *const ()) {}
        fn clone(p: *const ()) -> RawWaker {
            RawWaker::new(p, &VTABLE)
        }
        const VTABLE: RawWakerVTable = RawWakerVTable::new(clone, no_op, no_op, no_op);
        RawWaker::new(core::ptr::null(), &VTABLE)
    }

    let waker = unsafe { Waker::from_raw(raw_waker()) };
    let mut cx = Context::from_waker(&waker);
    let mut f = pin!(f);

    loop {
        match f.as_mut().poll(&mut cx) {
            Poll::Ready(val) => return val,
            Poll::Pending => std::thread::sleep(Duration::from_micros(100)),
        }
    }
}

/// Receive one frame within the given time, including on a silent bus.
async fn receive_before<C: AsyncCan>(
    can: &mut C,
    deadline: Instant,
) -> Result<Option<CanFrame>, C::Error> {
    let mut receive = core::pin::pin!(can.receive());
    std::future::poll_fn(|cx| {
        if Instant::now() >= deadline {
            std::task::Poll::Ready(Ok(None))
        } else {
            std::future::Future::poll(receive.as_mut(), cx).map(|result| result.map(Some))
        }
    })
    .await
}

fn run_master<T: embedded_can::nb::Can<Frame = CanFrame>>(transport: T) {
    let clock = StdClock::new();
    let target = NodeId::new(1).unwrap();
    let sdo = SdoDriver::new(target);

    let mut can = NbCanAsync(transport);

    println!("=== Async CANopen Master ===\n");

    // Step 1: Wait for heartbeat (proves the node is alive)
    println!("[1] Waiting for heartbeat from node {}...", target.raw());
    let hb_result: Result<_, T::Error> = block_on(async {
        let deadline = Instant::now() + Duration::from_secs(5);
        while let Some(frame) = receive_before(&mut can, deadline).await? {
            if frame.raw_id() == CobId::heartbeat(target).raw() && frame.raw_dlc() == 1 {
                return Ok(Some(frame));
            }
        }
        Ok(None)
    });
    match hb_result {
        Ok(Some(frame)) => {
            let state = NmtState::from_heartbeat_byte(frame.data()[0]);
            println!("    Heartbeat received: {:?}", state);
        }
        Ok(None) => {
            eprintln!("    No heartbeat within 5s — is the node running?");
            return;
        }
        Err(e) => {
            eprintln!("    Transport error: {:?}", e);
            return;
        }
    }

    // Step 2: Send NMT Start (transition to Operational)
    println!("\n[2] Sending NMT Start...");
    let nmt_frame = NmtCommand::StartRemoteNode.to_frame(target.raw());
    block_on(async {
        can.transmit(&nmt_frame).await.unwrap();
    });
    std::thread::sleep(Duration::from_millis(200));

    // Step 3: Read device identity using timed SDO operations
    println!("\n[3] Reading device identity (SDO with 2s timeout)...");
    block_on(async {
        let timeout_us = 2_000_000; // 2 seconds

        // The SDO port filters the exact response COB-ID and buffers other traffic.
        {
            let mut port = SdoPort::new(&mut can, target);

            // Read device type (0x1000:0) with timeout
            let mut buf = [0u8; 4];
            match sdo
                .upload_timed(0x1000, 0, &mut buf, &mut port, timeout_us, &clock)
                .await
            {
                Ok(_) => println!("    Device Type: 0x{:08X}", u32::from_le_bytes(buf)),
                Err(SdoError::Timeout) => println!("    Device Type: TIMEOUT"),
                Err(e) => println!("    Device Type: error {:?}", e),
            }

            // Read vendor ID (0x1018:1)
            let mut buf = [0u8; 4];
            match sdo
                .upload_timed(0x1018, 1, &mut buf, &mut port, timeout_us, &clock)
                .await
            {
                Ok(_) => println!("    Vendor ID:   0x{:08X}", u32::from_le_bytes(buf)),
                Err(e) => println!("    Vendor ID:   error {:?}", e),
            }

            // Read product code (0x1018:2)
            match sdo
                .upload_timed(0x1018, 2, &mut buf, &mut port, timeout_us, &clock)
                .await
            {
                Ok(_) => println!("    Product:     0x{:08X}", u32::from_le_bytes(buf)),
                Err(e) => println!("    Product:     error {:?}", e),
            }

            // Read revision (0x1018:3)
            match sdo
                .upload_timed(0x1018, 3, &mut buf, &mut port, timeout_us, &clock)
                .await
            {
                Ok(_) => println!("    Revision:    0x{:08X}", u32::from_le_bytes(buf)),
                Err(e) => println!("    Revision:    error {:?}", e),
            }
            let mut heartbeat_count = 0;
            let mut pdo_count = 0;
            for frame in port.drain_overflow() {
                match CobId::new(frame.raw_id()).map(CobId::parse) {
                    Some(ParsedCobId::Heartbeat(_)) => heartbeat_count += 1,
                    Some(ParsedCobId::Tpdo { .. } | ParsedCobId::Rpdo { .. }) => pdo_count += 1,
                    _ => {}
                }
            }
            println!(
                "    (buffered during SDO: {heartbeat_count} heartbeats, {pdo_count} PDOs, {} frames dropped)",
                port.overflow_dropped()
            );
        }
    });

    // Step 4: Write and read back a value
    println!("\n[4] SDO write/read test...");
    block_on(async {
        let timeout_us = 2_000_000;
        let mut port = SdoPort::new(&mut can, target);

        // Write output1 = 0x42
        match sdo
            .download_timed(0x6200, 1, &[0x42], &mut port, timeout_us, &clock)
            .await
        {
            Ok(()) => println!("    Write 0x6200:1 = 0x42: OK"),
            Err(e) => println!("    Write 0x6200:1: error {:?}", e),
        }

        // Read back
        let mut buf = [0u8; 1];
        match sdo
            .upload_timed(0x6200, 1, &mut buf, &mut port, timeout_us, &clock)
            .await
        {
            Ok(_) => println!("    Read  0x6200:1 = 0x{:02X}", buf[0]),
            Err(e) => println!("    Read  0x6200:1: error {:?}", e),
        }
    });

    // Step 5: Demonstrate timeout handling (read from non-existent node)
    println!("\n[5] Timeout test (reading from non-existent node 99)...");
    let fake_target = NodeId::new(99).unwrap();
    let fake_sdo = SdoDriver::new(fake_target);
    block_on(async {
        let mut port = SdoPort::new(&mut can, fake_target);
        let start = Instant::now();
        match fake_sdo
            .upload_timed(0x1000, 0, &mut [0u8; 4], &mut port, 500_000, &clock)
            .await
        {
            Err(SdoError::Timeout) => {
                println!(
                    "    Timed out after {}ms (expected)",
                    start.elapsed().as_millis()
                );
            }
            other => println!("    Unexpected result: {:?}", other),
        }
    });

    // Step 6: Monitor heartbeats for a few seconds
    println!("\n[6] Monitoring heartbeats for 3 seconds...");
    let monitor_end = Instant::now() + Duration::from_secs(3);
    let mut last_state: Option<NmtState> = None;
    while Instant::now() < monitor_end {
        // Poll the transport for one frame at a time
        block_on(async {
            match receive_before(&mut can, monitor_end).await {
                Ok(Some(frame)) => {
                    if let Some(cob) = CobId::new(frame.raw_id()) {
                        match cob.parse() {
                            ParsedCobId::Heartbeat(node)
                                if node == target && frame.raw_dlc() == 1 =>
                            {
                                let state = NmtState::from_heartbeat_byte(frame.data()[0]);
                                if state != last_state {
                                    println!("    Node {} state: {:?}", node.raw(), state);
                                    last_state = state;
                                }
                            }
                            ParsedCobId::Tpdo { pdo_num, node } => {
                                println!(
                                    "    TPDO{} from node {}: {:02X?}",
                                    pdo_num,
                                    node.raw(),
                                    frame.data()
                                );
                            }
                            _ => {}
                        }
                    }
                }
                Err(_) | Ok(None) => {}
            }
        });
        std::thread::sleep(Duration::from_millis(10));
    }

    println!("\nDone!");
}

fn main() {
    let transport_type = std::env::var("CAN_TRANSPORT").unwrap_or("socketcan".into());

    match transport_type.as_str() {
        "udp" => {
            eprintln!("Async master on UDP multicast (239.74.163.2:43113)");
            let transport = UdpMulticastTransport::new(None, None)
                .expect("Failed to create UDP multicast transport");
            run_master(transport);
        }
        _ => {
            let iface = std::env::var("CAN_IFACE").unwrap_or("vcan0".into());
            eprintln!("Async master on {}", iface);
            let transport = SocketcanTransport::open(&iface).expect("Failed to open CAN interface");
            run_master(transport);
        }
    }
}
