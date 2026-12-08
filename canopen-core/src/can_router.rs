#![allow(deprecated)]

//! Filtered views over an async CAN transport.
//!
//! [`SdoPort`] routes by the exact target SDO response COB-ID and remains safe.
//! [`HeartbeatPort`], however, classifies heartbeat traffic
//! from the CiA 301 predefined ranges. That is only a heuristic suitable for
//! generic monitoring: custom PDOs may use IDs inside or outside those ranges.
//! EDS-aware applications must use the generated device codec over raw frames
//! (normally distributed by `bus::SharedCanBus`) instead.

use crate::cobid::{CobId, NodeId, ParsedCobId};
use crate::sdo::driver::AsyncCan;
use crate::transport::CanFrame;

/// A filtered async CAN port for SDO communication with a specific node.
///
/// Implements `AsyncCan` by forwarding transmit to the underlying transport
/// and only yielding SDO response frames for the target node. Non-matching
/// frames are stored in a shared overflow buffer for other consumers.
pub struct SdoPort<'a, T: AsyncCan> {
    transport: &'a mut T,
    response_cob: u16,
    /// Frames that didn't match our filter — caller can drain these.
    pub overflow: heapless::Vec<CanFrame, 16>,
    overflow_dropped: u32,
}

impl<'a, T: AsyncCan> SdoPort<'a, T> {
    pub fn new(transport: &'a mut T, target: NodeId) -> Self {
        Self {
            transport,
            response_cob: CobId::sdo_tx(target).raw(),
            overflow: heapless::Vec::new(),
            overflow_dropped: 0,
        }
    }

    /// Take the overflow frames (non-SDO frames received during SDO
    /// transfers), leaving the buffer empty. Call this after each SDO
    /// operation to process heartbeats, PDOs, etc.
    pub fn drain_overflow(&mut self) -> heapless::Vec<CanFrame, 16> {
        core::mem::take(&mut self.overflow)
    }

    /// Frames lost because the 16-frame overflow buffer was full. The buffer
    /// keeps the oldest frames; newer ones are counted here.
    pub fn overflow_dropped(&self) -> u32 {
        self.overflow_dropped
    }

    pub fn clear_overflow(&mut self) {
        self.overflow.clear();
    }
}

impl<T: AsyncCan> AsyncCan for SdoPort<'_, T> {
    type Error = T::Error;

    async fn transmit(&mut self, frame: &CanFrame) -> Result<(), Self::Error> {
        self.transport.transmit(frame).await
    }

    async fn receive(&mut self) -> Result<CanFrame, Self::Error> {
        loop {
            let frame = self.transport.receive().await?;
            if frame.raw_id() == self.response_cob {
                return Ok(frame);
            }
            // Buffer non-matching frames for other consumers
            if self.overflow.push(frame).is_err() {
                self.overflow_dropped = self.overflow_dropped.saturating_add(1);
            }
        }
    }
}

/// A filtered async CAN port that only yields heartbeat frames.
#[deprecated(note = "predefined-range heuristic; use raw frames and exact device configuration")]
pub struct HeartbeatPort<'a, T: AsyncCan> {
    transport: &'a mut T,
    /// Optional: only accept heartbeats from this node. None = all nodes.
    filter_node: Option<NodeId>,
    pub overflow: heapless::Vec<CanFrame, 16>,
}

impl<'a, T: AsyncCan> HeartbeatPort<'a, T> {
    pub fn new(transport: &'a mut T, node: Option<NodeId>) -> Self {
        Self {
            transport,
            filter_node: node,
            overflow: heapless::Vec::new(),
        }
    }
}

impl<T: AsyncCan> AsyncCan for HeartbeatPort<'_, T> {
    type Error = T::Error;

    async fn transmit(&mut self, frame: &CanFrame) -> Result<(), Self::Error> {
        self.transport.transmit(frame).await
    }

    async fn receive(&mut self) -> Result<CanFrame, Self::Error> {
        loop {
            let frame = self.transport.receive().await?;
            if let Some(cob) = CobId::new(frame.raw_id()) {
                if let ParsedCobId::Heartbeat(node) = cob.parse() {
                    if self.filter_node.is_none() || self.filter_node == Some(node) {
                        return Ok(frame);
                    }
                }
            }
            let _ = self.overflow.push(frame);
        }
    }
}

/// Convenience: split a transport into an SDO port for a specific node.
///
/// After the SDO operation, check `port.overflow` for any frames that arrived
/// during the transfer (heartbeats, PDOs, etc.).
///
/// ```ignore
/// let mut port = SdoPort::new(&mut transport, target);
/// let val = sdo.read_u32(0x1000, 0, &mut port).await?;
/// for frame in port.drain_overflow() {
///     // process heartbeats, PDOs, etc.
/// }
/// ```
pub fn sdo_port<T: AsyncCan>(transport: &mut T, target: NodeId) -> SdoPort<'_, T> {
    SdoPort::new(transport, target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nmt::NmtState;
    use crate::od::*;
    use crate::sdo::driver::SdoDriver;
    use crate::sdo::server::SdoServer;

    // A mock transport that interleaves heartbeat frames with SDO responses
    struct NoisyMockCan {
        server: SdoServer,
        od: NoisyOd,
        pending: heapless::Vec<CanFrame, 8>,
    }

    struct NoisyOd {
        device_type: u32,
    }

    static NOISY_META: &[OdEntryMeta] = &[OdEntryMeta {
        index: 0x1000,
        subindex: 0,
        data_type: crate::datatypes::DataType::U32,
        access: AccessType::Ro,
        pdo_mappable: false,
        name: "device_type",
        max_size: None,
    }];

    impl ObjectDictionary for NoisyOd {
        type Comm = crate::comm::FixedCommStorage<0, 0, 0, 0, 0>;
        fn lookup(&self, index: u16, subindex: u8) -> Option<&'static OdEntryMeta> {
            NOISY_META
                .iter()
                .find(|e| e.index == index && e.subindex == subindex)
        }
        fn read(&self, index: u16, _sub: u8, buf: &mut [u8]) -> Result<usize, OdError> {
            match index {
                0x1000 => {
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

    impl NoisyMockCan {
        fn new() -> Self {
            Self {
                server: SdoServer::new(),
                od: NoisyOd { device_type: 0x42 },
                pending: heapless::Vec::new(),
            }
        }
    }

    #[derive(Debug)]
    struct MockErr;

    impl AsyncCan for NoisyMockCan {
        type Error = MockErr;

        async fn transmit(&mut self, frame: &CanFrame) -> Result<(), MockErr> {
            // Inject a heartbeat frame BEFORE the SDO response
            let hb = CanFrame::new(0x701, &[0x05]).unwrap(); // node 1 heartbeat
            let _ = self.pending.push(hb);

            // Also inject a PDO frame
            let pdo = CanFrame::new(0x181, &[0xAA, 0xBB]).unwrap();
            let _ = self.pending.push(pdo);

            // Now process the SDO request
            let mut req = [0u8; 8];
            req.copy_from_slice(frame.data());
            let mut resp = [0u8; 8];
            let mut events: heapless::Deque<OdEvent, 16> = heapless::Deque::new();
            if self
                .server
                .process(
                    &req,
                    &mut self.od,
                    &mut resp,
                    &mut events,
                    NmtState::Operational,
                    0,
                )
                .is_ok()
            {
                let _ = self.pending.push(CanFrame::new(0x581, &resp).unwrap());
            }
            Ok(())
        }

        async fn receive(&mut self) -> Result<CanFrame, MockErr> {
            if self.pending.is_empty() {
                return Err(MockErr);
            }
            Ok(self.pending.remove(0))
        }
    }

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
                Poll::Pending => {}
            }
        }
    }

    #[test]
    fn sdo_port_filters_and_buffers_overflow() {
        let target = NodeId::new(1).unwrap();
        let driver = SdoDriver::new(target);
        let mut transport = NoisyMockCan::new();

        block_on(async {
            let mut port = SdoPort::new(&mut transport, target);
            let val = driver.read_u32(0x1000, 0, &mut port).await.unwrap();
            assert_eq!(val, 0x42);

            // The heartbeat and PDO frames should be in the overflow buffer
            assert_eq!(port.overflow.len(), 2);
            assert_eq!(port.overflow[0].raw_id(), 0x701); // heartbeat
            assert_eq!(port.overflow[1].raw_id(), 0x181); // PDO

            let drained = port.drain_overflow();
            assert_eq!(drained.len(), 2);
            assert!(port.overflow.is_empty(), "drain must empty the buffer");
            assert_eq!(port.overflow_dropped(), 0);
        });
    }

    #[test]
    fn sdo_port_counts_frames_beyond_overflow_capacity() {
        struct Flood(u16);
        impl AsyncCan for Flood {
            type Error = MockErr;
            async fn transmit(&mut self, _: &CanFrame) -> Result<(), MockErr> {
                Ok(())
            }
            async fn receive(&mut self) -> Result<CanFrame, MockErr> {
                if self.0 == 0 {
                    return Err(MockErr);
                }
                self.0 -= 1;
                Ok(CanFrame::new(0x181, &[0]).unwrap())
            }
        }
        let mut can = Flood(20);
        let mut port = SdoPort::new(&mut can, NodeId::new(1).unwrap());
        assert!(block_on(port.receive()).is_err());
        assert_eq!(port.overflow.len(), 16);
        assert_eq!(port.overflow_dropped(), 4);
    }

    #[test]
    fn sdo_driver_still_works_directly_without_port() {
        // SdoDriver's internal filtering still works (drops non-SDO frames)
        let target = NodeId::new(1).unwrap();
        let driver = SdoDriver::new(target);
        let mut transport = NoisyMockCan::new();

        block_on(async {
            let val = driver.read_u32(0x1000, 0, &mut transport).await.unwrap();
            assert_eq!(val, 0x42);
        });
    }

    #[test]
    fn sdo_port_preserves_malformed_target_response_for_driver_validation() {
        // The source errors after one short response: filtering it must not
        // turn the protocol error into a transport error.
        struct Once(Option<CanFrame>);
        impl AsyncCan for Once {
            type Error = MockErr;
            async fn transmit(&mut self, _: &CanFrame) -> Result<(), MockErr> {
                Ok(())
            }
            async fn receive(&mut self) -> Result<CanFrame, MockErr> {
                self.0.take().ok_or(MockErr)
            }
        }
        let mut can = Once(Some(CanFrame::new(0x581, &[0x43]).unwrap()));
        let target = NodeId::new(1).unwrap();
        let mut port = SdoPort::new(&mut can, target);
        let result = block_on(SdoDriver::new(target).read_u32(0x1000, 0, &mut port));
        assert!(matches!(result, Err(crate::sdo::SdoError::ProtocolError)));
    }

}
