//! Agent identity and update lifecycle metadata record on the P1 session.
//!
//! `{"agent":{"v":1,"version":"0.2.0","platform":"linux-x86_64","build":"012345abcdef","mode":"auto","state":"downloading","to":"0.2.1","code":null}}`

use serde::Serialize;
use serde_json::Value;

pub const MODES: [&str; 4] = ["auto", "notify", "off", "manual"];
pub const STATES: [&str; 8] = [
    "idle",
    "available",
    "downloading",
    "staged",
    "probation",
    "applied",
    "failed",
    "rolled-back",
];
pub const CODES: [&str; 18] = [
    "sig",
    "digest",
    "size",
    "target",
    "downgrade",
    "format",
    "offset",
    "io",
    "space",
    "selftest",
    "swap",
    "exec",
    "probation",
    "gone",
    "timeout",
    "config",
    "history",
    "unsupported",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentInfo {
    pub version: String,
    pub platform: String,
    pub build: String,
    pub mode: &'static str,
    pub state: &'static str,
    pub to: Option<String>,
    pub code: Option<&'static str>,
}

#[derive(Serialize)]
struct AgentEnvelope<'a> {
    agent: AgentBody<'a>,
}

#[derive(Serialize)]
struct AgentBody<'a> {
    v: u8,
    version: &'a str,
    platform: &'a str,
    build: &'a str,
    mode: &'a str,
    state: &'a str,
    to: Option<&'a str>,
    code: Option<&'a str>,
}

/// The record, when its top level carries an `agent` key. Such a record never
/// reaches the host or Conol parsers, valid or not.
pub fn envelope(bytes: &[u8]) -> Option<Value> {
    serde_json::from_slice::<Value>(bytes)
        .ok()
        .filter(|record| record.get("agent").is_some())
}

fn valid_version(s: &str) -> bool {
    let mut parts = s.split('.');
    let (Some(a), Some(b), Some(c), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    [a, b, c].into_iter().all(|part| {
        !part.is_empty()
            && part.bytes().all(|ch| ch.is_ascii_digit())
            && (part.len() == 1 || !part.starts_with('0'))
            && part.parse::<u32>().is_ok()
    })
}

fn valid_platform(s: &str) -> bool {
    let Some((os, arch)) = s.split_once('-') else {
        return false;
    };
    let valid_token = |t: &str| {
        !t.is_empty()
            && t.len() <= 16
            && t.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    };
    valid_token(os) && valid_token(arch)
}

fn valid_build(s: &str) -> bool {
    s == "unknown"
        || (s.len() == 12
            && s.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
}

fn known(value: &Value, allowed: &[&'static str]) -> Option<&'static str> {
    let text = value.as_str()?;
    allowed.iter().copied().find(|&c| c == text)
}

impl AgentInfo {
    pub fn valid(&self) -> bool {
        if !valid_version(&self.version)
            || !valid_platform(&self.platform)
            || !valid_build(&self.build)
            || !MODES.contains(&self.mode)
            || !STATES.contains(&self.state)
        {
            return false;
        }
        if let Some(ref to) = self.to
            && !valid_version(to)
        {
            return false;
        }
        if let Some(code) = self.code
            && !CODES.contains(&code)
        {
            return false;
        }
        match self.state {
            "idle" => {
                if self.to.is_some() {
                    return false;
                }
            }
            "available" | "downloading" | "staged" | "probation" | "applied" | "rolled-back" => {
                if self.to.is_none() {
                    return false;
                }
            }
            "failed" => {}
            _ => return false,
        }
        match self.state {
            "failed" | "rolled-back" => self.code.is_some(),
            _ => self.code.is_none() || self.mode == "manual",
        }
    }

    pub fn encode(&self) -> Option<String> {
        if !self.valid() {
            return None;
        }
        serde_json::to_string(&AgentEnvelope {
            agent: AgentBody {
                v: 1,
                version: &self.version,
                platform: &self.platform,
                build: &self.build,
                mode: self.mode,
                state: self.state,
                to: self.to.as_deref(),
                code: self.code,
            },
        })
        .ok()
    }

    pub fn decode(record: &Value) -> Option<Self> {
        let root = record.as_object().filter(|o| o.len() == 1)?;
        let body = root.get("agent")?.as_object().filter(|o| o.len() == 8)?;
        if body.get("v")?.as_u64() != Some(1) {
            return None;
        }
        let version = body.get("version")?.as_str()?.to_owned();
        let platform = body.get("platform")?.as_str()?.to_owned();
        let build = body.get("build")?.as_str()?.to_owned();
        let mode = known(body.get("mode")?, &MODES)?;
        let state = known(body.get("state")?, &STATES)?;
        let to = match body.get("to")? {
            Value::Null => None,
            Value::String(s) => Some(s.clone()),
            _ => return None,
        };
        let code = match body.get("code")? {
            Value::Null => None,
            val => Some(known(val, &CODES)?),
        };
        let info = Self {
            version,
            platform,
            build,
            mode,
            state,
            to,
            code,
        };
        info.valid().then_some(info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_valid_agent_records() {
        let sample = AgentInfo {
            version: "0.2.0".into(),
            platform: "linux-x86_64".into(),
            build: "012345abcdef".into(),
            mode: "auto",
            state: "downloading",
            to: Some("0.2.1".into()),
            code: None,
        };
        let encoded = sample.encode().unwrap();
        assert_eq!(
            encoded,
            r#"{"agent":{"v":1,"version":"0.2.0","platform":"linux-x86_64","build":"012345abcdef","mode":"auto","state":"downloading","to":"0.2.1","code":null}}"#
        );
        let env = envelope(encoded.as_bytes()).unwrap();
        assert_eq!(AgentInfo::decode(&env).unwrap(), sample);

        let manual = AgentInfo {
            version: "0.2.0".into(),
            platform: "freebsd-x86_64".into(),
            build: "unknown".into(),
            mode: "manual",
            state: "idle",
            to: None,
            code: Some("unsupported"),
        };
        let enc = manual.encode().unwrap();
        assert_eq!(
            AgentInfo::decode(&envelope(enc.as_bytes()).unwrap()).unwrap(),
            manual
        );
    }

    #[test]
    fn rejects_invalid_or_mixed_agent_records() {
        for bad in [
            r#"{"agent":null}"#,
            r#"{"agent":{"v":2,"version":"0.2.0","platform":"linux-x86_64","build":"unknown","mode":"auto","state":"idle","to":null,"code":null}}"#,
            // Missing explicit null fields
            r#"{"agent":{"v":1,"version":"0.2.0","platform":"linux-x86_64","build":"unknown","mode":"auto","state":"idle"}}"#,
            // Mixed with host fields
            r#"{"agent":{"v":1,"version":"0.2.0","platform":"linux-x86_64","build":"unknown","mode":"auto","state":"idle","to":null,"code":null},"cpu":1}"#,
            // Idle with subject
            r#"{"agent":{"v":1,"version":"0.2.0","platform":"linux-x86_64","build":"unknown","mode":"auto","state":"idle","to":"0.2.1","code":null}}"#,
            // Failed without code
            r#"{"agent":{"v":1,"version":"0.2.0","platform":"linux-x86_64","build":"unknown","mode":"auto","state":"failed","to":"0.2.1","code":null}}"#,
            // Uppercase build id
            r#"{"agent":{"v":1,"version":"0.2.0","platform":"linux-x86_64","build":"012345ABCDEF","mode":"auto","state":"idle","to":null,"code":null}}"#,
            // Leading zero version
            r#"{"agent":{"v":1,"version":"0.02.0","platform":"linux-x86_64","build":"unknown","mode":"auto","state":"idle","to":null,"code":null}}"#,
            // Unknown enum
            r#"{"agent":{"v":1,"version":"0.2.0","platform":"linux-x86_64","build":"unknown","mode":"auto","state":"upgrading","to":"0.2.1","code":null}}"#,
        ] {
            let env = envelope(bad.as_bytes()).expect("branches on top-level agent key");
            assert_eq!(AgentInfo::decode(&env), None, "{bad}");
        }
        assert!(envelope(b"{}").is_none());
        assert!(envelope(br#"{"cpu":1}"#).is_none());
    }
}
