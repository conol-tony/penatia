//! One TCP listener routes verified peers to isolated plugin instances.
//! The guest gets only the line stream. See docs/device-sessions.md.
use std::io::{self, BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use penatia_wire::{MAX_LINE, Mac, record as mac};

use crate::io::{IoError, PortInput, PortSink, SerialBackend, SerialPort};

const TICK: Duration = Duration::from_millis(50);
pub const ENDPOINT: &str = "session://device";

use std::collections::HashMap;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

#[derive(Clone)]
enum Route {
    Live {
        key: String,
        tx: mpsc::SyncSender<Peer>,
        revoked: Arc<AtomicBool>,
    },
    Removed(String),
}

#[derive(Clone, Default)]
pub struct Hub(Arc<Mutex<HashMap<String, Route>>>);

/// Hand off a bounded, unauthenticated claim to the provisioning actor.
/// The handshake worker never waits for the owner's decision.
pub type ClaimHandler = Arc<dyn Fn(String, TcpStream) + Send + Sync>;

impl Hub {
    pub fn bind(addr: SocketAddr) -> io::Result<(Self, SocketAddr)> {
        Self::bind_with_claims(addr, None)
    }

    pub fn bind_with_claims(
        addr: SocketAddr,
        claims: Option<ClaimHandler>,
    ) -> io::Result<(Self, SocketAddr)> {
        let socket = TcpListener::bind(addr)?;
        let local = socket.local_addr()?;
        socket.set_nonblocking(true)?;
        let hub = Self::default();
        let weak = Arc::downgrade(&hub.0);
        thread::Builder::new()
            .name("device listener".into())
            .spawn(move || {
                let busy = Arc::new(AtomicUsize::new(0));
                while let Some(routes) = weak.upgrade() {
                    if let Ok((stream, _)) = socket.accept() {
                        if busy.load(Ordering::Relaxed) >= 8 {
                            continue;
                        }
                        let count = busy.clone();
                        let claims = claims.clone();
                        count.fetch_add(1, Ordering::Relaxed);
                        thread::spawn(move || {
                            let _ = Hub(routes).route(stream, claims);
                            count.fetch_sub(1, Ordering::Relaxed);
                        });
                    } else {
                        thread::sleep(TICK);
                    }
                }
            })?;
        Ok((hub, local))
    }

    pub fn register(&self, id: &str, key: String) -> io::Result<Listener> {
        if key.len() != 64
            || !key
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(io::Error::other("invalid session key"));
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let revoked = Arc::new(AtomicBool::new(false));
        let mut routes = self.0.lock().unwrap();
        if routes.contains_key(id) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        routes.insert(
            id.into(),
            Route::Live {
                key,
                tx,
                revoked: revoked.clone(),
            },
        );
        Ok(Listener {
            _hub: self.clone(),
            rx: Arc::new(Mutex::new(rx)),
            revoked,
        })
    }

    pub fn revoke(&self, id: &str, token: String) {
        if let Some(Route::Live { revoked, .. }) = self
            .0
            .lock()
            .unwrap()
            .insert(id.into(), Route::Removed(token))
        {
            revoked.store(true, Ordering::Release);
        }
    }

    fn route(&self, stream: TcpStream, claims: Option<ClaimHandler>) -> io::Result<()> {
        stream.set_nonblocking(false)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(TICK))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        let mut peer = Peer::new(stream);
        let proof = match peer.challenge()? {
            Handshake::Proof(proof) => proof,
            Handshake::Claim(line) => {
                if let Some(submit) = claims {
                    let stream = peer.reader.into_inner();
                    stream.set_nonblocking(true)?;
                    submit(line, stream);
                }
                return Ok(());
            }
        };
        let body = proof.get(65..).ok_or(io::ErrorKind::InvalidData)?;
        let id = if body == b"hello" {
            "legacy"
        } else {
            let bytes = body
                .strip_prefix(b"hello ")
                .ok_or(io::ErrorKind::InvalidData)?;
            if bytes.len() != 32 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            std::str::from_utf8(bytes).map_err(|_| io::ErrorKind::InvalidData)?
        };
        let route = self
            .0
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or(io::ErrorKind::PermissionDenied)?;
        match route {
            Route::Removed(token) => writeln!(peer.reader.get_mut(), "removed {token}"),
            Route::Live { key, tx, .. } => {
                peer.key = key;
                peer.verify(&proof)?;
                tx.try_send(peer)
                    .map_err(|_| io::ErrorKind::WouldBlock.into())
            }
        }
    }
}

#[derive(Clone)]
pub struct Listener {
    _hub: Hub,
    rx: Arc<Mutex<mpsc::Receiver<Peer>>>,
    revoked: Arc<AtomicBool>,
}

impl Listener {
    fn serve(&self, outgoing: &mpsc::Receiver<Vec<u8>>, sink: &PortSink) -> io::Result<()> {
        loop {
            match outgoing.try_recv() {
                Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                Err(mpsc::TryRecvError::Empty) => {}
                Ok(_) => return Err(io::Error::other("device offline")),
            }
            match self.rx.lock().unwrap().recv_timeout(TICK) {
                Ok(mut peer) => {
                    if self.revoked.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    peer.send(b"ready")?;
                    tracing::info!("device session authenticated");
                    return peer.run(outgoing, sink, &self.revoked);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

struct Port(mpsc::SyncSender<Vec<u8>>);
impl SerialPort for Port {
    fn write(&mut self, data: &[u8]) -> Result<usize, IoError> {
        let line = data
            .strip_suffix(b"\n")
            .filter(|s| !s.is_empty() && s.len() <= MAX_LINE - 66 && !s.contains(&b'\n'))
            .ok_or_else(|| IoError::Io("expected one session line".into()))?;
        self.0
            .try_send(line.to_vec())
            .map_err(|e| IoError::Io(e.to_string()))?;
        Ok(data.len())
    }
}

impl SerialBackend for Listener {
    fn open(
        &mut self,
        endpoint: &str,
        _: u32,
        sink: PortSink,
    ) -> Result<Box<dyn SerialPort>, IoError> {
        if endpoint != ENDPOINT {
            return Err(IoError::Unsupported);
        }
        let listener = self.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("device session".into())
            .spawn(move || {
                if let Err(error) = listener.serve(&rx, &sink) {
                    tracing::warn!(%error, "device session ended");
                }
                sink(PortInput::Closed);
            })
            .map_err(|e| IoError::Io(e.to_string()))?;
        Ok(Box::new(Port(tx)))
    }
}

enum Handshake {
    Proof(Vec<u8>),
    Claim(String),
}

struct Peer {
    reader: BufReader<TcpStream>,
    partial: Vec<u8>,
    key: String,
    nonces: String,
    tx: u32,
    rx: u32,
}

impl Peer {
    fn new(socket: TcpStream) -> Self {
        Self {
            reader: BufReader::new(socket),
            partial: Vec::new(),
            key: String::new(),
            nonces: hex::encode(rand::random::<[u8; 16]>()),
            tx: 0,
            rx: 0,
        }
    }

    // Preserve partial lines across read timeouts. Bound memory and time
    // even for a client dribbling bytes before authentication.
    fn line(&mut self, until: Instant) -> io::Result<Option<Vec<u8>>> {
        loop {
            if Instant::now() >= until {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let buf = match self.reader.fill_buf() {
                Ok([]) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(b) => b,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(e),
            };
            let end = buf.iter().position(|&b| b == b'\n');
            let n = end.unwrap_or(buf.len());
            if self.partial.len() + n > MAX_LINE {
                return Err(io::ErrorKind::InvalidData.into());
            }
            self.partial.extend_from_slice(&buf[..n]);
            self.reader.consume(n + usize::from(end.is_some()));
            if end.is_some() {
                return Ok(Some(std::mem::take(&mut self.partial)));
            }
        }
    }

    fn challenge(&mut self) -> io::Result<Handshake> {
        let until = Instant::now() + Duration::from_secs(5);
        writeln!(self.reader.get_mut(), "{}", self.nonces)?;
        let nonce = loop {
            if let Some(line) = self.line(until)? {
                break line;
            }
        };
        if nonce.starts_with(b"PC2 ") {
            return Ok(Handshake::Claim(
                String::from_utf8(nonce).map_err(|_| io::ErrorKind::InvalidData)?,
            ));
        }
        if nonce.len() != 32 || !nonce.iter().all(u8::is_ascii_hexdigit) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.nonces.push_str(&String::from_utf8_lossy(&nonce));
        let proof = loop {
            if let Some(line) = self.line(until)? {
                break line;
            }
        };
        Ok(Handshake::Proof(proof))
    }

    fn verify<'b>(&mut self, record: &'b [u8]) -> io::Result<&'b [u8]> {
        if record.len() <= 65 || record[64] != b' ' {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let body = &record[65..];
        let tag = hex::decode(&record[..64]).map_err(|_| io::ErrorKind::InvalidData)?;
        mac(&self.key, &self.nonces, 'D', self.rx, body)
            .verify_slice(&tag)
            .map_err(|_| io::ErrorKind::PermissionDenied)?;
        self.rx += 1;
        Ok(body)
    }

    fn send(&mut self, body: &[u8]) -> io::Result<()> {
        let tag = mac(&self.key, &self.nonces, 'G', self.tx, body)
            .finalize()
            .into_bytes();
        self.tx += 1;
        let mut line = hex::encode(tag).into_bytes();
        line.push(b' ');
        line.extend_from_slice(body);
        line.push(b'\n');
        self.reader.get_mut().write_all(&line)
    }

    fn run(
        &mut self,
        outgoing: &mpsc::Receiver<Vec<u8>>,
        sink: &PortSink,
        revoked: &AtomicBool,
    ) -> io::Result<()> {
        let timeout = Duration::from_secs(35);
        let mut until = Instant::now() + timeout;
        loop {
            if revoked.load(Ordering::Acquire) {
                return self.send(b"leave");
            }
            match outgoing.try_recv() {
                Ok(line) => self.send(&line)?,
                Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                Err(mpsc::TryRecvError::Empty) => {}
            }
            if let Some(record) = self.line(until)? {
                if revoked.load(Ordering::Acquire) {
                    return self.send(b"leave");
                }
                let mut data = self.verify(&record)?.to_vec();
                data.push(b'\n');
                sink(PortInput::Data(data));
                self.send(b".")?;
                until = Instant::now() + timeout;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(reader: &mut BufReader<TcpStream>) -> String {
        let mut text = String::new();
        reader.read_line(&mut text).unwrap();
        text.trim_end().to_owned()
    }

    #[test]
    fn matches_the_sf32_known_answer() {
        let tag = mac(
            &"0".repeat(64),
            &("1".repeat(32) + &"2".repeat(32)),
            'G',
            0,
            b"ready",
        );
        assert_eq!(
            hex::encode(tag.finalize().into_bytes()),
            "7987f970ff107bcc59ce1f3f3ea1f0e53e23f000c156721f9e9de9c8683cf3d0"
        );
    }

    #[test]
    fn only_authenticated_non_replayed_frames_reach_the_guest() {
        let key = "a".repeat(64);
        let (hub, addr) = Hub::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let mut listener = hub.register("legacy", key.clone()).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut port = listener
            .open(
                ENDPOINT,
                0,
                Box::new(move |input| {
                    let _ = tx.send(input);
                }),
            )
            .unwrap();
        let connect = || {
            let s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            BufReader::new(s)
        };
        let nonce = "b".repeat(32);
        let mut bad = connect();
        let first = read(&mut bad);
        writeln!(bad.get_mut(), "{nonce}\n{} hello", "0".repeat(64)).unwrap();
        assert!(read(&mut bad).is_empty());
        assert!(rx.try_recv().is_err());

        let mut device = connect();
        let challenge = read(&mut device);
        assert_ne!(challenge, first);
        let nonces = challenge + &nonce;
        let line = |dir, seq, text: &str| {
            let tag = mac(&key, &nonces, dir, seq, text.as_bytes())
                .finalize()
                .into_bytes();
            format!("{} {text}", hex::encode(tag))
        };
        writeln!(device.get_mut(), "{nonce}\n{}", line('D', 0, "hello")).unwrap();
        assert_eq!(read(&mut device), line('G', 0, "ready"));
        let report = line('D', 1, "{}");
        writeln!(device.get_mut(), "{report}").unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            PortInput::Data(b"{}\n".to_vec())
        );
        assert_eq!(read(&mut device), line('G', 1, "."));
        port.write(b"set 42 ac temp 25.5\n").unwrap();
        assert_eq!(read(&mut device), line('G', 2, "set 42 ac temp 25.5"));
        writeln!(device.get_mut(), "{report}").unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            PortInput::Closed
        );
    }

    /// A computer sends its host record, waits for the acknowledgement, then
    /// sends its Conol record. Removal can meet either one.
    #[test]
    fn removal_answers_either_exchange_with_a_signed_leave() {
        let key = "a".repeat(64);
        let nonce = "b".repeat(32);
        for acknowledged in [0, 1] {
            let (hub, addr) = Hub::bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let mut listener = hub.register("legacy", key.clone()).unwrap();
            let _port = listener.open(ENDPOINT, 0, Box::new(|_| {})).unwrap();
            let stream = TcpStream::connect(addr).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut device = BufReader::new(stream);
            let nonces = read(&mut device) + &nonce;
            let line = |dir, seq, text: &str| {
                let tag = mac(&key, &nonces, dir, seq, text.as_bytes())
                    .finalize()
                    .into_bytes();
                format!("{} {text}", hex::encode(tag))
            };
            writeln!(device.get_mut(), "{nonce}\n{}", line('D', 0, "hello")).unwrap();
            assert_eq!(read(&mut device), line('G', 0, "ready"));
            let records = ["{}", r#"{"conol":{"v":1,"e":[null,null,null]}}"#];
            for (seq, record) in (1..).zip(&records[..acknowledged]) {
                writeln!(device.get_mut(), "{}", line('D', seq, record)).unwrap();
                assert_eq!(read(&mut device), line('G', seq, "."));
            }
            hub.revoke("legacy", String::new());
            let seq = acknowledged as u32 + 1;
            writeln!(
                device.get_mut(),
                "{}",
                line('D', seq, records[acknowledged])
            )
            .unwrap();
            assert_eq!(read(&mut device), line('G', seq, "leave"));
        }
    }
}
