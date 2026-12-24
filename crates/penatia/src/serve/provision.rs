//! A single actor orders UDP delivery, owner decisions and credential changes.
use super::*;
use penatia_app_http::{Adoption, Enrollment, Provision, ProvisionResult};
use penatia_store::Pairing;
use penatia_wire::{self as wire, PublicKey, SecretKey, tag};
use serde_json::json;

use std::time::Instant;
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

const PROFILES: [Profile; 3] = [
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
];
const TTL: Duration = Duration::from_secs(150);
const MAX_CANDIDATES: usize = 64;

pub(super) struct Candidate {
    profile: Profile,
    public_key: PublicKey,
    last: Instant,
}

fn announcement(packet: &str) -> Option<(&str, Candidate)> {
    let mut parts = packet.strip_prefix("PD2 ")?.split(' ');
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
                profile,
                public_key,
                last: Instant::now(),
            },
        )
    })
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
}

impl Manager {
    pub async fn start(mut self, addr: SocketAddr) -> Result<Provision> {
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
            loop {
                self.seen.retain(|_, c| c.last.elapsed() < TTL);
                tokio::select! {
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

    fn hear(&mut self, packet: &str) -> Option<String> {
        let (id, candidate) = announcement(packet)?;
        if !self.templates.contains_key(candidate.profile.plugin) {
            return None;
        }
        if let Some(row) = self.known.get(id) {
            return row.delivery.clone();
        }
        if self.seen.len() < MAX_CANDIDATES || self.seen.contains_key(id) {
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
        let listener = self.hub.register(
            &row.enrollment,
            row.credential.clone().context("missing credential")?,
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
        self.seen.retain(|_, c| c.last.elapsed() < TTL);
        match action {
            Enrollment::List => {
                let discovered: Vec<_> = self
                    .seen
                    .iter()
                    .map(|(id, c)| json!({"id":id,"kind":c.profile.kind,"model":c.profile.model,"firmware":"2"}))
                    .collect();
                let paired: Vec<_> = self
                    .known
                    .values()
                    .filter(|row| row.release.is_none())
                    .map(|row| json!({"id":row.enrollment,"instance":row.instance,"name":row.name}))
                    .collect();
                Ok(json!({"discovered":discovered,"paired":paired}))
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
                self.seen.remove(&id);
                let result = self.attach(&row).await;
                self.known.insert(id.clone(), row);
                if let Err(e) = result {
                    tracing::error!(%e,"starting paired plugin");
                    return Err("Pairing saved but plugin failed. Restart the gateway");
                }
                Ok(json!({"id":id}))
            }
            Enrollment::Remove(id) => {
                let row = self.known.get_mut(&id).ok_or("Unknown enrollment")?;
                let key = row.credential.as_ref().ok_or("Already removed")?;
                let token = tag(key, &format!("remove {id}"));
                self.store
                    .retire(row, &token)
                    .await
                    .map_err(|_| "Could not revoke pairing")?;
                self.hub.revoke(&id, token.clone());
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
