//! A single actor orders UDP delivery, owner decisions and credential changes.
use super::*;
use penatia_app_http::{Adoption, Enrollment, Provision, ProvisionResult};
use penatia_store::Pairing;
use penatia_wire::{self as wire, PublicKey, SecretKey, tag};
use serde_json::json;

use std::{
    io::{ErrorKind, Write},
    net::{IpAddr, TcpStream},
    time::Instant,
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, oneshot},
};

pub(super) const BASE: &str = "dev.conol.daikin-remote";
pub(super) const HOST: &str = "dev.conol.host";

#[derive(Clone, Copy)]
struct Profile {
    kind: &'static str,
    model: &'static str,
    plugin: &'static str,
    label: &'static str,
}

const PROFILES: [Profile; 4] = [
    Profile {
        kind: "daikin-remote",
        model: "sf32",
        plugin: BASE,
        label: "Daikin remote",
    },
    Profile {
        kind: "host",
        model: "macos",
        plugin: HOST,
        label: "Mac",
    },
    Profile {
        kind: "host",
        model: "linux",
        plugin: HOST,
        label: "Linux",
    },
    Profile {
        kind: "host",
        model: "windows",
        plugin: HOST,
        label: "Windows",
    },
];
const TTL: Duration = Duration::from_secs(150);
const MAX_CANDIDATES: usize = 64;

const MAX_REMOTE: usize = 32;

struct Remote {
    stream: TcpStream,
    hostname: String,
    host: String,
    port: u16,
}

impl Remote {
    fn waiting(&self) -> bool {
        // No more input is expected. EOF and unsolicited data cancel the claim.
        matches!(self.stream.peek(&mut [0]), Err(e) if e.kind()==ErrorKind::WouldBlock)
    }

    fn deliver(mut self, packet: &str) {
        // Nonblocking and bounded. The stored offer is retried on reconnect.
        let _ = self.stream.write_all(format!("{packet}\n").as_bytes());
    }
}

#[derive(Default)]
struct ClaimLimit(HashMap<IpAddr, (Instant, u8)>);
impl ClaimLimit {
    fn allow(&mut self, ip: IpAddr) -> bool {
        self.0
            .retain(|_, (at, _)| at.elapsed() < Duration::from_secs(10));
        if self.0.len() >= 128 && !self.0.contains_key(&ip) {
            return false;
        }
        let (_, count) = self.0.entry(ip).or_insert_with(|| (Instant::now(), 0));
        if *count >= 6 {
            return false;
        }
        *count += 1;
        true
    }
}

pub(super) struct Candidate {
    remote: Option<Remote>,
    profile: Profile,
    public_key: PublicKey,
    last: Instant,
}

fn announcement(packet: &str) -> Option<(&str, Candidate)> {
    profile_fields(packet.strip_prefix("PD2 ")?)
}

fn profile_fields(fields: &str) -> Option<(&str, Candidate)> {
    let mut parts = fields.split(' ');
    let (id, kind, model) = (parts.next()?, parts.next()?, parts.next()?);
    let profile = *PROFILES
        .iter()
        .find(|p| p.kind == kind && p.model == model)?;
    if !wire::is_hex(id, 32) || parts.next()? != "2" {
        return None;
    }
    let public_key = wire::public_key(parts.next()?)?;
    parts.next().is_none().then(|| {
        (
            id,
            Candidate {
                remote: None,
                profile,
                public_key,
                last: Instant::now(),
            },
        )
    })
}

fn claim(packet: &str, stream: TcpStream) -> Option<(&str, Candidate)> {
    let (profile, target) = packet.strip_prefix("PC2 ")?.split_once(" via ")?;
    let (id, mut candidate) = profile_fields(profile)?;
    let (hostname, address) = target.split_once(' ')?;
    let (host, port) = address.split_once(' ')?;
    let port = port.parse::<u16>().ok()?;
    if candidate.profile.plugin != HOST
        || !wire::valid_host(hostname)
        || !wire::valid_host(host)
        || port == 0
    {
        return None;
    }
    candidate.remote = Some(Remote {
        stream,
        hostname: hostname.into(),
        host: host.into(),
        port,
    });
    Some((id, candidate))
}

fn issue(
    request: Adoption,
    candidate: &Candidate,
    host: &str,
    port: u16,
    private: SecretKey,
) -> Result<Pairing, &'static str> {
    let id = request.id;
    let name = request.name.trim();
    let Profile {
        kind,
        model,
        plugin,
        label,
    } = candidate.profile;
    if !wire::is_hex(&id, 32)
        || request.kind != kind
        || name.len() > 80
        || name.chars().any(char::is_control)
    {
        return Err("Invalid device, plugin or name");
    }
    // First controller wins. Ephemeral ECDH protects against passive listeners.
    // A tunnel or port forward can present a different endpoint from our LAN address.
    let (host, port) = candidate
        .remote
        .as_ref()
        .map_or((host, port), |r| (r.host.as_str(), r.port));
    let point = wire::point(&private);
    let body = format!("PG2 {id} {kind} {model} 2 {host} {port} {point}");
    let key = wire::credential(&private, &candidate.public_key, &id, &body);
    let signature = tag(&key, &body);
    let name = if name.is_empty() {
        format!("{label} {}", &id[..8])
    } else {
        name.to_owned()
    };
    Ok(Pairing {
        instance: format!("{plugin}@{id}"),
        enrollment: id,
        name,
        credential: Some(key),
        delivery: Some(format!("{body} {signature}")),
        release: None,
    })
}

pub(super) struct Manager {
    pub core: Arc<Mutex<Core>>,
    pub store: Store,
    pub plugins: Plugins,
    pub runtime: Arc<PluginRuntime>,
    pub trusted: TrustedKeys,
    pub templates: HashMap<String, PluginConfig>,
    pub hub: session::Hub,
    pub host: String,
    pub port: u16,
    pub known: HashMap<String, Pairing>,
    pub seen: HashMap<String, Candidate>,
    pub updates: Option<Arc<updates::Updates>>,
}

impl Manager {
    pub async fn start(
        mut self,
        addr: SocketAddr,
        mut pending: mpsc::Receiver<(String, TcpStream)>,
    ) -> Result<Provision> {
        if !wire::valid_host(&self.host) || self.port == 0 {
            bail!("invalid advertised gateway");
        }
        let udp = UdpSocket::bind(addr).await?;
        for row in self.store.pairings().await? {
            self.attach(&row).await?;
            self.known.insert(row.enrollment.clone(), row);
        }
        if !self.known.contains_key("legacy")
            && let Ok(key) = env(&self.templates[BASE].session.as_ref().unwrap().key_env)
        {
            let legacy = Pairing {
                enrollment: "legacy".into(),
                instance: BASE.into(),
                name: "Daikin remote".into(),
                credential: Some(key),
                delivery: None,
                release: None,
            };
            self.attach(&legacy).await?;
            self.known.insert("legacy".into(), legacy);
        }
        let (tx, mut rx) = mpsc::channel::<(Enrollment, oneshot::Sender<ProvisionResult>)>(16);
        tokio::spawn(async move {
            let mut buf = [0; 256];
            let mut limit = ClaimLimit::default();
            let mut expiry = tokio::time::interval(Duration::from_secs(5));
            loop {
                tokio::select! {
                    _ = expiry.tick() => self.expire(),
                    Some((line,stream)) = pending.recv() => {
                        if let Ok(peer) = stream.peer_addr() && limit.allow(peer.ip())
                            && let Some((id,candidate)) = claim(&line,stream)
                        {
                            self.expire();
                            self.remember(id,candidate);
                        }
                    }
                    msg = rx.recv() => {
                        let Some((action, reply)) = msg else { break };
                        let _ = reply.send(self.owner(action).await);
                    }
                    packet = udp.recv_from(&mut buf) => {
                        if let Ok((n, from)) = packet && n < buf.len()
                            && let Ok(line) = std::str::from_utf8(&buf[..n])
                            && let Some(response) = self.hear(line)
                        {
                            let _ = udp.send_to(response.as_bytes(), from).await;
                        }
                    }
                }
            }
        });
        Ok(Arc::new(move |action| {
            let tx = tx.clone();
            Box::pin(async move {
                let (reply, rx) = oneshot::channel();
                tx.try_send((action, reply)).map_err(|_| "Gateway busy")?;
                rx.await.map_err(|_| "Gateway stopped")?
            })
        }))
    }

    fn expire(&mut self) {
        self.seen
            .retain(|_, c| c.last.elapsed() < TTL && c.remote.as_ref().is_none_or(Remote::waiting));
    }

    fn hear(&mut self, packet: &str) -> Option<String> {
        let (id, candidate) = announcement(packet)?;
        self.remember(id, candidate)
    }

    fn remember(&mut self, id: &str, candidate: Candidate) -> Option<String> {
        if !self.templates.contains_key(candidate.profile.plugin) {
            return None;
        }
        if let Some(row) = self.known.get(id) {
            if let Some(remote) = candidate.remote {
                if let Some(packet) = &row.delivery {
                    remote.deliver(packet);
                }
                return None;
            }
            return row.delivery.clone();
        }
        if let Some(old) = self.seen.get_mut(id) {
            // Only an identical UDP announcement may refresh a pending ID.
            if old.remote.is_none()
                && candidate.remote.is_none()
                && old.profile.model == candidate.profile.model
                && old.public_key == candidate.public_key
            {
                old.last = candidate.last;
            }
            return None;
        }
        if self.seen.len() < MAX_CANDIDATES
            && (candidate.remote.is_none()
                || self.seen.values().filter(|c| c.remote.is_some()).count() < MAX_REMOTE)
        {
            self.seen.insert(id.into(), candidate);
        }
        None
    }

    async fn attach(&self, row: &Pairing) -> Result<()> {
        if let Some(token) = &row.release {
            self.hub.revoke(&row.enrollment, token.clone());
            return Ok(());
        }
        let base = row.instance.split('@').next().unwrap();
        let mut plugin = self
            .templates
            .get(base)
            .with_context(|| format!("missing enrollment template for {base}"))?
            .clone();
        plugin.instance = Some(row.instance.clone());
        let control = if base == HOST {
            self.updates
                .as_ref()
                .map(|updates| updates.control_for(row.enrollment.clone()))
        } else {
            None
        };
        let listener = self.hub.register_with_control(
            &row.enrollment,
            row.credential.clone().context("missing credential")?,
            control,
        )?;
        let (name, running, _) = start_plugin(
            &plugin,
            &self.trusted,
            &self.runtime,
            &self.core,
            &self.store,
            &Handle::current(),
            Some((listener, row.name.clone())),
        )
        .await?;
        self.plugins.lock().unwrap().insert(name, running);
        Ok(())
    }

    async fn owner(&mut self, action: Enrollment) -> ProvisionResult {
        self.expire();
        match action {
            Enrollment::List => {
                let discovered: Vec<_> = self
                    .seen
                    .iter()
                    .map(|(id, c)| {
                        json!({"id":id,"kind":c.profile.kind,"model":c.profile.model,"firmware":"2",
                        "source": if c.remote.is_some() {"tcp"} else {"lan"},
                        "hostname":c.remote.as_ref().map(|r| &r.hostname)})
                    })
                    .collect();
                let paired: Vec<_> = self
                    .known
                    .values()
                    .filter(|row| row.release.is_none())
                    .map(|row| json!({"id":row.enrollment,"instance":row.instance,"name":row.name}))
                    .collect();
                if self.updates.is_some() {
                    Ok(json!({"discovered":discovered,"paired":paired,"agent_updates":true}))
                } else {
                    Ok(json!({"discovered":discovered,"paired":paired}))
                }
            }
            Enrollment::Adopt(request) => {
                let candidate = self
                    .seen
                    .get(&request.id)
                    .ok_or("Discovery expired. Check the device")?;
                let private = wire::ephemeral();
                let row = issue(request, candidate, &self.host, self.port, private)?;
                self.store
                    .approve(&row)
                    .await
                    .map_err(|_| "Could not store pairing")?;
                let id = row.enrollment.clone();
                if let Some(remote) = self.seen.remove(&id).and_then(|c| c.remote)
                    && let Some(packet) = &row.delivery
                {
                    remote.deliver(packet);
                }
                let result = self.attach(&row).await;
                self.known.insert(id.clone(), row);
                if let Err(e) = result {
                    tracing::error!(%e,"starting paired plugin");
                    return Err("Pairing saved but plugin failed. Restart the gateway");
                }
                Ok(json!({"id":id}))
            }
            Enrollment::Remove { id, actor } => {
                let row = self.known.get_mut(&id).ok_or("Unknown enrollment")?;
                let key = row.credential.as_ref().ok_or("Already removed")?;
                let token = tag(key, &format!("remove {id}"));
                self.store
                    .retire(row, &token, &actor)
                    .await
                    .map_err(|_| "Could not revoke pairing")?;
                self.hub.revoke(&id, token.clone());
                if let Some(updates) = &self.updates {
                    updates.notify_change();
                }
                row.credential = None;
                row.delivery = None;
                row.release = Some(token);
                let runner = self.plugins.lock().unwrap().remove(&row.instance);
                // Drain any in-progress declaration before retiring the registry entry.
                if let Some(runner) = runner {
                    let _ = tokio::task::spawn_blocking(move || runner.shutdown()).await;
                }
                {
                    let mut core = self.core.lock().unwrap();
                    let ids: Vec<_> = core
                        .registry()
                        .devices()
                        .filter(|d| d.plugin == row.instance)
                        .map(|d| d.id)
                        .collect();
                    for id in ids {
                        let _ = core.retire(id);
                    }
                }
                Ok(json!({"removed":id}))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_are_per_source_and_expire() {
        let mut limits = ClaimLimit::default();
        let ip = IpAddr::from([127, 0, 0, 1]);
        for _ in 0..6 {
            assert!(limits.allow(ip));
        }
        assert!(!limits.allow(ip));
        assert!(limits.allow(IpAddr::from([127, 0, 0, 2])));
        limits.0.get_mut(&ip).unwrap().0 -= Duration::from_secs(11);
        assert!(limits.allow(ip));
    }

    #[test]
    fn adoption_vector_matches_sf32() {
        let id = "1".repeat(32);
        let point = "550f471003f3df97c3df506ac797f6721fb1a1fb7b8f6f83d224498a65c88e24136093d7012e509a73715cbd0b00a3cc0ff4b5c01b3ffa196ab1fb327036b8e6";
        let packet = format!("PD2 {id} daikin-remote sf32 2 {point}");
        assert!(announcement(&packet.replace("sf32", "other")).is_none());
        assert!(announcement(&(packet.clone() + " extra")).is_none());
        assert!(announcement(&packet.replace("PD2", "PD1")).is_none());
        assert!(announcement(&packet.replace(point, &"0".repeat(128))).is_none());
        let (_, candidate) = announcement(&packet).unwrap();
        let host = packet.replace("daikin-remote sf32", "host macos");
        let (_, mac) = announcement(&host).unwrap();
        assert!(announcement(&host.replace("macos", "linux")).is_some());
        assert!(announcement(&host.replace("macos", "windows")).is_some());
        assert!(announcement(&host.replace("macos", "other")).is_none());
        assert!(
            issue(
                Adoption {
                    id: id.clone(),
                    name: String::new(),
                    kind: "daikin-remote".into()
                },
                &mac,
                "192.0.2.1",
                14626,
                wire::ephemeral()
            )
            .is_err()
        );
        let request = Adoption {
            id,
            name: String::new(),
            kind: "daikin-remote".into(),
        };
        let private = SecretKey::from_slice(&[3; 32]).unwrap();
        let p = issue(request, &candidate, "192.0.2.1", 14626, private).unwrap();
        assert_eq!(p.name, "Daikin remote 11111111");
        assert!(
            p.delivery
                .unwrap()
                .ends_with(" 9b5170b9390fc74920643911eef7227ddf430b4aec1a0f4107df95d8e61d000d")
        );
        assert_eq!(
            p.credential.unwrap(),
            "267bf07a010432a84ab60b1567e7b3f4bff7701b2ceb342638ae4d6c9db5c9bb"
        );
    }
}
