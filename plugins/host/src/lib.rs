//! The native agent serializes the same report type the Wasm guest decodes.
use serde::{Deserialize, Serialize};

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

#[derive(Default, Serialize, Deserialize)]
pub struct Report {
    pub cpu: f32,
    pub load: [f64; 3],
    /// Used and total bytes.
    pub memory: [u64; 2],
    pub swap: [u64; 2],
    /// Available and total bytes on /.
    pub root: [u64; 2],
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
            && r.root[0] <= r.root[1])
            .then_some(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        r.cpu = 100.1;
        assert!(!valid(&r));
        r.cpu = 99.9;
        r.root[0] = 9;
        assert!(!valid(&r));
    }
}
