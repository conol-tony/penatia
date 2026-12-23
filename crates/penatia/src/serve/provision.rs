//! A single actor orders UDP delivery, owner decisions and credential changes.
use super::*;
use hmac::{Hmac, KeyInit, Mac};
use penatia_app_http::{Approval, Enrollment, Provision, ProvisionResult};
use penatia_store::Pairing;
use serde_json::json;
use sha2::Sha256;
use std::time::Instant;
use tokio::{
    net::UdpSocket,
    sync::{mpsc, oneshot},
};

const BASE: &str = "dev.conol.daikin-remote";
const PROFILE: &str = "daikin-remote sf32 1";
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
    proof: Vec<u8>,
    last: Instant,
}

fn announcement(packet: &str) -> Option<(&str, Vec<u8>)> {
    let (id, rest) = packet.strip_prefix("PD1 ")?.split_once(' ')?;
    let signature = rest.strip_prefix(PROFILE)?.strip_prefix(' ')?;
    if !hex32(id) || signature.len() != 64 {
        return None;
    }
    Some((id, hex::decode(signature).ok()?))
}

fn issue(
    request: Approval,
    candidate: &Candidate,
    host: &str,
    port: u16,
    salt: &str,
) -> Result<Pairing, &'static str> {
    let id = request.id;
    let name = request.name.trim();
    if !hex32(&id)
        || request.kind != "daikin-remote"
        || name.is_empty()
        || name.len() > 80
        || name.chars().any(char::is_control)
    {
        return Err("Invalid device, plugin or name");
    }
    if !hex32(&request.code)
        || mac(request.code.as_bytes(), &format!("PD1 {id} {PROFILE}"))
            .verify_slice(&candidate.proof)
            .is_err()
    {
        return Err("Code does not match this remote");
    }
    let body = format!("PG1 {id} {PROFILE} {host} {port} {salt}");
    // RFC 5869, one SHA-256 output block.
    let prk = mac(salt.as_bytes(), &request.code).finalize().into_bytes();
    let key = mac(&prk, &format!("{body}\x01")).finalize().into_bytes();
    let signature = tag(&request.code, &body);
    Ok(Pairing {
        instance: format!("{BASE}@{id}"),
        enrollment: id,
        name: name.into(),
        credential: Some(hex::encode(key)),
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
        let (id, proof) = announcement(packet)?;
        if let Some(row) = self.known.get(id) {
            return row.delivery.clone();
        }
        if self.seen.len() < MAX_CANDIDATES || self.seen.contains_key(id) {
            self.seen.insert(
                id.into(),
                Candidate {
                    proof,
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
                    .map(|id| json!({"id":id,"kind":"daikin-remote","model":"SF32","firmware":"1"}))
                    .collect();
                let paired: Vec<_> = self
                    .known
                    .values()
                    .filter(|row| row.release.is_none())
                    .map(|row| json!({"id":row.enrollment,"instance":row.instance,"name":row.name}))
                    .collect();
                Ok(json!({"discovered":discovered,"paired":paired}))
            }
            Enrollment::Approve(request) => {
                let candidate = self
                    .seen
                    .get(&request.id)
                    .ok_or("Discovery expired. Check the remote")?;
                let salt = hex::encode(rand::random::<[u8; 16]>());
                let row = issue(request, candidate, &self.host, self.port, &salt)?;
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
    fn sf32_enrollment_vector_and_wrong_code() {
        let id = "1".repeat(32);
        let signature = "5c693e84cf8f100e145ca0411c8ca3eaf9294875739cabac560d21790b917119";
        let packet = format!("PD1 {id} {PROFILE} {signature}");
        assert!(announcement(&packet.replace("sf32", "other")).is_none());
        assert!(announcement(&(packet.clone() + " extra")).is_none());
        let (_, proof) = announcement(&packet).unwrap();
        let c = Candidate {
            proof,
            last: Instant::now(),
        };
        let pair = |code: &str| {
            issue(
                Approval {
                    id: id.clone(),
                    name: "Study".into(),
                    kind: "daikin-remote".into(),
                    code: code.repeat(32),
                },
                &c,
                "192.0.2.1",
                14626,
                &"3".repeat(32),
            )
        };
        assert!(pair("4").is_err());
        let p = pair("2").unwrap();
        assert!(
            p.delivery
                .unwrap()
                .ends_with(" d483756e8312946d4570bd584dfa01ac02c789751bee999598de774e9baffbed")
        );
        assert_eq!(
            p.credential.unwrap(),
            "12fad0308a0b24ede6064f5bbe4c73a22b803f074cd02bd6a8c5e86f2037f9ff"
        );
    }
}
