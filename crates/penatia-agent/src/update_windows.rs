//! Windows agents are installed by hand: the updater needs Unix `exec` and
//! descriptor-relative files, and no Windows release is published. This keeps
//! the shared session loop identical, reporting agent identity metadata
//! (`{"agent":...}`) with `mode = "manual"`, `state = "idle"`,
//! `code = "unsupported"` without ever contacting the `au1` update path.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use penatia_plugin_host_monitor::agent::AgentInfo;
use penatia_wire::release::{Mode, ReasonCode, UpdateState};

use crate::protocol::{Reply, Session};

pub const VERSION_STR: &str = env!("PENATIA_AGENT_VERSION");
pub const BUILD_ID: &str = env!("PENATIA_AGENT_BUILD_ID");

const REPORT_BUDGET: Duration = Duration::from_secs(6);
const METADATA_REFRESH_INTERVAL: Duration = Duration::from_secs(600);

pub fn platform_string() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

fn agent_info_for_platform(platform: String) -> AgentInfo {
    AgentInfo {
        version: VERSION_STR.to_owned(),
        platform,
        build: BUILD_ID.to_owned(),
        mode: Mode::Manual.as_str(),
        state: UpdateState::Idle.as_str(),
        to: None,
        code: Some(ReasonCode::Unsupported.as_str()),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum TickAction {
    Continue,
    Removed,
}

#[derive(Default)]
pub struct Updater {
    last_metadata_sent: Option<Instant>,
}

#[allow(clippy::unused_self, clippy::unnecessary_wraps)] // mirrors the Unix updater
impl Updater {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn current_agent_info(&self) -> AgentInfo {
        agent_info_for_platform(platform_string())
    }

    pub fn on_new_session(&mut self) {
        self.last_metadata_sent = None;
    }

    pub fn pre_report_probation(&mut self, _: &mut Session<'_>) -> Result<Reply> {
        Ok(Reply::Accepted)
    }

    pub fn confirm_probation_if_pending(&mut self) {}

    pub fn tick(&mut self, session: &mut Session<'_>, cycle_start: Instant) -> Result<TickAction> {
        let cycle_deadline = cycle_start + REPORT_BUDGET;
        if Instant::now() >= cycle_deadline {
            return Ok(TickAction::Continue);
        }
        if self
            .last_metadata_sent
            .is_some_and(|at| at.elapsed() < METADATA_REFRESH_INTERVAL)
        {
            return Ok(TickAction::Continue);
        }
        let info = self.current_agent_info();
        if let Some(encoded) = info.encode() {
            match session.send_record_until(&encoded, cycle_deadline)? {
                Reply::Removed => return Ok(TickAction::Removed),
                Reply::Accepted => {
                    self.last_metadata_sent = Some(Instant::now());
                }
            }
        }
        Ok(TickAction::Continue)
    }

    pub fn on_removed(&mut self, dir: &Path, name: &str) -> Result<()> {
        Ok(std::fs::remove_file(dir.join(name))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::thread;

    use penatia_plugin_host_monitor::agent::envelope;
    use penatia_wire as wire;

    use crate::protocol::Gateway;

    #[test]
    fn agent_info_matches_wire_schema_for_windows() {
        for platform in ["windows-x86_64", "windows-aarch64"] {
            let info = agent_info_for_platform(platform.to_owned());
            assert!(info.valid(), "invalid agent info for {platform}: {info:?}");
            let encoded = info.encode().expect("must encode valid Windows AgentInfo");
            let env = envelope(encoded.as_bytes()).expect("must match agent envelope");
            assert_eq!(AgentInfo::decode(&env), Some(info));

            let body = env
                .get("agent")
                .and_then(serde_json::Value::as_object)
                .unwrap();
            assert_eq!(body.get("v").and_then(serde_json::Value::as_u64), Some(1));
            assert_eq!(
                body.get("version").and_then(serde_json::Value::as_str),
                Some(VERSION_STR)
            );
            assert_eq!(
                body.get("platform").and_then(serde_json::Value::as_str),
                Some(platform)
            );
            assert_eq!(
                body.get("build").and_then(serde_json::Value::as_str),
                Some(BUILD_ID)
            );
            assert_eq!(
                body.get("mode").and_then(serde_json::Value::as_str),
                Some("manual")
            );
            assert_eq!(
                body.get("state").and_then(serde_json::Value::as_str),
                Some("idle")
            );
            assert_eq!(body.get("to"), Some(&serde_json::Value::Null));
            assert_eq!(
                body.get("code").and_then(serde_json::Value::as_str),
                Some("unsupported")
            );
        }
    }

    fn spawn_mock_gateway(
        expected_bodies: Vec<String>,
        leave_on_seq: Option<u32>,
    ) -> (Gateway, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let key = "a".repeat(64);
        let id = "b".repeat(32);
        let gateway: Gateway = serde_json::from_value(serde_json::json!({
            "id": id,
            "host": "127.0.0.1",
            "port": port,
            "key": key,
        }))
        .unwrap();

        let server = thread::spawn(move || {
            let mut r = BufReader::new(listener.accept().unwrap().0);
            r.get_ref()
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let challenge = "c".repeat(32);
            writeln!(r.get_mut(), "{challenge}").unwrap();
            let mut device_nonce = String::new();
            r.read_line(&mut device_nonce).unwrap();
            let nonces = challenge + device_nonce.trim_end_matches(['\r', '\n']);
            let key = "a".repeat(64);
            let id = "b".repeat(32);
            let sign = |dir: char, seq: u32, body: &str| {
                let tag = wire::tag(&key, &format!("P1{dir}{nonces}{seq:08x}{body}"));
                format!("{tag} {body}")
            };

            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            assert_eq!(
                line.trim_end_matches(['\r', '\n']),
                sign('D', 0, &format!("hello {id}"))
            );
            writeln!(r.get_mut(), "{}", sign('G', 0, "ready")).unwrap();

            for (idx, expected) in expected_bodies.iter().enumerate() {
                let seq = u32::try_from(idx + 1).unwrap();
                line.clear();
                r.read_line(&mut line).unwrap();
                assert_eq!(
                    line.trim_end_matches(['\r', '\n']),
                    sign('D', seq, expected)
                );
                let reply = if leave_on_seq == Some(seq) {
                    "leave"
                } else {
                    "."
                };
                writeln!(r.get_mut(), "{}", sign('G', seq, reply)).unwrap();
            }
        });
        (gateway, server)
    }

    #[test]
    fn tick_sends_identity_refreshes_and_resends_on_new_session() {
        let mut updater = Updater::new();
        let expected_agent = updater.current_agent_info().encode().unwrap();
        let (gateway, server) = spawn_mock_gateway(
            vec![
                "{}".to_owned(),
                expected_agent.clone(),
                expected_agent.clone(),
                expected_agent,
            ],
            None,
        );

        let mut session = gateway.connect().unwrap();
        assert_eq!(session.hello().unwrap(), Reply::Accepted);
        updater.on_new_session();
        assert_eq!(
            updater.pre_report_probation(&mut session).unwrap(),
            Reply::Accepted
        );
        assert_eq!(session.report("{}", None).unwrap(), Reply::Accepted);
        updater.confirm_probation_if_pending();

        // First tick sends agent metadata immediately.
        assert_eq!(
            updater.tick(&mut session, Instant::now()).unwrap(),
            TickAction::Continue
        );
        // Immediate second tick does not re-send within METADATA_REFRESH_INTERVAL.
        assert_eq!(
            updater.tick(&mut session, Instant::now()).unwrap(),
            TickAction::Continue
        );
        // After refresh interval elapses, tick sends metadata again.
        updater.last_metadata_sent = Some(Instant::now() - METADATA_REFRESH_INTERVAL);
        assert_eq!(
            updater.tick(&mut session, Instant::now()).unwrap(),
            TickAction::Continue
        );
        // On a new session, metadata is sent again on the first tick.
        updater.on_new_session();
        assert_eq!(
            updater.tick(&mut session, Instant::now()).unwrap(),
            TickAction::Continue
        );

        drop(session);
        server.join().unwrap();
    }

    #[test]
    fn tick_handles_removed_and_on_removed_cleans_credential() {
        let mut updater = Updater::new();
        let expected_agent = updater.current_agent_info().encode().unwrap();
        let (gateway, server) = spawn_mock_gateway(vec!["{}".to_owned(), expected_agent], Some(2));

        let mut session = gateway.connect().unwrap();
        assert_eq!(session.hello().unwrap(), Reply::Accepted);
        updater.on_new_session();
        assert_eq!(session.report("{}", None).unwrap(), Reply::Accepted);
        assert_eq!(
            updater.tick(&mut session, Instant::now()).unwrap(),
            TickAction::Removed
        );
        drop(session);
        server.join().unwrap();

        let dir = tempfile::TempDir::new().unwrap();
        let cred = dir.path().join("gateway.json");
        std::fs::write(&cred, b"{}").unwrap();
        updater.on_removed(dir.path(), "gateway.json").unwrap();
        assert!(!cred.exists());
    }
}
