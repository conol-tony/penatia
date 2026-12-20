//! `penatia serial-bridge`: carry a local serial port over TCP.
//!
//! A container on Docker Desktop cannot open the host's serial devices. Run
//! this on the host; the gateway in the container then reaches the port as
//! `tcp://host.docker.internal:<port>`. It is a plain byte pipe (what
//! `socat tcp-listen:…,fork /dev/…,raw` does), built on the same serial
//! backend the plugin host uses. No authentication: listen on loopback.

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use penatia_plugin_host::io::{PortInput, SerialBackend, SerialPort};
use penatia_plugin_host::serial::SystemSerial;

#[derive(clap::Args)]
pub struct BridgeArgs {
    /// The serial device, e.g. /dev/cu.usbmodemXXXX or /dev/ttyACM0.
    #[arg(long)]
    device: String,
    #[arg(long, default_value_t = 1_000_000)]
    baud: u32,
    /// Where to listen. Anyone who can connect controls the device.
    #[arg(long, default_value = "127.0.0.1:7777")]
    listen: SocketAddr,
}

type Client = Arc<Mutex<Option<TcpStream>>>;

fn drop_client(client: &Client) {
    if let Ok(mut slot) = client.lock()
        && let Some(stream) = slot.take()
    {
        let _ = stream.shutdown(Shutdown::Both);
    }
}

pub fn run(args: &BridgeArgs) -> Result<()> {
    let listener =
        TcpListener::bind(args.listen).with_context(|| format!("listening on {}", args.listen))?;
    listener.set_nonblocking(true)?;
    tracing::info!(device = %args.device, baud = args.baud, listen = %args.listen, "serial bridge");

    loop {
        let client: Client = Arc::default();
        let closed = Arc::new(AtomicBool::new(false));
        let sink = {
            let client = client.clone();
            let closed = closed.clone();
            Box::new(move |input| match input {
                // Device → client. With nobody connected the bytes are dropped.
                PortInput::Data(data) => {
                    let Ok(mut slot) = client.lock() else { return };
                    if let Some(stream) = slot.as_mut()
                        && stream.write_all(&data).is_err()
                    {
                        *slot = None;
                    }
                }
                PortInput::Closed => closed.store(true, Ordering::SeqCst),
            })
        };
        let mut port = match SystemSerial.open(&args.device, args.baud, sink) {
            Ok(port) => port,
            Err(err) => {
                tracing::warn!(device = %args.device, %err, "cannot open the device; retrying");
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
        };
        tracing::info!(device = %args.device, "device open");
        serve_device(&listener, port.as_mut(), &client, &closed);
        drop_client(&client);
        tracing::warn!(device = %args.device, "device closed; reopening");
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Pipe bytes until the device goes away. One client at a time: a new
/// connection replaces the old one (the gateway reconnecting after a restart).
fn serve_device(
    listener: &TcpListener,
    port: &mut dyn SerialPort,
    client: &Client,
    closed: &AtomicBool,
) {
    let mut reader: Option<TcpStream> = None;
    let mut buffer = [0u8; 4096];
    while !closed.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, peer)) => {
                let prepared = stream
                    .set_nonblocking(false)
                    .and_then(|()| stream.set_nodelay(true))
                    .and_then(|()| stream.set_read_timeout(Some(Duration::from_millis(100))))
                    .and_then(|()| stream.set_write_timeout(Some(Duration::from_secs(1))))
                    .and_then(|()| stream.try_clone());
                match prepared {
                    Ok(writer) => {
                        drop_client(client);
                        tracing::info!(%peer, "client connected");
                        if let Ok(mut slot) = client.lock() {
                            *slot = Some(writer);
                        }
                        reader = Some(stream);
                    }
                    Err(err) => tracing::warn!(%peer, %err, "client refused"),
                }
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {}
            Err(err) => tracing::warn!(%err, "accept failed"),
        }

        let Some(stream) = reader.as_mut() else {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        // Client → device.
        match stream.read(&mut buffer) {
            Ok(0) => {
                tracing::info!("client disconnected");
                drop_client(client);
                reader = None;
            }
            Ok(count) => {
                if let Err(err) = port.write(&buffer[..count]) {
                    tracing::warn!(%err, "writing to the device");
                    return;
                }
            }
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => {
                drop_client(client);
                reader = None;
            }
        }
    }
}
