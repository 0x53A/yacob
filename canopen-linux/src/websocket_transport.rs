//! WebSocket CAN transport for `canwsd`.
//!
//! This connects to the raw CAN WebSocket interface defined by the
//! `canwsd-proto` crate: one variable-length CAN frame per binary message.

use canopen_core::transport::{CanError, CanFrame};
use canwsd_proto::wire::{CAN_EFF_FLAG, CAN_ERR_FLAG, CAN_RTR_FLAG};
use canwsd_proto::WireFrame;
use futures_util::{SinkExt, StreamExt};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

/// Defaults for the bounded WebSocket transmit queue.
///
/// A frame that cannot complete its WebSocket write within
/// [`Self::max_transmit_age`] is abandoned and the transport is disconnected.
/// This prevents a cancelled, internally buffered write from escaping later.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WebSocketTransportConfig {
    /// Maximum number of frames waiting to be written to the WebSocket.
    pub transmit_queue_capacity: usize,
    /// Maximum time from [`embedded_can::nb::Can::transmit`] accepting a frame
    /// until the WebSocket write completes.
    pub max_transmit_age: Duration,
    /// Upper bound on how long dropping the transport waits for the graceful
    /// WebSocket close to reach an unresponsive peer.
    ///
    /// This bounds a *blocking* wait in `Drop`, so it is deliberately separate
    /// from [`Self::max_transmit_age`]: how long a data frame stays useful and
    /// how long a caller is willing to stall on teardown are unrelated
    /// questions. Zero skips the graceful close.
    pub close_timeout: Duration,
    /// Maximum number of received frames waiting for
    /// [`embedded_can::nb::Can::receive`]. When the application stops
    /// polling, newer frames are dropped and counted
    /// ([`WebSocketTransport::rx_dropped`]) instead of growing memory.
    pub receive_queue_capacity: usize,
}

impl Default for WebSocketTransportConfig {
    fn default() -> Self {
        Self {
            transmit_queue_capacity: 32,
            max_transmit_age: Duration::from_millis(250),
            close_timeout: Duration::from_millis(250),
            receive_queue_capacity: 4096,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct QueuedFrame {
    frame: CanFrame,
    enqueued_at: Instant,
}

/// Raw CAN-over-WebSocket transport.
///
/// Connect to a `canwsd` interface endpoint, for example:
///
/// ```ignore
/// let mut can = WebSocketTransport::connect("ws://127.0.0.1:8080/api/networks/vcan0")?;
/// ```
///
/// **Dropping this type blocks.** It closes the connection and joins the
/// background thread so that a caller can immediately reconnect to a
/// single-client server, which costs at most
/// [`WebSocketTransportConfig::close_timeout`]. Do not drop it on an async
/// executor thread without `spawn_blocking`.
pub struct WebSocketTransport {
    tx: Option<tokio::sync::mpsc::Sender<QueuedFrame>>,
    rx: mpsc::Receiver<CanFrame>,
    thread: Option<thread::JoinHandle<()>>,
    counters: Arc<RxCounters>,
}

#[derive(Default)]
struct RxCounters {
    /// Frames dropped because the receive queue was full.
    dropped: AtomicU64,
    /// Binary messages that are not a classic 11-bit data frame (EFF, RTR,
    /// error frames) or do not decode at all.
    undecodable: AtomicU64,
}

#[derive(Debug)]
pub enum WebSocketTransportError {
    Runtime(std::io::Error),
    Connect(String),
    InvalidConfig(&'static str),
}

impl std::fmt::Display for WebSocketTransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Runtime(e) => write!(f, "failed to create tokio runtime: {e}"),
            Self::Connect(e) => write!(f, "websocket connection failed: {e}"),
            Self::InvalidConfig(e) => write!(f, "invalid websocket transport config: {e}"),
        }
    }
}

impl std::error::Error for WebSocketTransportError {}

impl WebSocketTransport {
    /// Connect to a `canwsd` websocket endpoint with bounded, short-lived
    /// transmit buffering.
    pub fn connect(url: impl Into<String>) -> Result<Self, WebSocketTransportError> {
        Self::connect_with_config(url, WebSocketTransportConfig::default())
    }

    /// Connect with explicit transmit queue limits.
    pub fn connect_with_config(
        url: impl Into<String>,
        config: WebSocketTransportConfig,
    ) -> Result<Self, WebSocketTransportError> {
        if config.transmit_queue_capacity == 0 {
            return Err(WebSocketTransportError::InvalidConfig(
                "transmit_queue_capacity must be nonzero",
            ));
        }
        if config.receive_queue_capacity == 0 {
            return Err(WebSocketTransportError::InvalidConfig(
                "receive_queue_capacity must be nonzero",
            ));
        }
        if config.max_transmit_age.is_zero() {
            return Err(WebSocketTransportError::InvalidConfig(
                "max_transmit_age must be nonzero",
            ));
        }

        let url = url.into();
        let (tx, mut tx_rx) =
            tokio::sync::mpsc::channel::<QueuedFrame>(config.transmit_queue_capacity);
        let (rx_tx, rx) = mpsc::sync_channel::<CanFrame>(config.receive_queue_capacity);
        let counters = Arc::new(RxCounters::default());
        let task_counters = Arc::clone(&counters);
        // One socket needs no worker pool.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(WebSocketTransportError::Runtime)?;

        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let thread = thread::spawn(move || {
            runtime.block_on(async move {
                let (mut ws_tx, mut ws_rx) = match connect_async(&url).await {
                    Ok((stream, _)) => {
                        let _ = ready_tx.send(Ok(()));
                        stream.split()
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.to_string()));
                        return;
                    }
                };

                loop {
                    tokio::select! {
                        queued = tx_rx.recv() => {
                            let Some(queued) = queued else {
                                let _ = close_before_timeout(&mut ws_tx, config.close_timeout).await;
                                break;
                            };
                            match send_before_expiry(&mut ws_tx, queued, config.max_transmit_age).await {
                                SendOutcome::Sent => {}
                                SendOutcome::Expired => {
                                    tx_rx.close();
                                    let _ = close_before_timeout(&mut ws_tx, config.close_timeout).await;
                                    break;
                                }
                                SendOutcome::Failed | SendOutcome::TimedOut => break,
                            }
                        }
                        msg = ws_rx.next() => {
                            match msg {
                                Some(Ok(Message::Binary(data))) => {
                                    match decode_frame(&data) {
                                        Ok(frame) => match rx_tx.try_send(frame) {
                                            Ok(()) => {}
                                            Err(mpsc::TrySendError::Full(_)) => {
                                                task_counters.dropped.fetch_add(1, Ordering::Relaxed);
                                            }
                                            Err(mpsc::TrySendError::Disconnected(_)) => break,
                                        },
                                        Err(()) => {
                                            task_counters.undecodable.fetch_add(1, Ordering::Relaxed);
                                        }
                                    }
                                }
                                Some(Ok(Message::Close(_))) | None => break,
                                Some(Ok(_)) => {}
                                Some(Err(_)) => break,
                            }
                        }
                    }
                }
            });
        });

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                tx: Some(tx),
                rx,
                thread: Some(thread),
                counters,
            }),
            Ok(Err(e)) => Err(WebSocketTransportError::Connect(e)),
            Err(e) => Err(WebSocketTransportError::Connect(e.to_string())),
        }
    }
}

impl WebSocketTransport {
    /// Received frames dropped because the receive queue was full.
    pub fn rx_dropped(&self) -> u64 {
        self.counters.dropped.load(Ordering::Relaxed)
    }

    /// Received binary messages discarded because they are not a classic
    /// 11-bit data frame (extended, remote or error frames) or are malformed.
    pub fn rx_undecodable(&self) -> u64 {
        self.counters.undecodable.load(Ordering::Relaxed)
    }
}

impl embedded_can::nb::Can for WebSocketTransport {
    type Frame = CanFrame;
    type Error = CanError;

    fn transmit(&mut self, frame: &Self::Frame) -> nb::Result<Option<Self::Frame>, Self::Error> {
        let Some(tx) = &self.tx else {
            return Err(nb::Error::Other(CanError::BusError));
        };
        enqueue_frame(tx, frame)
    }

    fn receive(&mut self) -> nb::Result<Self::Frame, Self::Error> {
        match self.rx.try_recv() {
            Ok(frame) => Ok(frame),
            Err(mpsc::TryRecvError::Empty) => Err(nb::Error::WouldBlock),
            Err(mpsc::TryRecvError::Disconnected) => Err(nb::Error::Other(CanError::BusError)),
        }
    }
}

impl Drop for WebSocketTransport {
    fn drop(&mut self) {
        // Closing the producer wakes the background task, which drops the
        // WebSocket/TCP stream. Join it so a caller can immediately reconnect
        // to a single-client server without racing the old connection.
        //
        // The join is bounded because the task's only remaining await is the
        // graceful close, capped by `close_timeout`. It still blocks the
        // calling thread — see the type-level docs.
        self.tx.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn enqueue_frame(
    sender: &tokio::sync::mpsc::Sender<QueuedFrame>,
    frame: &CanFrame,
) -> nb::Result<Option<CanFrame>, CanError> {
    let queued = QueuedFrame {
        frame: *frame,
        enqueued_at: Instant::now(),
    };
    match sender.try_send(queued) {
        Ok(()) => Ok(None),
        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => Err(nb::Error::WouldBlock),
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
            Err(nb::Error::Other(CanError::BusError))
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
enum SendOutcome {
    Sent,
    Expired,
    Failed,
    TimedOut,
}

/// Write a frame only while its transmit lifetime remains. If a WebSocket
/// write itself times out, the caller must drop the socket: a cancelled sink
/// flush may still hold bytes internally, so continuing could release a stale
/// frame during a later write.
async fn send_before_expiry<S>(
    sink: &mut S,
    queued: QueuedFrame,
    max_transmit_age: Duration,
) -> SendOutcome
where
    S: futures_util::Sink<Message> + Unpin,
{
    let elapsed = queued.enqueued_at.elapsed();
    let Some(remaining) = max_transmit_age.checked_sub(elapsed) else {
        return SendOutcome::Expired;
    };

    let Some(wire) = WireFrame::new(queued.frame.raw_id() as u32, queued.frame.data()) else {
        return SendOutcome::Failed;
    };
    let (buf, len) = wire.encode();
    let message = Message::Binary(buf[..len].to_vec().into());

    match tokio::time::timeout(remaining, sink.send(message)).await {
        Ok(Ok(())) => SendOutcome::Sent,
        Ok(Err(_)) => SendOutcome::Failed,
        Err(_) => SendOutcome::TimedOut,
    }
}

/// Try to send a graceful close without allowing synchronous transport
/// destruction to wait forever on an unresponsive peer.
async fn close_before_timeout<S>(sink: &mut S, max_wait: Duration) -> bool
where
    S: futures_util::Sink<Message> + Unpin,
{
    matches!(
        tokio::time::timeout(max_wait, sink.send(Message::Close(None))).await,
        Ok(Ok(()))
    )
}

/// Decode one WebSocket message into a CANopen frame. Frames with EFF/RTR/ERR
/// flags are valid on the wire but have no meaning for CANopen and are
/// rejected here.
fn decode_frame(buf: &[u8]) -> Result<CanFrame, ()> {
    let wire = WireFrame::decode(buf).map_err(|_| ())?;
    if wire.id_word() & (CAN_EFF_FLAG | CAN_RTR_FLAG | CAN_ERR_FLAG) != 0 {
        return Err(());
    }
    CanFrame::new(wire.id_word() as u16, wire.data()).ok_or(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::pin::Pin;
    use core::task::{Context, Poll};

    struct StalledSink;

    impl futures_util::Sink<Message> for StalledSink {
        type Error = ();

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Pending
        }

        fn start_send(self: Pin<&mut Self>, _item: Message) -> Result<(), Self::Error> {
            Ok(())
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Pending
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn decodes_frame() {
        let (buf, len) = WireFrame::new(0x123, &[1, 2, 3]).unwrap().encode();
        assert_eq!(decode_frame(&buf[..len]).unwrap().raw_id(), 0x123);
        assert_eq!(decode_frame(&buf[..len]).unwrap().data(), &[1, 2, 3]);
    }

    #[test]
    fn rejects_non_canopen_wire_frames() {
        // truncated message
        assert!(decode_frame(&[0; 4]).is_err());

        // extended-id frame: valid on the wire, not valid for CANopen
        let (buf, len) = WireFrame::new(CAN_EFF_FLAG | 0x123, &[1]).unwrap().encode();
        assert!(decode_frame(&buf[..len]).is_err());
    }

    #[test]
    fn full_transmit_queue_reports_would_block() {
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        let frame = CanFrame::new(0x123, &[1]).unwrap();

        assert!(enqueue_frame(&sender, &frame).is_ok());
        assert!(matches!(
            enqueue_frame(&sender, &frame),
            Err(nb::Error::WouldBlock)
        ));
    }

    #[tokio::test]
    async fn drops_a_frame_that_expired_in_the_queue() {
        let frame = CanFrame::new(0x123, &[1]).unwrap();
        let queued = QueuedFrame {
            frame,
            enqueued_at: Instant::now() - Duration::from_millis(2),
        };
        let mut sink = futures_util::sink::drain();

        assert_eq!(
            send_before_expiry(&mut sink, queued, Duration::from_millis(1)).await,
            SendOutcome::Expired
        );
    }

    #[tokio::test]
    async fn abandons_a_socket_whose_write_outlives_the_frame() {
        let frame = CanFrame::new(0x123, &[1]).unwrap();
        let queued = QueuedFrame {
            frame,
            enqueued_at: Instant::now(),
        };

        assert_eq!(
            send_before_expiry(&mut StalledSink, queued, Duration::from_millis(1)).await,
            SendOutcome::TimedOut
        );
    }

    #[tokio::test]
    async fn bounds_the_graceful_close_wait() {
        assert!(
            !close_before_timeout(&mut StalledSink, Duration::from_millis(1)).await,
            "a stalled close must time out"
        );
    }
}
