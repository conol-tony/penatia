//! The native agent serializes the same report type the Wasm guest decodes.
use serde::{Deserialize, Serialize};
use std::num::NonZeroU32;

pub mod conol;
#[cfg(target_arch = "wasm32")]
mod guest;

/// Wire order for the per-kind counts. Keep existing indices stable.
pub const KINDS: [&str; 8] = [
    "claude",
    "codex",
    "cursor-agent",
    "grok",
    "opencode",
    "agy",
    "gemini",
    "aider",
];

pub const MAX_VOLUMES: usize = 12;

#[derive(Debug, Serialize, Deserialize)]
pub struct Volume {
    pub mount: String,
    pub free: u64,
    pub total: u64,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Report {
    pub cpu: f32,
    /// Older agents omit the logical CPU count and identity fields.
    pub cpu_count: Option<NonZeroU32>,
    pub cpu_model: Option<String>,
    pub os_version: Option<String>,
    pub load: [f64; 3],
    /// Used and total bytes.
    pub memory: [u64; 2],
    pub swap: [u64; 2],
    /// Available and total bytes on /.
    pub root: [u64; 2],
    /// Additional mounts only. Root retains its original wire field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<Volume>,
    /// Receive/send and read/write bytes per second.
    pub network: [u64; 2],
    pub disk: Option<[u64; 2]>,
    pub agents: [u32; KINDS.len()],
}

impl Report {
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let r: Self = serde_json::from_slice(bytes).ok()?;
        ((0.0..=100.0).contains(&r.cpu)
            && r.load.iter().all(|v| *v >= 0.0)
            && r.memory[1] > 0
            && r.memory[0] <= r.memory[1]
            && r.swap[0] <= r.swap[1]
            && r.root[1] > 0
            && r.root[0] <= r.root[1]
            && r.volumes.len() <= MAX_VOLUMES
            && r.volumes.iter().enumerate().all(|(i, v)| {
                v.mount.starts_with('/')
                    && v.mount != "/"
                    && !v.mount.contains(char::is_control)
                    && v.free > 0
                    && v.free <= v.total
                    && !r.volumes[..i].iter().any(|other| other.mount == v.mount)
            }))
        .then_some(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logical_cpu_count_is_optional_but_positive() {
        let mut report = serde_json::json!({
            "cpu": 10, "load": [1, 2, 3], "memory": [3, 4], "swap": [0, 0],
            "root": [5, 8], "network": [1, 2], "disk": null, "agents": [0, 0, 0, 0, 0, 0, 0, 0]
        });
        let parse = |r: &serde_json::Value| Report::parse(&serde_json::to_vec(r).unwrap());
        assert_eq!(parse(&report).unwrap().cpu_count, None);
        report["cpu_count"] = 8.into();
        assert_eq!(parse(&report).unwrap().cpu_count.unwrap().get(), 8);
        for invalid in [0.into(), (-1).into(), 1.5.into(), "8".into()] {
            report["cpu_count"] = invalid;
            assert!(parse(&report).is_none());
        }
    }

    #[test]
    fn rejects_partial_and_impossible_reports() {
        let mut r = Report {
            memory: [3, 4],
            root: [5, 8],
            ..Report::default()
        };
        let valid = |r: &Report| Report::parse(&serde_json::to_vec(r).unwrap()).is_some();
        assert!(valid(&r));
        assert!(Report::parse(b"{}").is_none());
        for (mount, free, ok) in [
            ("/data", 1, true),
            ("", 1, false),
            ("/", 1, false),
            ("/data", 0, false),
            ("/data", 9, false),
        ] {
            r.volumes = vec![Volume {
                mount: mount.into(),
                free,
                total: 8,
            }];
            assert_eq!(valid(&r), ok);
        }
        r.volumes.clear();
        r.cpu = 100.1;
        assert!(!valid(&r));
        r.cpu = 99.9;
        r.root[0] = 9;
        assert!(!valid(&r));
    }
}
