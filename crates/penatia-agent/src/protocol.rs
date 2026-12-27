use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpStream, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use penatia_wire::{self as wire, Mac};
use serde::{Deserialize, Serialize};

// Hex MAC, separator and newline.
const FRAMING: usize = 66;

#[cfg(any(unix, test))]
pub fn encode_host(mut report: penatia_plugin_host_monitor::Report) -> Result<String> {
    // A long or heavily escaped path must never break the entire session.
    let volumes = std::mem::take(&mut report.volumes);
    let mut size = serde_json::to_vec(&report)?.len() + FRAMING + r#","volumes":[]"#.len();
    for volume in volumes {
        let cost = serde_json::to_vec(&volume)?.len() + usize::from(!report.volumes.is_empty());
        if size + cost <= wire::MAX_LINE {
            size += cost;
            report.volumes.push(volume);
        }
    }
    Ok(serde_json::to_string(&report)?)
}

const TIMEOUT: Duration = Duration::from_secs(5);
const MODEL: &str = std::env::consts::OS;

#[derive(Debug, PartialEq)]
pub struct Address {
    host: String,
    port: u16,
}

impl std::str::FromStr for Address {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        let (host, port) = s.split_once(':').context("Expected gateway HOST:PORT")?;
        ensure!(
            wire::valid_host(host) && port.bytes().all(|b| b.is_ascii_digit()),
            "Expected gateway HOST:PORT"
        );
        let port = port.parse().context("Invalid gateway port")?;
        ensure!(port != 0, "Invalid gateway port");
        Ok(Self {
            host: host.into(),
            port,
        })
    }
}

fn dial(host: &str, port: u16) -> Result<TcpStream> {
    let mut last = None;
    for addr in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, TIMEOUT) {
            Ok(socket) => {
                socket.set_read_timeout(Some(TIMEOUT))?;
                socket.set_write_timeout(Some(TIMEOUT))?;
                socket.set_nodelay(true)?;
                return Ok(socket);
            }
            Err(error) => last = Some(error),
        }
    }
    Err(last.context("No gateway address")?.into())
}

#[derive(Serialize, Deserialize)]
pub struct Gateway {
    pub id: String,
    host: String,
    port: u16,
    key: String,
}

impl Gateway {
    pub fn valid(&self) -> bool {
        wire::is_hex(&self.id, 32)
            && wire::valid_host(&self.host)
            && self.port != 0
            && wire::is_hex(&self.key, 64)
    }

    pub fn route(&mut self, address: &Address) {
        self.host.clone_from(&address.host);
        self.port = address.port;
    }

    pub fn connect(&self) -> Result<Session<'_>> {
        Session::new(self, dial(&self.host, self.port)?)
    }
}

struct Discovery {
    id: String,
    private: wire::SecretKey,
}

impl Discovery {
    fn new() -> Self {
        Self {
            id: nonce(),
            private: wire::ephemeral(),
        }
    }

    fn announcement(&self) -> String {
        format!(
            "PD2 {} host {MODEL} 2 {}",
            self.id,
            wire::point(&self.private)
        )
    }

    fn claim(&self, target: &Address, hostname: &str) -> Result<Gateway> {
        let mut reader = BufReader::new(dial(&target.host, target.port)?);
        ensure!(
            wire::is_hex(&line(&mut reader)?, 32),
            "Invalid gateway challenge"
        );
        writeln!(
            reader.get_mut(),
            "PC2 {} host {MODEL} 2 {} via {hostname} {} {}",
            self.id,
            wire::point(&self.private),
            target.host,
            target.port
        )?;
        // The gateway holds the claim for up to 150 seconds awaiting owner approval.
        let wait = Duration::from_secs(160);
        reader.get_mut().set_read_timeout(Some(wait))?;
        let packet = read_line(&mut reader, wait)?;
        self.accept(&packet)
            .filter(|g| g.host == target.host && g.port == target.port)
            .context("Invalid offer for configured gateway")
    }

    fn accept(&self, packet: &str) -> Option<Gateway> {
        let (body, tag) = packet.rsplit_once(' ')?;
        let prefix = format!("PG2 {} host {MODEL} 2 ", self.id);
        let mut fields = body.strip_prefix(&prefix)?.split(' ');
        let host = fields.next()?;
        let port = fields.next()?;
        if !wire::valid_host(host) || !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let port = port.parse::<u16>().ok()?;
        if port == 0 {
            return None;
        }
        let peer = wire::public_key(fields.next()?)?;
        if fields.next().is_some() {
            return None;
        }
        let key = wire::credential(&self.private, &peer, &self.id, body);
        wire::verified(&key, body, tag).then(|| Gateway {
            id: self.id.clone(),
            host: host.into(),
            port,
            key,
        })
    }
}

pub fn discover(target: Option<&Address>) -> Result<Gateway> {
    let device = Discovery::new();
    eprintln!("Ready to adopt · {} · {MODEL}", &device.id[..8]);
    if let Some(target) = target {
        let hostname = sysinfo::System::host_name()
            .filter(|s| wire::valid_host(s))
            .unwrap_or_else(|| MODEL.into());
        let mut delay = 1;
        loop {
            match device.claim(target, &hostname) {
                Ok(gateway) => return Ok(gateway),
                Err(e) => {
                    eprintln!("TCP claim: {e}. Retrying in {delay}s");
                    std::thread::sleep(Duration::from_secs(delay));
                    delay = (delay * 2).min(60);
                }
            }
        }
    }
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.set_broadcast(true)?;
    let packet = device.announcement();
    let mut buf = [0; 384];
    loop {
        // Keep the same enrollment ID across lost broadcasts and Wi-Fi changes.
        if let Err(e) = socket.send_to(packet.as_bytes(), (Ipv4Addr::BROADCAST, 14627)) {
            eprintln!("Discovery: {e}");
        }
        let until = Instant::now() + TIMEOUT;
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            socket.set_read_timeout(Some(left.max(Duration::from_millis(1))))?;
            let Ok((n, _)) = socket.recv_from(&mut buf) else {
                break;
            };
            if n < buf.len()
                && let Ok(text) = std::str::from_utf8(&buf[..n])
                && let Some(gateway) = device.accept(text)
            {
                return Ok(gateway);
            }
        }
    }
}

fn nonce() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}

fn line(reader: &mut BufReader<TcpStream>) -> Result<String> {
    read_line(reader, TIMEOUT)
}

fn read_line(reader: &mut BufReader<TcpStream>, timeout: Duration) -> Result<String> {
    let until = Instant::now() + timeout;
    let mut line = Vec::new();
    loop {
        ensure!(Instant::now() < until, "Gateway timed out");
        let chunk = reader.fill_buf()?;
        ensure!(!chunk.is_empty(), "Gateway disconnected");
        let end = chunk.iter().position(|&b| b == b'\n');
        let n = end.unwrap_or(chunk.len());
        ensure!(line.len() + n <= wire::MAX_LINE, "Oversized record");
        line.extend_from_slice(&chunk[..n]);
        reader.consume(n + usize::from(end.is_some()));
        if end.is_some() {
            return Ok(String::from_utf8(line)?);
        }
    }
}

pub enum Reply {
    Accepted,
    Removed,
}

pub struct Session<'a> {
    gateway: &'a Gateway,
    reader: BufReader<TcpStream>,
    nonces: String,
    // Read-only sessions have exactly one reply per request.
    seq: u32,
}

impl<'a> Session<'a> {
    fn new(gateway: &'a Gateway, socket: TcpStream) -> Result<Self> {
        let mut reader = BufReader::new(socket);
        let challenge = line(&mut reader)?;
        ensure!(wire::is_hex(&challenge, 32), "Invalid gateway challenge");
        let device = nonce();
        writeln!(reader.get_mut(), "{device}")?;
        Ok(Self {
            gateway,
            reader,
            nonces: challenge + &device,
            seq: 0,
        })
    }

    pub fn hello(&mut self) -> Result<Reply> {
        self.exchange(&format!("hello {}", self.gateway.id))
    }

    pub fn report(&mut self, host: &str, conol: Option<&str>) -> Result<Reply> {
        match (self.exchange(host)?, conol) {
            (Reply::Accepted, Some(record)) => self.exchange(record),
            (reply, _) => Ok(reply),
        }
    }

    pub fn extra(&mut self, line: &str) -> Result<Reply> {
        self.exchange(line)
    }

    fn exchange(&mut self, data: &str) -> Result<Reply> {
        ensure!(
            data.len() + FRAMING <= wire::MAX_LINE && !data.contains('\n'),
            "Invalid report size"
        );
        let key = &self.gateway.key;
        let tag = wire::record(key, &self.nonces, 'D', self.seq, data.as_bytes())
            .finalize()
            .into_bytes();
        writeln!(self.reader.get_mut(), "{} {data}", hex::encode(tag))?;
        let response = line(&mut self.reader)?;
        let (tag, body) = response.split_once(' ').context("Invalid gateway reply")?;
        if self.seq == 0 && tag == "removed" {
            ensure!(
                wire::verified(key, &format!("remove {}", self.gateway.id), body),
                "Invalid release token"
            );
            return Ok(Reply::Removed);
        }
        ensure!(
            wire::is_hex(tag, 64)
                && wire::record(key, &self.nonces, 'G', self.seq, body.as_bytes())
                    .verify_slice(&hex::decode(tag)?)
                    .is_ok(),
            "Gateway authentication failed"
        );
        match (self.seq, body) {
            (0, "ready") => (),
            (0, _) => bail!("Expected ready"),
            (_, "leave") => return Ok(Reply::Removed),
            (_, ".") => (),
            _ => bail!("Expected acknowledgement"),
        }
        self.seq = self.seq.checked_add(1).context("Session complete")?;
        Ok(Reply::Accepted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::TcpListener, thread};

    #[test]
    fn tcp_claim_uses_its_own_connected_stream_and_pins_destination() {
        for bad in [
            "host",
            "example.org:0",
            "host:65536",
            "bad/name:10",
            "host:1:2",
        ] {
            assert!(bad.parse::<Address>().is_err());
        }
        for redirect in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let target: Address = listener.local_addr().unwrap().to_string().parse().unwrap();
            let d = Discovery::new();
            let expected = format!(
                "PC2 {} host {MODEL} 2 {} via build-box 127.0.0.1 {}",
                d.id,
                wire::point(&d.private),
                target.port
            );
            let port = target.port;
            let id = d.id.clone();
            let server = thread::spawn(move || {
                let mut r = BufReader::new(listener.accept().unwrap().0);
                r.get_ref().set_read_timeout(Some(TIMEOUT)).unwrap();
                writeln!(r.get_mut(), "{}", nonce()).unwrap();
                let packet = line(&mut r).unwrap();
                assert_eq!(packet, expected);
                let peer = wire::public_key(packet.split(' ').nth(5).unwrap()).unwrap();
                let private = wire::ephemeral();
                let host = if redirect {
                    "other.example"
                } else {
                    "127.0.0.1"
                };
                let offer = format!(
                    "PG2 {id} host {MODEL} 2 {host} {port} {}",
                    wire::point(&private)
                );
                let key = wire::credential(&private, &peer, &id, &offer);
                writeln!(r.get_mut(), "{offer} {}", wire::tag(&key, &offer)).unwrap();
                key
            });
            let result = d.claim(&target, "build-box");
            let key = server.join().unwrap();
            if redirect {
                assert!(result.is_err());
            } else {
                assert!(result.unwrap().key == key);
            }
        }
    }

    #[test]
    fn offer_is_bound_to_identity_profile_and_destination() {
        let d = Discovery::new();
        let private = wire::ephemeral();
        let peer = wire::public_key(d.announcement().split(' ').next_back().unwrap()).unwrap();
        let offer = |model: &str, host: &str, port: u16| {
            let b = format!(
                "PG2 {} host {model} 2 {host} {port} {}",
                d.id,
                wire::point(&private)
            );
            let key = wire::credential(&private, &peer, &d.id, &b);
            (format!("{b} {}", wire::tag(&key, &b)), key)
        };
        let (packet, key) = offer(MODEL, "gateway", 14626);
        let gateway = d.accept(&packet).unwrap();
        assert!(gateway.valid() && gateway.key == key);
        assert!(Discovery::new().accept(&packet).is_none());
        assert!(d.accept(&packet.replace("gateway", "other")).is_none());
        assert!(d.accept(&offer("sf32", "gateway", 14626).0).is_none());
        assert!(d.accept(&offer(MODEL, "bad/name", 14626).0).is_none());
        assert!(d.accept(&offer(MODEL, "gateway", 0).0).is_none());
        assert!(d.accept(&(packet + "\n")).is_none());
    }

    #[test]
    fn persistent_session_rejects_replay_and_checks_revocation() {
        const CONOL: &str = r#"{"conol":{"v":1,"e":[["prod","offline"],null,null]}}"#;
        for mode in ["leave", "replay", "removed", "forged", "conol", "legacy"] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let gateway = Gateway {
                key: "a".repeat(64),
                id: "b".repeat(32),
                host: "127.0.0.1".into(),
                port: listener.local_addr().unwrap().port(),
            };
            let server = thread::spawn(move || {
                let mut r = BufReader::new(listener.accept().unwrap().0);
                r.get_ref().set_read_timeout(Some(TIMEOUT)).unwrap();
                let challenge = nonce();
                writeln!(r.get_mut(), "{challenge}").unwrap();
                let nonces = challenge + &line(&mut r).unwrap();
                let key = "a".repeat(64);
                let sign = |dir: char, seq: u32, body: &str| {
                    let tag = wire::tag(&key, &format!("P1{dir}{nonces}{seq:08x}{body}"));
                    format!("{tag} {body}")
                };
                let id = "b".repeat(32);
                assert_eq!(line(&mut r).unwrap(), sign('D', 0, &format!("hello {id}")));
                if matches!(mode, "removed" | "forged") {
                    let token = if mode == "forged" {
                        "0".repeat(64)
                    } else {
                        wire::tag(&key, &format!("remove {id}"))
                    };
                    writeln!(r.get_mut(), "removed {token}").unwrap();
                    return;
                }
                writeln!(r.get_mut(), "{}", sign('G', 0, "ready")).unwrap();
                let last = if mode == "legacy" { 3 } else { 2 };
                for seq in 1..=last {
                    let data = if seq == 2 && matches!(mode, "conol" | "legacy") {
                        CONOL
                    } else {
                        "{}"
                    };
                    assert_eq!(line(&mut r).unwrap(), sign('D', seq, data));
                    let response = if mode == "replay" {
                        sign('G', 1, ".")
                    } else if seq < last {
                        sign('G', seq, ".")
                    } else {
                        sign('G', seq, "leave")
                    };
                    writeln!(r.get_mut(), "{response}").unwrap();
                }
            });
            let mut s = gateway.connect().unwrap();
            match mode {
                "removed" => assert!(matches!(s.hello(), Ok(Reply::Removed))),
                "forged" => assert!(s.hello().is_err()),
                "conol" | "legacy" => {
                    assert!(matches!(s.hello(), Ok(Reply::Accepted)));
                    let reply = s.report("{}", Some(CONOL)).unwrap();
                    if mode == "legacy" {
                        assert!(matches!(reply, Reply::Accepted));
                        assert!(matches!(s.report("{}", Some(CONOL)), Ok(Reply::Removed)));
                    } else {
                        assert!(matches!(reply, Reply::Removed));
                    }
                }
                _ => {
                    assert!(matches!(s.hello(), Ok(Reply::Accepted)));
                    assert!(matches!(s.report("{}", None), Ok(Reply::Accepted)));
                    let result = s.report("{}", Some(CONOL));
                    if mode == "replay" {
                        assert!(result.is_err())
                    } else {
                        assert!(matches!(result, Ok(Reply::Removed)))
                    }
                }
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn drive_lines_follow_host_and_conol_in_order() {
        const CONOL: &str = r#"{"conol":{"v":1,"e":[["prod","offline"],null,null]}}"#;
        const DRIVE: &str = r#"{"drives":{"v":1,"g":1,"n":0,"state":"ok"}}"#;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let gateway = Gateway {
            key: "a".repeat(64),
            id: "b".repeat(32),
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
        };
        let server = thread::spawn(move || {
            let mut r = BufReader::new(listener.accept().unwrap().0);
            r.get_ref().set_read_timeout(Some(TIMEOUT)).unwrap();
            let challenge = nonce();
            writeln!(r.get_mut(), "{challenge}").unwrap();
            let nonces = challenge + &line(&mut r).unwrap();
            let key = "a".repeat(64);
            let sign = |dir: char, seq: u32, body: &str| {
                let tag = wire::tag(&key, &format!("P1{dir}{nonces}{seq:08x}{body}"));
                format!("{tag} {body}")
            };
            assert_eq!(
                line(&mut r).unwrap(),
                sign('D', 0, &format!("hello {}", "b".repeat(32)))
            );
            writeln!(r.get_mut(), "{}", sign('G', 0, "ready")).unwrap();
            for (seq, expected) in [(1, "{}"), (2, CONOL), (3, DRIVE)] {
                assert_eq!(line(&mut r).unwrap(), sign('D', seq, expected));
                writeln!(r.get_mut(), "{}", sign('G', seq, ".")).unwrap();
            }
        });
        let mut s = gateway.connect().unwrap();
        assert!(matches!(s.hello(), Ok(Reply::Accepted)));
        assert!(matches!(s.report("{}", Some(CONOL)), Ok(Reply::Accepted)));
        assert!(matches!(s.extra(DRIVE), Ok(Reply::Accepted)));
        server.join().unwrap();
    }

    #[test]
    fn removal_during_a_drive_line_ends_the_pairing() {
        const DRIVE: &str = r#"{"drives":{"v":1,"g":1,"n":0,"state":"ok"}}"#;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let gateway = Gateway {
            key: "a".repeat(64),
            id: "b".repeat(32),
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
        };
        let server = thread::spawn(move || {
            let mut r = BufReader::new(listener.accept().unwrap().0);
            r.get_ref().set_read_timeout(Some(TIMEOUT)).unwrap();
            let challenge = nonce();
            writeln!(r.get_mut(), "{challenge}").unwrap();
            let nonces = challenge + &line(&mut r).unwrap();
            let key = "a".repeat(64);
            let sign = |dir: char, seq: u32, body: &str| {
                let tag = wire::tag(&key, &format!("P1{dir}{nonces}{seq:08x}{body}"));
                format!("{tag} {body}")
            };
            assert_eq!(
                line(&mut r).unwrap(),
                sign('D', 0, &format!("hello {}", "b".repeat(32)))
            );
            writeln!(r.get_mut(), "{}", sign('G', 0, "ready")).unwrap();
            assert_eq!(line(&mut r).unwrap(), sign('D', 1, "{}"));
            writeln!(r.get_mut(), "{}", sign('G', 1, ".")).unwrap();
            assert_eq!(line(&mut r).unwrap(), sign('D', 2, DRIVE));
            writeln!(r.get_mut(), "{}", sign('G', 2, "leave")).unwrap();
        });
        let mut s = gateway.connect().unwrap();
        assert!(matches!(s.hello(), Ok(Reply::Accepted)));
        assert!(matches!(s.report("{}", None), Ok(Reply::Accepted)));
        assert!(matches!(s.extra(DRIVE), Ok(Reply::Removed)));
        server.join().unwrap();
    }

    #[test]
    fn oversized_extra_is_rejected_locally() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let gateway = Gateway {
            key: "a".repeat(64),
            id: "b".repeat(32),
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
        };
        let max_ok = "x".repeat(wire::MAX_LINE - 66);
        let max_ok_srv = max_ok.clone();
        let server = thread::spawn(move || {
            let mut r = BufReader::new(listener.accept().unwrap().0);
            r.get_ref().set_read_timeout(Some(TIMEOUT)).unwrap();
            let challenge = nonce();
            writeln!(r.get_mut(), "{challenge}").unwrap();
            let nonces = challenge + &line(&mut r).unwrap();
            let key = "a".repeat(64);
            let sign = |dir: char, seq: u32, body: &str| {
                let tag = wire::tag(&key, &format!("P1{dir}{nonces}{seq:08x}{body}"));
                format!("{tag} {body}")
            };
            assert_eq!(
                line(&mut r).unwrap(),
                sign('D', 0, &format!("hello {}", "b".repeat(32)))
            );
            writeln!(r.get_mut(), "{}", sign('G', 0, "ready")).unwrap();
            assert_eq!(line(&mut r).unwrap(), sign('D', 1, &max_ok_srv));
            writeln!(r.get_mut(), "{}", sign('G', 1, ".")).unwrap();
        });
        let mut s = gateway.connect().unwrap();
        assert!(matches!(s.hello(), Ok(Reply::Accepted)));
        assert!(matches!(s.extra(&max_ok), Ok(Reply::Accepted)));
        let too_big = "x".repeat(wire::MAX_LINE - 65);
        assert!(s.extra(&too_big).is_err());
        server.join().unwrap();
    }

    fn run_extra_session(
        expect_records: &'static [&'static str],
        leave_on_seq: Option<u32>,
    ) -> (Gateway, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let gateway = Gateway {
            key: "a".repeat(64),
            id: "b".repeat(32),
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
        };
        let server = thread::spawn(move || {
            let mut r = BufReader::new(listener.accept().unwrap().0);
            r.get_ref().set_read_timeout(Some(TIMEOUT)).unwrap();
            let challenge = nonce();
            writeln!(r.get_mut(), "{challenge}").unwrap();
            let nonces = challenge + &line(&mut r).unwrap();
            let key = "a".repeat(64);
            let sign = |dir: char, seq: u32, body: &str| {
                let tag = wire::tag(&key, &format!("P1{dir}{nonces}{seq:08x}{body}"));
                format!("{tag} {body}")
            };
            let id = "b".repeat(32);
            assert_eq!(line(&mut r).unwrap(), sign('D', 0, &format!("hello {id}")));
            writeln!(r.get_mut(), "{}", sign('G', 0, "ready")).unwrap();
            for (idx, expected) in expect_records.iter().enumerate() {
                let seq = u32::try_from(idx + 1).unwrap();
                assert_eq!(line(&mut r).unwrap(), sign('D', seq, expected));
                let body = if leave_on_seq == Some(seq) {
                    "leave"
                } else {
                    "."
                };
                writeln!(r.get_mut(), "{}", sign('G', seq, body)).unwrap();
            }
        });
        (gateway, server)
    }

    #[test]
    fn gpu_line_follows_host_and_conol() {
        const CONOL: &str = r#"{"conol":{"v":1,"e":[null,null,null]}}"#;
        const GPU: &str = r#"{"gpu":{"v":1,"g":[]}}"#;
        let (gateway, server) = run_extra_session(&["{}", CONOL, GPU], None);
        let mut s = gateway.connect().unwrap();
        assert!(matches!(s.hello(), Ok(Reply::Accepted)));
        assert!(matches!(s.report("{}", Some(CONOL)), Ok(Reply::Accepted)));
        assert!(matches!(s.extra(GPU), Ok(Reply::Accepted)));
        server.join().unwrap();
    }

    #[test]
    fn removal_during_the_gpu_line_ends_the_pairing() {
        const GPU: &str = r#"{"gpu":{"v":1,"g":[]}}"#;
        let (gateway, server) = run_extra_session(&["{}", GPU], Some(2));
        let mut s = gateway.connect().unwrap();
        assert!(matches!(s.hello(), Ok(Reply::Accepted)));
        assert!(matches!(s.report("{}", None), Ok(Reply::Accepted)));
        assert!(matches!(s.extra(GPU), Ok(Reply::Removed)));
        server.join().unwrap();
    }

    #[test]
    fn oversized_extra_is_rejected_right_after_hello() {
        let (gateway, server) = run_extra_session(&[], None);
        let mut s = gateway.connect().unwrap();
        assert!(matches!(s.hello(), Ok(Reply::Accepted)));
        let oversized = "x".repeat(wire::MAX_LINE - 65);
        assert!(s.extra(&oversized).is_err());
        drop(s);
        server.join().unwrap();
    }
}
