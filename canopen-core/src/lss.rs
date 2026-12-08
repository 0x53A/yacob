//! Layer Setting Services (LSS) slave implementation.
//!
//! LSS allows an LSS master to discover and configure unconfigured nodes
//! on the bus. The slave receives requests on COB-ID 0x7E5 and
//! sends responses on COB-ID 0x7E4.
//!
//! Supported services:
//! - Switch Mode Global (waiting ↔ configuration)
//! - Switch Mode Selective (by identity: vendor/product/revision/serial)
//! - Configure Node ID
//! - Store Configuration (signals the application via a pending event)
//! - Identity inquiry (vendor, product, revision, serial, node ID)
//!
//! This is a protocol state machine, not a complete commissioning workflow.
//! Store Configuration acknowledges a request and exposes an event; it does
//! not verify persistence. The integrated `Node` currently does not expose
//! these events or apply a configured ID to its other protocol objects.

use crate::transport::CanFrame;

/// LSS request COB-ID (master → slave).
pub const LSS_REQUEST_COB: u16 = 0x7E5;
/// LSS response COB-ID (slave → master).
pub const LSS_RESPONSE_COB: u16 = 0x7E4;

/// LSS command specifiers (CiA 305).
#[allow(dead_code)]
mod cs {
    pub const SWITCH_MODE_GLOBAL: u8 = 0x04;
    pub const CONFIGURE_NODE_ID: u8 = 0x11;
    pub const CONFIGURE_BIT_TIMING: u8 = 0x13;
    pub const STORE_CONFIGURATION: u8 = 0x17;
    pub const SWITCH_VENDOR: u8 = 0x40;
    pub const SWITCH_PRODUCT: u8 = 0x41;
    pub const SWITCH_REVISION: u8 = 0x42;
    pub const SWITCH_SERIAL: u8 = 0x43;
    pub const INQUIRE_VENDOR: u8 = 0x5A;
    pub const INQUIRE_PRODUCT: u8 = 0x5B;
    pub const INQUIRE_REVISION: u8 = 0x5C;
    pub const INQUIRE_SERIAL: u8 = 0x5D;
    pub const INQUIRE_NODE_ID: u8 = 0x5E;
}

/// Identity of a CANopen node (0x1018 record).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LssIdentity {
    pub vendor_id: u32,
    pub product_code: u32,
    pub revision: u32,
    pub serial: u32,
}

/// LSS slave mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LssMode {
    Waiting,
    Configuration,
}

/// Events the LSS slave wants the application to handle.
#[derive(Clone, Copy, Debug)]
pub enum LssEvent {
    /// Node ID was configured to the given value.
    NodeIdConfigured(u8),
    /// Master requested "store configuration" — the application should
    /// save the current node ID to persistent storage.
    StoreConfiguration,
}

/// LSS slave state machine.
pub struct LssSlave {
    identity: LssIdentity,
    node_id: u8,
    pending_node_id: Option<crate::cobid::NodeId>,
    mode: LssMode,
    /// Selective switch progress: number of consecutive matching requests
    /// (vendor, product, revision) received so far.
    selective_step: u8,
    pending_event: Option<LssEvent>,
}

impl LssSlave {
    pub const fn new(identity: LssIdentity, node_id: u8) -> Self {
        Self {
            identity,
            node_id,
            pending_node_id: None,
            mode: LssMode::Waiting,
            selective_step: 0,
            pending_event: None,
        }
    }

    pub const fn identity(&self) -> LssIdentity {
        self.identity
    }

    pub const fn mode(&self) -> LssMode {
        self.mode
    }

    pub const fn node_id(&self) -> u8 {
        self.node_id
    }

    pub(crate) fn take_pending_node_id(&mut self) -> Option<crate::cobid::NodeId> {
        self.pending_node_id.take()
    }

    pub(crate) fn reset_selection(&mut self) {
        self.mode = LssMode::Waiting;
        self.selective_step = 0;
    }

    /// Take the next pending event for the application.
    pub fn take_event(&mut self) -> Option<LssEvent> {
        self.pending_event.take()
    }

    /// Process an incoming LSS request frame (COB-ID 0x7E5).
    /// Returns a response frame to send on 0x7E4, if any.
    /// Selective switching is serviced only in Waiting mode; once selected,
    /// the slave ignores further selection requests until switched back.
    pub fn process(&mut self, frame: &CanFrame) -> Option<CanFrame> {
        self.process_with_validator(frame, |_| true)
    }

    /// Like [`process`](Self::process), but calls `validate_node_id` before accepting
    /// a `CONFIGURE_NODE_ID` request (RFC §10.4 provisional node-ID validation).
    pub fn process_with_validator(
        &mut self,
        frame: &CanFrame,
        mut validate_node_id: impl FnMut(crate::cobid::NodeId) -> bool,
    ) -> Option<CanFrame> {
        if frame.raw_id() != LSS_REQUEST_COB || frame.raw_dlc() < 8 {
            return None;
        }

        let data = frame.data();
        let cmd = data[0];

        match cmd {
            cs::SWITCH_MODE_GLOBAL => {
                let new_mode = data[1];
                match new_mode {
                    0 => {
                        self.mode = LssMode::Waiting;
                        self.selective_step = 0;
                    }
                    1 => {
                        self.mode = LssMode::Configuration;
                    }
                    _ => {}
                }
                None // no response for global switch
            }

            cs::SWITCH_VENDOR
            | cs::SWITCH_PRODUCT
            | cs::SWITCH_REVISION
            | cs::SWITCH_SERIAL
                if self.mode == LssMode::Waiting =>
            {
                let val = u32::from_le_bytes([data[1], data[2], data[3], data[4]]);
                // CiA 305: vendor, product, revision, serial as one ordered
                // sequence. Each request only advances a sequence whose
                // previous step matched; anything else restarts it.
                let (step, expected) = match cmd {
                    cs::SWITCH_VENDOR => (0, self.identity.vendor_id),
                    cs::SWITCH_PRODUCT => (1, self.identity.product_code),
                    cs::SWITCH_REVISION => (2, self.identity.revision),
                    _ => (3, self.identity.serial),
                };
                if step == 0 {
                    self.selective_step = 0; // vendor always starts afresh
                }
                if self.selective_step != step || val != expected {
                    self.selective_step = 0;
                    return None;
                }
                if step < 3 {
                    self.selective_step = step + 1;
                    return None;
                }
                self.selective_step = 0;
                self.mode = LssMode::Configuration;
                // Respond with switch state response (0x44)
                let mut resp = [0u8; 8];
                resp[0] = 0x44;
                self.make_response(&resp)
            }

            cs::CONFIGURE_NODE_ID if self.mode == LssMode::Configuration => {
                let new_id = data[1];
                let mut resp = [0u8; 8];
                resp[0] = cs::CONFIGURE_NODE_ID;
                if let Some(valid_id) = crate::cobid::NodeId::new(new_id) {
                    if validate_node_id(valid_id) {
                        self.node_id = new_id;
                        self.pending_node_id = Some(valid_id);
                        resp[1] = 0; // success
                        self.pending_event = Some(LssEvent::NodeIdConfigured(new_id));
                    } else {
                        resp[1] = 1; // rejected (COB-ID collision with defaults)
                    }
                } else if new_id == 0xFF {
                    // "unconfigured" — valid per CiA 305
                    self.node_id = new_id;
                    self.pending_node_id = None;
                    resp[1] = 0;
                    self.pending_event = Some(LssEvent::NodeIdConfigured(new_id));
                } else {
                    resp[1] = 1; // node ID out of range
                }
                self.make_response(&resp)
            }

            cs::STORE_CONFIGURATION if self.mode == LssMode::Configuration => {
                self.pending_event = Some(LssEvent::StoreConfiguration);
                let mut resp = [0u8; 8];
                resp[0] = cs::STORE_CONFIGURATION;
                resp[1] = 0; // success
                self.make_response(&resp)
            }

            cs::INQUIRE_VENDOR if self.mode == LssMode::Configuration => {
                let mut resp = [0u8; 8];
                resp[0] = cs::INQUIRE_VENDOR;
                resp[1..5].copy_from_slice(&self.identity.vendor_id.to_le_bytes());
                self.make_response(&resp)
            }
            cs::INQUIRE_PRODUCT if self.mode == LssMode::Configuration => {
                let mut resp = [0u8; 8];
                resp[0] = cs::INQUIRE_PRODUCT;
                resp[1..5].copy_from_slice(&self.identity.product_code.to_le_bytes());
                self.make_response(&resp)
            }
            cs::INQUIRE_REVISION if self.mode == LssMode::Configuration => {
                let mut resp = [0u8; 8];
                resp[0] = cs::INQUIRE_REVISION;
                resp[1..5].copy_from_slice(&self.identity.revision.to_le_bytes());
                self.make_response(&resp)
            }
            cs::INQUIRE_SERIAL if self.mode == LssMode::Configuration => {
                let mut resp = [0u8; 8];
                resp[0] = cs::INQUIRE_SERIAL;
                resp[1..5].copy_from_slice(&self.identity.serial.to_le_bytes());
                self.make_response(&resp)
            }
            cs::INQUIRE_NODE_ID if self.mode == LssMode::Configuration => {
                let mut resp = [0u8; 8];
                resp[0] = cs::INQUIRE_NODE_ID;
                resp[1] = self.node_id;
                self.make_response(&resp)
            }

            _ => None, // ignore unknown or commands when not in configuration mode
        }
    }

    fn make_response(&self, data: &[u8; 8]) -> Option<CanFrame> {
        CanFrame::new(LSS_RESPONSE_COB, data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selective_request(command: u8, value: u32) -> CanFrame {
        let mut data = [0; 8];
        data[0] = command;
        data[1..5].copy_from_slice(&value.to_le_bytes());
        CanFrame::new(LSS_REQUEST_COB, &data).unwrap()
    }

    fn select(lss: &mut LssSlave) -> Option<CanFrame> {
        let identity = test_identity();
        for (command, value) in [
            (cs::SWITCH_VENDOR, identity.vendor_id),
            (cs::SWITCH_PRODUCT, identity.product_code),
            (cs::SWITCH_REVISION, identity.revision),
        ] {
            assert!(lss.process(&selective_request(command, value)).is_none());
        }
        lss.process(&selective_request(cs::SWITCH_SERIAL, identity.serial))
    }

    #[test]
    fn selection_must_be_one_ordered_sequence() {
        let identity = test_identity();
        let mut lss = LssSlave::new(identity, 1);
        // An interrupted sequence (vendor, product, then a foreign revision)
        // must not be completed by a later revision+serial.
        lss.process(&selective_request(cs::SWITCH_VENDOR, identity.vendor_id));
        lss.process(&selective_request(cs::SWITCH_PRODUCT, identity.product_code));
        lss.process(&selective_request(cs::SWITCH_REVISION, identity.revision ^ 1));
        lss.process(&selective_request(cs::SWITCH_REVISION, identity.revision));
        assert!(lss
            .process(&selective_request(cs::SWITCH_SERIAL, identity.serial))
            .is_none());
        assert_eq!(lss.mode(), LssMode::Waiting);
        // Out of order: product before vendor.
        lss.process(&selective_request(cs::SWITCH_PRODUCT, identity.product_code));
        lss.process(&selective_request(cs::SWITCH_VENDOR, identity.vendor_id));
        lss.process(&selective_request(cs::SWITCH_REVISION, identity.revision));
        assert!(lss
            .process(&selective_request(cs::SWITCH_SERIAL, identity.serial))
            .is_none());
        // A fresh vendor restarts a half-finished sequence.
        lss.process(&selective_request(cs::SWITCH_VENDOR, identity.vendor_id));
        lss.process(&selective_request(cs::SWITCH_PRODUCT, identity.product_code));
        assert!(select(&mut lss).is_some());
    }

    #[test]
    fn selected_slave_does_not_reply_to_repeated_selection_tail() {
        let mut lss = LssSlave::new(test_identity(), 1);
        let reply = select(&mut lss).unwrap();
        assert_eq!(reply.raw_id(), LSS_RESPONSE_COB);
        assert_eq!(reply.data(), &[0x44, 0, 0, 0, 0, 0, 0, 0]);
        assert!(lss
            .process(&selective_request(
                cs::SWITCH_SERIAL,
                test_identity().serial
            ))
            .is_none());
        assert_eq!(lss.mode(), LssMode::Configuration);
        assert!(lss.take_event().is_none());
    }

    #[test]
    fn global_configuration_ignores_selective_switch_until_return_to_waiting() {
        let mut lss = LssSlave::new(test_identity(), 1);
        let global = |mode| CanFrame::new(LSS_REQUEST_COB, &[4, mode, 0, 0, 0, 0, 0, 0]).unwrap();
        lss.process(&global(1));
        assert!(select(&mut lss).is_none());
        assert_eq!(lss.mode(), LssMode::Configuration);

        lss.process(&global(0));
        // Selection attempts from Configuration cannot seed the next exchange.
        assert!(lss
            .process(&selective_request(
                cs::SWITCH_SERIAL,
                test_identity().serial
            ))
            .is_none());
        assert_eq!(lss.mode(), LssMode::Waiting);
        assert!(select(&mut lss).is_some());
    }

    fn test_identity() -> LssIdentity {
        LssIdentity {
            vendor_id: 0xCAFE,
            product_code: 0x0001,
            revision: 0x00010000,
            serial: 0x00000001,
        }
    }

    #[test]
    fn switch_mode_global() {
        let mut lss = LssSlave::new(test_identity(), 1);
        assert_eq!(lss.mode(), LssMode::Waiting);

        // Switch to configuration
        let req = CanFrame::new(LSS_REQUEST_COB, &[0x04, 0x01, 0, 0, 0, 0, 0, 0]).unwrap();
        assert!(lss.process(&req).is_none()); // no response
        assert_eq!(lss.mode(), LssMode::Configuration);

        // Switch back to waiting
        let req = CanFrame::new(LSS_REQUEST_COB, &[0x04, 0x00, 0, 0, 0, 0, 0, 0]).unwrap();
        lss.process(&req);
        assert_eq!(lss.mode(), LssMode::Waiting);
    }

    #[test]
    fn selective_switch_by_identity() {
        let mut lss = LssSlave::new(test_identity(), 1);

        // Send matching identity fields
        let vendor = CanFrame::new(LSS_REQUEST_COB, &{
            let mut d = [0u8; 8];
            d[0] = 0x40;
            d[1..5].copy_from_slice(&0xCAFEu32.to_le_bytes());
            d
        })
        .unwrap();
        let product = CanFrame::new(LSS_REQUEST_COB, &{
            let mut d = [0u8; 8];
            d[0] = 0x41;
            d[1..5].copy_from_slice(&0x0001u32.to_le_bytes());
            d
        })
        .unwrap();
        let revision = CanFrame::new(LSS_REQUEST_COB, &{
            let mut d = [0u8; 8];
            d[0] = 0x42;
            d[1..5].copy_from_slice(&0x00010000u32.to_le_bytes());
            d
        })
        .unwrap();
        let serial = CanFrame::new(LSS_REQUEST_COB, &{
            let mut d = [0u8; 8];
            d[0] = 0x43;
            d[1..5].copy_from_slice(&0x00000001u32.to_le_bytes());
            d
        })
        .unwrap();

        assert!(lss.process(&vendor).is_none());
        assert!(lss.process(&product).is_none());
        assert!(lss.process(&revision).is_none());
        let resp = lss.process(&serial).unwrap();
        assert_eq!(resp.data()[0], 0x44); // switch state response
        assert_eq!(lss.mode(), LssMode::Configuration);
    }

    #[test]
    fn selective_switch_wrong_serial() {
        let mut lss = LssSlave::new(test_identity(), 1);

        let vendor = CanFrame::new(LSS_REQUEST_COB, &{
            let mut d = [0u8; 8];
            d[0] = 0x40;
            d[1..5].copy_from_slice(&0xCAFEu32.to_le_bytes());
            d
        })
        .unwrap();
        let product = CanFrame::new(LSS_REQUEST_COB, &{
            let mut d = [0u8; 8];
            d[0] = 0x41;
            d[1..5].copy_from_slice(&0x0001u32.to_le_bytes());
            d
        })
        .unwrap();
        let revision = CanFrame::new(LSS_REQUEST_COB, &{
            let mut d = [0u8; 8];
            d[0] = 0x42;
            d[1..5].copy_from_slice(&0x00010000u32.to_le_bytes());
            d
        })
        .unwrap();
        // Wrong serial
        let serial = CanFrame::new(LSS_REQUEST_COB, &{
            let mut d = [0u8; 8];
            d[0] = 0x43;
            d[1..5].copy_from_slice(&0x99999999u32.to_le_bytes());
            d
        })
        .unwrap();

        lss.process(&vendor);
        lss.process(&product);
        lss.process(&revision);
        assert!(lss.process(&serial).is_none());
        assert_eq!(lss.mode(), LssMode::Waiting);
    }

    #[test]
    fn configure_node_id() {
        let mut lss = LssSlave::new(test_identity(), 1);
        // Enter configuration
        let switch = CanFrame::new(LSS_REQUEST_COB, &[0x04, 0x01, 0, 0, 0, 0, 0, 0]).unwrap();
        lss.process(&switch);

        // Configure node ID = 5
        let cfg = CanFrame::new(LSS_REQUEST_COB, &[0x11, 5, 0, 0, 0, 0, 0, 0]).unwrap();
        let resp = lss.process(&cfg).unwrap();
        assert_eq!(resp.data()[0], 0x11); // configure node ID response
        assert_eq!(resp.data()[1], 0); // success
        assert_eq!(lss.node_id(), 5);

        let evt = lss.take_event().unwrap();
        assert!(matches!(evt, LssEvent::NodeIdConfigured(5)));
    }

    #[test]
    fn configure_node_id_invalid() {
        let mut lss = LssSlave::new(test_identity(), 1);
        let switch = CanFrame::new(LSS_REQUEST_COB, &[0x04, 0x01, 0, 0, 0, 0, 0, 0]).unwrap();
        lss.process(&switch);

        // ID 0 is invalid (not 1-127 or 0xFF)
        let cfg = CanFrame::new(LSS_REQUEST_COB, &[0x11, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        let resp = lss.process(&cfg).unwrap();
        assert_eq!(resp.data()[1], 1); // error: out of range
        assert_eq!(lss.node_id(), 1); // unchanged
    }

    #[test]
    fn inquire_identity() {
        let mut lss = LssSlave::new(test_identity(), 42);
        let switch = CanFrame::new(LSS_REQUEST_COB, &[0x04, 0x01, 0, 0, 0, 0, 0, 0]).unwrap();
        lss.process(&switch);

        let req = CanFrame::new(LSS_REQUEST_COB, &[0x5A, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        let resp = lss.process(&req).unwrap();
        assert_eq!(resp.data()[0], 0x5A);
        assert_eq!(
            u32::from_le_bytes(resp.data()[1..5].try_into().unwrap()),
            0xCAFE
        );

        let req = CanFrame::new(LSS_REQUEST_COB, &[0x5E, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        let resp = lss.process(&req).unwrap();
        assert_eq!(resp.data()[0], 0x5E);
        assert_eq!(resp.data()[1], 42);
    }
}
