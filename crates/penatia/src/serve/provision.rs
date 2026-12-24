//! A single actor orders UDP delivery, owner decisions and credential changes.
use super::*;
use hmac::{Hmac, KeyInit, Mac};
use p256::{PublicKey, SecretKey, ecdh::diffie_hellman, elliptic_curve::sec1::ToEncodedPoint};
use penatia_app_http::{Adoption, Enrollment, Provision, ProvisionResult};
use penatia_store::Pairing;
use serde_json::json;
use sha2::Sha256;
use std::time::Instant;
use tokio::{
    net::UdpSocket,
    sync::{mpsc, oneshot},
};

const BASE: &str = "dev.conol.daikin-remote";
const PROFILE: &str = "daikin-remote sf32 2";
const TTL: Duration = Duration::from_secs(150);
const MAX_CANDIDATES: usize = 64;

fn mac(key: &[u8], data: &str) -> Hmac<Sha256> {
    let mut h = Hmac::new_from_slice(key).expect("HMAC accepts any key size");
    h.update(data.as_bytes());
    h
}
fn tag(key: &str, data: &str) -> String {
    hex::encode(mac(key.as_bytes(), data).finalize().into_bytes())
}
fn hex32(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub(super) struct Candidate {
    public_key: PublicKey,
    last: Instant,
}

fn announcement(packet: &str) -> Option<(&str, PublicKey)> {
    let (id, rest) = packet.strip_prefix("PD2 ")?.split_once(' ')?;
    let point = rest.strip_prefix(PROFILE)?.strip_prefix(' ')?;
    if !hex32(id) || point.len() != 128 {
        return None;
    }
    let mut encoded = [4u8; 65];
    hex::decode_to_slice(point, &mut encoded[1..]).ok()?;
    Some((id, PublicKey::from_sec1_bytes(&encoded).ok()?))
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
    if !hex32(&id)
        || request.kind != "daikin-remote"
        || name.len() > 80
        || name.chars().any(char::is_control)
    {
        return Err("Invalid device, plugin or name");
    }
    // First controller wins. Ephemeral ECDH protects against passive listeners.
    let public = private.public_key().to_encoded_point(false);
    let point = hex::encode(&public.as_bytes()[1..]);
    let body = format!("PG2 {id} {PROFILE} {host} {port} {point}");
    let secret = diffie_hellman(
        private.to_nonzero_scalar(),
        candidate.public_key.as_affine(),
    );
    let mut extract = mac(id.as_bytes(), "");
    extract.update(secret.raw_secret_bytes());
    let prk = extract.finalize().into_bytes();
    let key = hex::encode(mac(&prk, &format!("{body}\x01")).finalize().into_bytes());
    let signature = tag(&key, &body);
    let name = if name.is_empty() {
        format!("Daikin remote {}", &id[..8])
    } else {
        name.to_owned()
    };
    Ok(Pairing {
        instance: format!("{BASE}@{id}"),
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
    pub template: PluginConfig,
    pub hub: session::Hub,
    pub host: String,
    pub port: u16,
    pub known: HashMap<String, Pairing>,
    pub seen: HashMap<String, Candidate>,
}

impl Manager {
    pub async fn start(mut self, addr: SocketAddr) -> Result<Provision> {
        if self.host.is_empty()
            || self.host.len() > 64
            || !self
                .host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
            || self.port == 0
        {
            bail!("invalid advertised gateway");
        }
        let udp = UdpSocket::bind(addr).await?;
        for row in self.store.pairings().await? {
            self.attach(&row).await?;
            self.known.insert(row.enrollment.clone(), row);
        }
        if !self.known.contains_key("legacy")
            && let Ok(key) = env(&self.template.session.as_ref().unwrap().key_env)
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
        let (id, public_key) = announcement(packet)?;
        if let Some(row) = self.known.get(id) {
            return row.delivery.clone();
        }
        if self.seen.len() < MAX_CANDIDATES || self.seen.contains_key(id) {
            self.seen.insert(
                id.into(),
                Candidate {
                    public_key,
                    last: Instant::now(),
                },
            );
        }
        None
    }

    async fn attach(&self, row: &Pairing) -> Result<()> {
        if let Some(token) = &row.release {
            self.hub.revoke(&row.enrollment, token.clone());
            return Ok(());
        }
        let mut plugin = self.template.clone();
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
                    .keys()
                    .map(|id| json!({"id":id,"kind":"daikin-remote","model":"SF32","firmware":"2"}))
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
                    .ok_or("Discovery expired. Check the remote")?;
                let private = SecretKey::from_slice(&rand::random::<[u8; 32]>())
                    .map_err(|_| "Could not generate adoption key")?;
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
        let packet = format!("PD2 {id} {PROFILE} {point}");
        assert!(announcement(&packet.replace("sf32", "other")).is_none());
        assert!(announcement(&(packet.clone() + " extra")).is_none());
        assert!(announcement(&packet.replace("PD2", "PD1")).is_none());
        assert!(announcement(&packet.replace(point, &"0".repeat(128))).is_none());
        let (_, public_key) = announcement(&packet).unwrap();
        let candidate = Candidate {
            public_key,
            last: Instant::now(),
        };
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
