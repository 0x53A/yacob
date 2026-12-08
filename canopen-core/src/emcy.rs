use crate::cobid::{CobId, NodeId};
use crate::transport::CanFrame;

/// Emergency error codes (CiA 301).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum EmcyErrorCode {
    NoError = 0x0000,
    GenericError = 0x1000,
    CurrentGeneric = 0x2000,
    VoltageGeneric = 0x3000,
    TemperatureGeneric = 0x4000,
    DeviceHardwareGeneric = 0x5000,
    DeviceSoftwareGeneric = 0x6000,
    AdditionalModulesGeneric = 0x7000,
    MonitoringGeneric = 0x8000,
    CommunicationGeneric = 0x8100,
    /// Life guard error or heartbeat error — a monitored node's heartbeat
    /// timed out (0x1016 consumer). The stack never sends this automatically
    /// (CANopenNode and others do — if auto-EMCY is ever added, this is the
    /// prime candidate); applications react to `HeartbeatEvent::Timeout` and
    /// report it via `Node::set_error`, conventionally with
    /// `error_register::COMMUNICATION` and the node id in the vendor bytes.
    HeartbeatError = 0x8130,
    ProtocolError = 0x8200,
    /// RPDO timeout — deadline monitoring (event timer) expired without
    /// reception. The stack never sends this automatically; applications
    /// that detect an expired deadline (`Node::rpdo_deadline_expired`) may
    /// report it via `Node::set_error`, conventionally with
    /// `error_register::COMMUNICATION` and the PDO number in the vendor bytes.
    RpdoTimeout = 0x8250,
    ExternalError = 0x9000,
    ManufacturerSpecific = 0xFF00,
}

/// Build an EMCY frame.
///
/// - `error_code`: 16-bit emergency error code
/// - `error_register`: contents of OD 0x1001
/// - `vendor_data`: up to 5 bytes of manufacturer-specific data
pub fn build_emcy_frame(
    node_id: NodeId,
    error_code: u16,
    error_register: u8,
    vendor_data: &[u8],
) -> CanFrame {
    let cob = CobId::emergency(node_id);
    let mut data = [0u8; 8];
    data[0] = (error_code & 0xFF) as u8;
    data[1] = (error_code >> 8) as u8;
    data[2] = error_register;
    let vlen = vendor_data.len().min(5);
    data[3..3 + vlen].copy_from_slice(&vendor_data[..vlen]);
    CanFrame::new(cob.raw(), &data).unwrap()
}

/// A received EMCY message (consumer side).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EmcyMessage {
    pub node: NodeId,
    pub error_code: u16,
    pub error_register: u8,
    /// Manufacturer-specific bytes (frame bytes 3..8).
    pub vendor_data: [u8; 5],
}

impl EmcyMessage {
    /// `true` for the "error reset / no error" message (code 0x0000).
    pub const fn is_error_reset(&self) -> bool {
        self.error_code == 0x0000
    }

    /// Parse a received EMCY frame. Returns `None` if the COB-ID is not an
    /// EMCY id or the frame is shorter than the mandatory 8 bytes.
    pub fn parse(frame: &CanFrame) -> Option<Self> {
        let node = match CobId::new(frame.raw_id())?.parse() {
            crate::cobid::ParsedCobId::Emergency(n) => n,
            _ => return None,
        };
        let data = frame.data();
        if data.len() < 8 {
            return None;
        }
        let mut vendor_data = [0u8; 5];
        vendor_data.copy_from_slice(&data[3..8]);
        Some(Self {
            node,
            error_code: u16::from_le_bytes([data[0], data[1]]),
            error_register: data[2],
            vendor_data,
        })
    }
}

/// Error register bits (CiA 301, object 0x1001).
pub mod error_register {
    pub const GENERIC: u8 = 1 << 0;
    pub const CURRENT: u8 = 1 << 1;
    pub const VOLTAGE: u8 = 1 << 2;
    pub const TEMPERATURE: u8 = 1 << 3;
    pub const COMMUNICATION: u8 = 1 << 4;
    pub const DEVICE_PROFILE: u8 = 1 << 5;
    pub const MANUFACTURER: u8 = 1 << 7;
}

/// EMCY producer. Queues emergency frames and tracks the error register.
///
/// Call `set_error()` to report a new error. The frame will be sent on the
/// next `Node::process()` call in Pre-Operational or Operational, once the
/// transport accepts it. Call `clear_error()` to clear error bits
/// and send an "error reset" EMCY (code 0x0000).
///
/// Up to 4 EMCY frames can be pending at once (burst errors between two
/// `Node::process()` calls). On overflow the oldest frame is dropped — later
/// frames carry the accumulated error register. Drops are counted in
/// [`dropped`](Self::dropped).
pub struct EmcyProducer {
    node_id: NodeId,
    cob_id: crate::comm::CobIdSource,
    inhibit_100us: u16,
    last_sent_us: Option<u64>,
    error_register: u8,
    pending: heapless::Deque<[u8; 8], 4>,
    dropped: u32,
}

impl EmcyProducer {
    pub const fn new(node_id: NodeId) -> Self {
        Self {
            node_id,
            cob_id: crate::comm::CobIdSource::NodeRelative {
                base: 0x080,
                flags: 0,
            },
            inhibit_100us: 0,
            last_sent_us: None,
            error_register: 0,
            pending: heapless::Deque::new(),
            dropped: 0,
        }
    }

    pub fn set_node_id(&mut self, node_id: NodeId) {
        self.node_id = node_id;
    }

    pub const fn cob_id_source(&self) -> crate::comm::CobIdSource {
        self.cob_id
    }

    pub fn set_cob_id(&mut self, cob_id: crate::comm::CobIdSource) {
        self.cob_id = cob_id;
        if !self.is_enabled() {
            self.pending.clear();
        }
    }

    /// True if EMCY is enabled and the `0x1015` inhibit interval has elapsed since the last send.
    pub fn can_transmit(&self, now_us: u64) -> bool {
        if !self.is_enabled() {
            return false;
        }
        if self.inhibit_100us == 0 {
            return true;
        }
        match self.last_sent_us {
            None => true,
            Some(last) => now_us.wrapping_sub(last) >= (self.inhibit_100us as u64) * 100,
        }
    }

    /// Record that an EMCY frame was transmitted at `now_us` (for `0x1015` inhibit enforcement).
    pub fn confirm_sent(&mut self, now_us: u64) {
        self.last_sent_us = Some(now_us);
    }

    pub const fn resolved_cob_id(&self) -> u16 {
        self.cob_id.cob_id(self.node_id)
    }

    pub const fn resolved_cob_id_raw(&self) -> u32 {
        self.cob_id.resolve(self.node_id)
    }

    pub const fn is_enabled(&self) -> bool {
        self.cob_id.is_enabled(self.node_id)
    }

    pub const fn inhibit_100us(&self) -> u16 {
        self.inhibit_100us
    }

    pub fn set_inhibit_100us(&mut self, inhibit_100us: u16) {
        self.inhibit_100us = inhibit_100us;
    }

    /// Number of pending EMCY frames discarded because the queue was full.
    pub const fn dropped(&self) -> u32 {
        self.dropped
    }

    fn queue_emcy(&mut self, error_code: u16, vendor_data: &[u8]) {
        if !self.is_enabled() {
            return;
        }
        let mut data = [0u8; 8];
        data[0] = (error_code & 0xFF) as u8;
        data[1] = (error_code >> 8) as u8;
        data[2] = self.error_register;
        let vlen = vendor_data.len().min(5);
        data[3..3 + vlen].copy_from_slice(&vendor_data[..vlen]);
        if self.pending.is_full() {
            self.pending.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        let _ = self.pending.push_back(data);
    }

    /// Current error register value (for OD 0x1001 reads).
    pub const fn error_register(&self) -> u8 {
        self.error_register
    }

    /// Report an error. Sets the corresponding error register bits and
    /// queues an EMCY frame with the given error code and optional vendor data.
    pub fn set_error(&mut self, error_code: u16, register_bits: u8, vendor_data: &[u8]) {
        self.error_register |= register_bits | error_register::GENERIC;
        self.queue_emcy(error_code, vendor_data);
    }

    /// Clear error register bits and queue an error-reset EMCY (code 0x0000)
    /// with the updated error register whenever it changes.
    ///
    /// GENERIC is not an independent cause — [`set_error`](Self::set_error)
    /// adds it to every report — so clearing the last remaining category
    /// clears GENERIC with it, and clearing GENERIC alone does nothing while
    /// another category is still active.
    ///
    /// Clearing when no error was set is a no-op and sends nothing. This
    /// differs from [`clear_all`](Self::clear_all), which always announces:
    /// `clear_error` reports that a specific condition ended, so with no
    /// condition there is nothing to report, whereas `clear_all` is the
    /// explicit "tell the bus this device is healthy" hammer and stays usable
    /// as an unconditional announcement (e.g. at startup).
    pub fn clear_error(&mut self, register_bits: u8) {
        let before = self.error_register;
        let cleared_categories = before & register_bits & !error_register::GENERIC;
        self.error_register &= !register_bits;
        // GENERIC is added automatically by `set_error`; it is not an
        // independent cause. Keep it while a category remains and clear it
        // together with the final category.
        if self.error_register & !error_register::GENERIC != 0 {
            self.error_register |= error_register::GENERIC;
        } else if cleared_categories != 0 {
            self.error_register = 0;
        }
        if self.error_register != before {
            self.queue_emcy(EmcyErrorCode::NoError as u16, &[]);
        }
    }

    pub(crate) fn reset(&mut self, clear_errors: bool) {
        self.pending.clear();
        self.last_sent_us = None;
        if clear_errors {
            self.error_register = 0;
        }
    }

    /// Clear all errors and send an error-reset EMCY.
    ///
    /// Unconditional by design: unlike [`clear_error`](Self::clear_error) this
    /// announces even when no error was set, so it can be used to state
    /// "healthy" outright.
    pub fn clear_all(&mut self) {
        self.error_register = 0;
        self.queue_emcy(EmcyErrorCode::NoError as u16, &[]);
    }

    /// Take the oldest pending EMCY frame to transmit, if any.
    ///
    /// Frames are stamped with the current resolved COB-ID at transmit time so
    /// relocating `0x1014` never emits a queued frame on a stale COB-ID.
    pub fn take_pending(&mut self) -> Option<CanFrame> {
        if !self.is_enabled() {
            self.pending.clear();
            return None;
        }
        let data = self.pending.pop_front()?;
        CanFrame::new(self.resolved_cob_id(), &data)
    }

    /// Inspect the oldest announcement without consuming it before acceptance.
    pub(crate) fn peek_pending(&self) -> Option<CanFrame> {
        if !self.is_enabled() {
            return None;
        }
        let data = self.pending.front()?;
        CanFrame::new(self.resolved_cob_id(), data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emcy_frame_format() {
        let node = NodeId::new(5).unwrap();
        let frame = build_emcy_frame(node, 0x1000, 0x01, &[0xAA, 0xBB]);
        assert_eq!(frame.raw_id(), 0x085); // 0x80 + 5
        assert_eq!(frame.data()[0..2], [0x00, 0x10]); // error code LE
        assert_eq!(frame.data()[2], 0x01); // error register
        assert_eq!(frame.data()[3], 0xAA);
        assert_eq!(frame.data()[4], 0xBB);
    }

    #[test]
    fn emcy_parse_roundtrip() {
        let node = NodeId::new(0x21).unwrap();
        let frame = build_emcy_frame(node, 0x2310, error_register::CURRENT, &[0x01, 0x02]);
        let msg = EmcyMessage::parse(&frame).unwrap();
        assert_eq!(msg.node, node);
        assert_eq!(msg.error_code, 0x2310);
        assert_eq!(msg.error_register, error_register::CURRENT);
        assert_eq!(msg.vendor_data, [0x01, 0x02, 0x00, 0x00, 0x00]);
        assert!(!msg.is_error_reset());

        // Not an EMCY COB-ID
        let hb = CanFrame::new(0x721, &[0x05]).unwrap();
        assert!(EmcyMessage::parse(&hb).is_none());
    }

    #[test]
    fn overflow_evicts_oldest_and_counts() {
        let mut emcy = EmcyProducer::new(NodeId::new(1).unwrap());
        for code in 0..6u16 {
            emcy.set_error(0x1000 + code, error_register::GENERIC, &[]);
        }
        assert_eq!(emcy.dropped(), 2);
        let first = emcy.take_pending().unwrap();
        assert_eq!(first.data()[0..2], [0x02, 0x10], "oldest two were evicted");
    }

    #[test]
    fn emcy_producer_set_clear() {
        let node = NodeId::new(1).unwrap();
        let mut emcy = EmcyProducer::new(node);
        assert_eq!(emcy.error_register(), 0);

        // Set error
        emcy.set_error(0x3000, error_register::VOLTAGE, &[]);
        assert_eq!(
            emcy.error_register(),
            error_register::VOLTAGE | error_register::GENERIC
        );
        let frame = emcy.take_pending().unwrap();
        assert_eq!(frame.raw_id(), 0x081);
        assert_eq!(frame.data()[0..2], [0x00, 0x30]); // 0x3000 LE

        // Clearing the final category also clears the automatic generic bit
        // and queues the standard error-reset EMCY.
        emcy.clear_error(error_register::VOLTAGE);
        assert_eq!(emcy.error_register(), 0);
        let frame = emcy.take_pending().unwrap();
        assert_eq!(frame.data()[0..2], [0x00, 0x00]);

        // Clear all
        emcy.clear_all();
        assert_eq!(emcy.error_register(), 0);
        let frame = emcy.take_pending().unwrap();
        assert_eq!(frame.data()[0..2], [0x00, 0x00]); // NoError
    }

    #[test]
    fn clearing_one_category_keeps_generic_for_other_active_categories() {
        let node = NodeId::new(4).unwrap();
        let mut emcy = EmcyProducer::new(node);
        emcy.set_error(0x8250, error_register::COMMUNICATION, &[]);
        emcy.set_error(0x1000, error_register::MANUFACTURER, &[]);

        emcy.take_pending().unwrap();
        emcy.take_pending().unwrap();
        emcy.clear_error(error_register::COMMUNICATION);

        assert_eq!(
            emcy.error_register(),
            error_register::GENERIC | error_register::MANUFACTURER
        );
        let frame = emcy.take_pending().unwrap();
        assert_eq!(&frame.data()[..3], &[0, 0, emcy.error_register()]);
    }

    #[test]
    fn clearing_an_inactive_category_keeps_a_generic_error() {
        let node = NodeId::new(4).unwrap();
        let mut emcy = EmcyProducer::new(node);
        emcy.set_error(0x1000, error_register::GENERIC, &[]);
        let _ = emcy.take_pending();

        emcy.clear_error(error_register::VOLTAGE);

        assert_eq!(emcy.error_register(), error_register::GENERIC);
        assert!(emcy.take_pending().is_none());
    }

    #[test]
    fn clearing_generic_keeps_it_while_a_category_remains() {
        let node = NodeId::new(4).unwrap();
        let mut emcy = EmcyProducer::new(node);
        emcy.set_error(0x3000, error_register::VOLTAGE, &[]);
        let _ = emcy.take_pending();

        emcy.clear_error(error_register::GENERIC);

        assert_eq!(
            emcy.error_register(),
            error_register::GENERIC | error_register::VOLTAGE
        );
        assert!(emcy.take_pending().is_none());
    }

    #[test]
    fn emcy_burst_queues_multiple_frames() {
        let node = NodeId::new(1).unwrap();
        let mut emcy = EmcyProducer::new(node);

        emcy.set_error(0x2000, error_register::CURRENT, &[]);
        emcy.set_error(0x3000, error_register::VOLTAGE, &[]);
        emcy.set_error(0x4000, error_register::TEMPERATURE, &[]);

        // Drained in order, each carrying the register state at queue time.
        let f1 = emcy.take_pending().unwrap();
        assert_eq!(f1.data()[0..2], [0x00, 0x20]);
        let f2 = emcy.take_pending().unwrap();
        assert_eq!(f2.data()[0..2], [0x00, 0x30]);
        let f3 = emcy.take_pending().unwrap();
        assert_eq!(f3.data()[0..2], [0x00, 0x40]);
        assert_eq!(
            f3.data()[2],
            error_register::CURRENT
                | error_register::VOLTAGE
                | error_register::TEMPERATURE
                | error_register::GENERIC
        );
        assert!(emcy.take_pending().is_none());
    }

    #[test]
    fn emcy_overflow_drops_oldest() {
        let node = NodeId::new(1).unwrap();
        let mut emcy = EmcyProducer::new(node);

        for code in [0x1000u16, 0x2000, 0x3000, 0x4000, 0x5000] {
            emcy.set_error(code, error_register::GENERIC, &[]);
        }

        // Queue holds 4; the oldest (0x1000) was dropped.
        assert_eq!(emcy.dropped(), 1);
        let f = emcy.take_pending().unwrap();
        assert_eq!(f.data()[0..2], [0x00, 0x20]);
        assert!(emcy.take_pending().is_some());
        assert!(emcy.take_pending().is_some());
        let last = emcy.take_pending().unwrap();
        assert_eq!(last.data()[0..2], [0x00, 0x50]);
        assert!(emcy.take_pending().is_none());
    }
}
