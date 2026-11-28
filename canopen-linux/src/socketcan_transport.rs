use canopen_core::transport::{CanError, CanFrame};
use socketcan::{CanDataFrame, CanSocket, EmbeddedFrame, Frame as ScFrame, Socket, StandardId};

/// CAN transport using Linux SocketCAN, implementing `embedded_can::nb::Can`.
///
/// Uses non-blocking mode internally so `receive()` returns `WouldBlock`
/// when no frame is available.
pub struct SocketcanTransport {
    socket: CanSocket,
}

fn map_transmit_error(error: std::io::Error) -> nb::Error<CanError> {
    if error.kind() == std::io::ErrorKind::WouldBlock || error.raw_os_error() == Some(libc::ENOBUFS)
    {
        nb::Error::WouldBlock
    } else {
        nb::Error::Other(CanError::BusError)
    }
}

fn sc_frame_to_canframe(frame: &socketcan::CanFrame) -> Option<CanFrame> {
    match frame {
        socketcan::CanFrame::Data(df) if !df.is_extended() => {
            let id = df.raw_id() as u16;
            CanFrame::new(id, df.data())
        }
        _ => None,
    }
}

impl SocketcanTransport {
    /// Open a CAN interface (e.g., "can0", "vcan0").
    pub fn open(ifname: &str) -> std::io::Result<Self> {
        let socket = CanSocket::open(ifname)?;
        socket.set_nonblocking(true)?;
        Ok(Self { socket })
    }

    /// Get a reference to the underlying socket.
    pub fn socket(&self) -> &CanSocket {
        &self.socket
    }

    /// Set a receive timeout. Useful for blocking reads in test harnesses.
    pub fn set_read_timeout(&self, timeout: std::time::Duration) -> std::io::Result<()> {
        self.socket.set_read_timeout(timeout)
    }

    /// Blocking receive with timeout. Returns None on timeout.
    pub fn recv_blocking(&self, timeout: std::time::Duration) -> Option<CanFrame> {
        let start = std::time::Instant::now();
        loop {
            let remaining = timeout.saturating_sub(start.elapsed());
            match self.socket.read_frame_timeout(remaining) {
                Ok(frame) => {
                    if let Some(frame) = sc_frame_to_canframe(&frame) {
                        return Some(frame);
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
                    ) => {}
                Err(_) => return None,
            }
            if start.elapsed() >= timeout {
                return None;
            }
        }
    }
}

impl embedded_can::nb::Can for SocketcanTransport {
    type Frame = CanFrame;
    type Error = CanError;

    fn transmit(&mut self, frame: &Self::Frame) -> nb::Result<Option<Self::Frame>, Self::Error> {
        let id = StandardId::new(frame.raw_id()).ok_or(nb::Error::Other(CanError::BusError))?;
        let sc_frame =
            CanDataFrame::new(id, frame.data()).ok_or(nb::Error::Other(CanError::BusError))?;
        self.socket
            .write_frame(&sc_frame)
            .map_err(map_transmit_error)?;
        Ok(None)
    }

    fn receive(&mut self) -> nb::Result<Self::Frame, Self::Error> {
        loop {
            match self.socket.read_frame() {
                Ok(frame) => {
                    if let Some(frame) = sc_frame_to_canframe(&frame) {
                        return Ok(frame);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    return Err(nb::Error::WouldBlock);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return Err(nb::Error::Other(CanError::BusError)),
            }
        }
    }
}
