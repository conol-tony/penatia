//! Real serial ports for `host.serial`.
//!
//! A serial *endpoint* is one of:
//!
//! * a local device path — `/dev/ttyACM0`, `/dev/cu.usbmodem5B910815801`;
//! * `tcp://host:port` — a TCP serial bridge. A container cannot see the
//!   host's serial devices on every platform (Docker Desktop for macOS runs in
//!   a VM), so the device is bridged on the host and reached over TCP. The
//!   bridge owns the line settings; `baud` is not applied here.
//!
//! Either way the port is a byte pipe: a reader thread delivers what arrives
//! to the sink, and writes go out with a timeout.
//!
//! Built on `rustix` (termios, poll). The usual crate, `serialport`, is
//! MPL-2.0, which the licence constraint excludes.

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_setfl};
use rustix::termios::{ControlModes, QueueSelector, SpecialCodeIndex, tcflush, tcgetattr};

use crate::io::{IoError, PortInput, PortSink, SerialBackend, SerialPort};

/// Bound the wait before checking for outgoing TCP data or a closed port.
const READ_POLL: Duration = Duration::from_millis(25);
/// A write that cannot make progress for this long fails.
const WRITE_TIMEOUT: Duration = Duration::from_secs(1);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// Where a serial port is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Endpoint {
    Device(String),
    Tcp(String),
}

impl Endpoint {
    pub fn parse(endpoint: &str) -> Result<Self, IoError> {
        if let Some(address) = endpoint.strip_prefix("tcp://") {
            let has_port = address
                .rsplit_once(':')
                .is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok());
            if !has_port {
                return Err(IoError::Io(format!("`{endpoint}` is not tcp://host:port")));
            }
            return Ok(Self::Tcp(address.to_owned()));
        }
        if endpoint.starts_with('/') {
            return Ok(Self::Device(endpoint.to_owned()));
        }
        Err(IoError::Io(format!(
            "`{endpoint}` is neither a device path nor tcp://host:port"
        )))
    }
}

fn io_error(context: &str, err: impl std::fmt::Display) -> IoError {
    IoError::Io(format!("{context}: {err}"))
}

/// Opens local serial devices and TCP serial bridges.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemSerial;

impl SerialBackend for SystemSerial {
    fn open(
        &mut self,
        endpoint: &str,
        baud: u32,
        sink: PortSink,
    ) -> Result<Box<dyn SerialPort>, IoError> {
        let closed = Arc::new(AtomicBool::new(false));
        let port: Box<dyn SerialPort> = match Endpoint::parse(endpoint)? {
            Endpoint::Device(path) => {
                let file = open_device(&path, baud)?;
                let reader = file.try_clone().map_err(|err| io_error(&path, err))?;
                // A tty read with VMIN = 0 returns 0 bytes on timeout.
                spawn_reader(endpoint, reader, closed.clone(), sink)?;
                Box::new(DevicePort { file, closed })
            }
            Endpoint::Tcp(address) => {
                // DNS and TCP connect can outlast a guest call's epoch deadline.
                // Give each handle its own worker. Failure is a SerialClosed
                // event, including when the peer is absent at startup.
                let (tx, rx) = mpsc::sync_channel(8);
                let stop = closed.clone();
                thread::Builder::new()
                    .name(format!("serial {endpoint}"))
                    .spawn(move || {
                        let result = serve_tcp(&address, &rx, &stop, &sink);
                        if !stop.load(Ordering::Acquire) {
                            if let Err(error) = result {
                                tracing::warn!(%address, %error, "TCP serial connection failed");
                            }
                            sink(PortInput::Closed);
                        }
                    })
                    .map_err(|err| io_error(endpoint, err))?;
                Box::new(TcpPort { tx, closed })
            }
        };
        Ok(port)
    }
}

/// Open a tty raw, 8N1, no flow control, at `baud`.
fn open_device(path: &str, baud: u32) -> Result<File, IoError> {
    let err = |what: &str, err: rustix::io::Errno| io_error(&format!("{path}: {what}"), err);
    // Non-blocking so the open does not wait for carrier detect; no
    // controlling terminal.
    let flags = OFlags::NOCTTY | OFlags::NONBLOCK;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(i32::try_from(flags.bits()).unwrap_or_default())
        .open(path)
        .map_err(|err| io_error(path, err))?;

    let mut termios = tcgetattr(&file).map_err(|e| err("tcgetattr", e))?;
    termios.make_raw();
    termios.control_modes |= ControlModes::CLOCAL | ControlModes::CREAD | ControlModes::CS8;
    termios.control_modes &= !(ControlModes::PARENB | ControlModes::CSTOPB | ControlModes::CRTSCTS);
    // Reads return what is there, or nothing after 100 ms.
    termios.special_codes[SpecialCodeIndex::VMIN] = 0;
    termios.special_codes[SpecialCodeIndex::VTIME] = 1;
    line_speed::apply(&file, &mut termios, baud).map_err(|e| err("setting the baud rate", e))?;

    fcntl_setfl(&file, OFlags::empty()).map_err(|e| err("fcntl", e))?;
    // Drop whatever was buffered before we arrived.
    tcflush(&file, QueueSelector::IOFlush).map_err(|e| err("tcflush", e))?;
    Ok(file)
}

/// Setting the line speed, including rates termios has no constant for
/// (1 000 000 baud on the SF32 console).
#[cfg(not(target_vendor = "apple"))]
mod line_speed {
    use std::fs::File;

    use rustix::termios::{OptionalActions, Termios, tcsetattr};

    /// On Linux rustix encodes an arbitrary rate with `BOTHER`.
    pub fn apply(file: &File, termios: &mut Termios, baud: u32) -> rustix::io::Result<()> {
        termios.set_speed(baud)?;
        tcsetattr(file, OptionalActions::Now, termios)
    }
}

#[cfg(target_vendor = "apple")]
mod line_speed {
    use std::fs::File;

    use rustix::ioctl::{Setter, ioctl, opcode};
    use rustix::termios::{OptionalActions, Termios, tcsetattr};

    /// The rates `tcsetattr` accepts on macOS.
    const STANDARD: [u32; 12] = [
        1200, 1800, 2400, 4800, 9600, 19_200, 38_400, 57_600, 76_800, 115_200, 230_400, 7200,
    ];

    /// `IOSSIOSPEED`, `_IOW('T', 2, speed_t)` from `<IOKit/serial/ioss.h>`:
    /// set any rate the driver supports.
    type Speed = std::ffi::c_ulong;
    const IOSSIOSPEED: rustix::ioctl::Opcode = opcode::write::<Speed>(b'T', 2);

    pub fn apply(file: &File, termios: &mut Termios, baud: u32) -> rustix::io::Result<()> {
        if STANDARD.contains(&baud) {
            termios.set_speed(baud)?;
            return tcsetattr(file, OptionalActions::Now, termios);
        }
        // `tcsetattr` rejects a non-standard rate: apply the rest of the
        // settings at a placeholder rate, then set the real one.
        termios.set_speed(115_200)?;
        tcsetattr(file, OptionalActions::Now, termios)?;
        // SAFETY: IOSSIOSPEED takes a pointer to a `speed_t`, which is what
        // `Setter<_, Speed>` passes; the kernel only reads it.
        #[allow(unsafe_code)]
        unsafe {
            ioctl(file, Setter::<IOSSIOSPEED, Speed>::new(Speed::from(baud)))
        }
    }
}

fn connect(address: &str) -> Result<TcpStream, IoError> {
    let resolved = address
        .to_socket_addrs()
        .map_err(|err| io_error(address, err))?;
    let mut last = IoError::Io(format!("{address}: no address"));
    for socket in resolved {
        match TcpStream::connect_timeout(&socket, CONNECT_TIMEOUT) {
            Ok(stream) => {
                let configured = stream
                    .set_nodelay(true)
                    .and_then(|()| stream.set_read_timeout(Some(READ_POLL)))
                    .and_then(|()| stream.set_write_timeout(Some(WRITE_TIMEOUT)));
                configured.map_err(|err| io_error(address, err))?;
                return Ok(stream);
            }
            Err(err) => last = io_error(address, err),
        }
    }
    Err(last)
}

/// Deliver what the port receives until it closes or its owner drops it.
fn spawn_reader(
    endpoint: &str,
    mut reader: impl Read + Send + 'static,
    closed: Arc<AtomicBool>,
    sink: PortSink,
) -> Result<(), IoError> {
    let read_loop = move || {
        let mut buffer = [0u8; 1024];
        while !closed.load(Ordering::Relaxed) {
            match reader.read(&mut buffer) {
                Ok(0) => {}
                Ok(n) => sink(PortInput::Data(buffer[..n].to_vec())),
                Err(err) if is_retry(err.kind()) => {}
                Err(_) => break,
            }
        }
        // Tell the plugin only if the port went away on its own.
        if !closed.load(Ordering::Relaxed) {
            sink(PortInput::Closed);
        }
    };
    thread::Builder::new()
        .name(format!("serial {endpoint}"))
        .spawn(read_loop)
        .map(|_| ())
        .map_err(|err| io_error(endpoint, err))
}

fn is_retry(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
    )
}

struct DevicePort {
    file: File,
    closed: Arc<AtomicBool>,
}

impl SerialPort for DevicePort {
    fn write(&mut self, data: &[u8]) -> Result<usize, IoError> {
        let mut written = 0;
        while written < data.len() {
            let timeout = Timespec::try_from(WRITE_TIMEOUT).ok();
            let mut fds = [PollFd::new(&self.file, PollFlags::OUT)];
            let ready =
                poll(&mut fds, timeout.as_ref()).map_err(|err| io_error("serial write", err))?;
            if ready == 0 {
                return Err(IoError::Io("serial write timed out".to_owned()));
            }
            match self.file.write(&data[written..]) {
                Ok(n) => written += n,
                Err(err) if is_retry(err.kind()) => {}
                Err(err) => return Err(io_error("serial write", err)),
            }
        }
        Ok(written)
    }
}

impl Drop for DevicePort {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Relaxed);
    }
}

/// A bounded write queue belongs to one connection attempt only. In
/// particular, never flush queued commands after its handle was dropped.
fn serve_tcp(
    address: &str,
    rx: &mpsc::Receiver<Vec<u8>>,
    closed: &AtomicBool,
    sink: &PortSink,
) -> Result<(), IoError> {
    let mut stream = connect(address)?;
    let mut buffer = [0u8; 1024];
    while !closed.load(Ordering::Acquire) {
        for data in rx.try_iter() {
            if closed.load(Ordering::Acquire) {
                return Ok(());
            }
            stream
                .write_all(&data)
                .map_err(|err| io_error("serial bridge write", err))?;
        }
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => sink(PortInput::Data(buffer[..n].to_vec())),
            Err(err) if is_retry(err.kind()) => {}
            Err(err) => return Err(io_error("serial bridge read", err)),
        }
    }
    Ok(())
}

struct TcpPort {
    tx: mpsc::SyncSender<Vec<u8>>,
    closed: Arc<AtomicBool>,
}

impl SerialPort for TcpPort {
    fn write(&mut self, data: &[u8]) -> Result<usize, IoError> {
        self.tx
            .try_send(data.to_vec())
            .map_err(|err| io_error("serial bridge write", err))?;
        Ok(data.len())
    }
}

impl Drop for TcpPort {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_are_device_paths_or_tcp_urls() {
        assert_eq!(
            Endpoint::parse("/dev/cu.usbmodem5B910815801"),
            Ok(Endpoint::Device("/dev/cu.usbmodem5B910815801".into()))
        );
        assert_eq!(
            Endpoint::parse("tcp://host.docker.internal:7777"),
            Ok(Endpoint::Tcp("host.docker.internal:7777".into()))
        );
        for bad in [
            "ttyACM0",
            "tcp://host",
            "tcp://:7777",
            "tcp://host:port",
            "udp://h:1",
            "",
        ] {
            assert!(Endpoint::parse(bad).is_err(), "{bad}");
        }
    }
}
