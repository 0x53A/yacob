//! Application hook surface (`NodeHooks`, `ResetCause`, `ResetCtx`, `ResetError`,
//! `LocalWriteError`) — RFC §5.2, §6.2, §10.4.

use crate::cobid::NodeId;
use crate::od::OdError;
use crate::sdo::SdoAbort;

/// Why a CANopen reset is running (RFC §10.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum ResetCause {
    /// Initial reset after `Node::new`, before the first boot-up.
    PowerOn,
    /// Full reset (NMT Reset Node or `request_reset(ResetType::Application)`).
    Application,
    /// Communication-only reset (NMT Reset Communication or
    /// `request_reset(ResetType::Communication)`).
    Communication,
}

/// Errors returned by [`Node::write_local`](crate::node::Node::write_local) and
/// [`ResetCtx::write_local`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalWriteError {
    /// Object or subindex does not exist in the composed OD.
    NotFound,
    /// Stack object is read-only; use the dedicated API (`set_error`, `NodeConfig.identity`, …).
    ReadOnlyStackObject(&'static str),
    /// Application OD write failed (type mismatch, length, etc.).
    Od(OdError),
    /// Stack commissioning/validation check rejected the write with an SDO abort code.
    Abort(SdoAbort),
}

impl From<OdError> for LocalWriteError {
    fn from(e: OdError) -> Self {
        match e {
            OdError::NotFound => Self::NotFound,
            OdError::Abort(a) => Self::Abort(a),
            other => Self::Od(other),
        }
    }
}

impl From<SdoAbort> for LocalWriteError {
    fn from(a: SdoAbort) -> Self {
        Self::Abort(a)
    }
}

/// Error returned by [`NodeHooks::on_reset`] or the post-reset COB-ID plan check.
///
/// While `Node::config_fault()` is `Some(_)`, the node stays in `Initialising`,
/// withholds boot-up, and serves only LSS and NMT reset commands (RFC §10.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResetError {
    /// A `ResetCtx::write_local` call in the deployment plan failed.
    LocalWrite(LocalWriteError),
    /// The final post-reset COB-ID plan check detected a collision or invalid configuration.
    PlanCollision,
    /// Application-defined reset failure code.
    Custom(u32),
}

impl From<LocalWriteError> for ResetError {
    fn from(e: LocalWriteError) -> Self {
        Self::LocalWrite(e)
    }
}

/// Internal callback target allowing [`ResetCtx`] to stay independent of `Node`'s
/// const generics (`TPDO`, `RPDO`, `SDO`, `EVT_QUEUE`).
pub(crate) trait ResetWriter<OD> {
    fn write_local(&mut self, od: &mut OD, index: u16, sub: u8, data: &[u8]) -> Result<(), LocalWriteError>;
}

/// Context passed to [`NodeHooks::on_reset`] (RFC §10.4).
pub struct ResetCtx<'a, OD> {
    cause: ResetCause,
    node_id: NodeId,
    od: &'a mut OD,
    writer: &'a mut dyn ResetWriter<OD>,
}

impl<'a, OD> ResetCtx<'a, OD> {
    pub(crate) fn new(
        cause: ResetCause,
        node_id: NodeId,
        od: &'a mut OD,
        writer: &'a mut dyn ResetWriter<OD>,
    ) -> Self {
        Self {
            cause,
            node_id,
            od,
            writer,
        }
    }

    /// Which reset triggered this hook.
    pub fn cause(&self) -> ResetCause {
        self.cause
    }

    /// Effective node ID for this reset (after applying any pending LSS node-ID change).
    pub fn node_id(&self) -> NodeId {
        self.node_id
    }

    /// Apply a local write (application or configurable stack object) as part of the
    /// deployment replay. Stack writes run the full commissioning validation (§7.2).
    pub fn write_local(&mut self, index: u16, sub: u8, data: &[u8]) -> Result<(), LocalWriteError> {
        self.writer.write_local(self.od, index, sub, data)
    }

    /// Mutable access to the application OD (e.g., to reset application state on
    /// `ResetCause::Application` / `ResetCause::PowerOn`).
    pub fn od_mut(&mut self) -> &mut OD {
        self.od
    }
}

/// Synchronous application callbacks invoked by [`Node`](crate::node::Node) (RFC §5.2).
///
/// Phase 2a.1 introduces `on_reset`; Phase 2a.2 adds SDO, RPDO, and external-object hooks.
pub trait NodeHooks<OD> {
    /// Runs synchronously during power-on and every CANopen reset, after the stack has
    /// restored `OD::COMM_DEFAULTS` and applied any pending LSS node ID, and before
    /// boot-up is sent.
    ///
    /// Returning `Err` withholds boot-up and sets `node.config_fault()`.
    fn on_reset(
        &mut self,
        _cause: ResetCause,
        _ctx: &mut ResetCtx<'_, OD>,
    ) -> Result<(), ResetError> {
        Ok(())
    }
}

impl<OD> NodeHooks<OD> for () {}
