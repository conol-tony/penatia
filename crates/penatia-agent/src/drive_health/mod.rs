//! Background drive health sweep worker, identity hashing, and per-connection outbox.

#[cfg(any(target_os = "linux", test))]
pub mod linux;
#[cfg(any(target_os = "macos", test))]
pub mod macos;
pub mod run;
pub mod smartctl;
#[cfg(any(target_os = "windows", test))]
pub mod windows;

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use penatia_plugin_host_monitor::drive::{
    DriveRecord, DrivesSummary, MAX_AGE_SECS, Reason, ScanState, encode, encode_summary,
};
use sha2::{Digest, Sha256};

const SWEEP_INTERVAL: Duration = Duration::from_secs(600);
const SWEEP_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Clone, Debug)]
pub struct Config {
    pub enabled: bool,
    pub smartctl_override: Option<PathBuf>,
    pub smart_dir: PathBuf,
}

impl Config {
    pub fn from_env() -> Self {
        let enabled = std::env::var("PENATIA_DISK_HEALTH")
            .map(|v| !v.eq_ignore_ascii_case("off"))
            .unwrap_or(true);
        let smartctl_override = std::env::var_os("PENATIA_SMARTCTL")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let smart_dir = std::env::var_os("PENATIA_SMART_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/run/penatia-smart"));
        Self {
            enabled,
            smartctl_override,
            smart_dir,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct IdentityInput<'a> {
    pub node: &'a str,
    pub wwid: Option<&'a str>,
    pub model: Option<&'a str>,
    pub serial: Option<&'a str>,
    pub cap: Option<u64>,
}

fn hash_id(kind: &str, value: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"penatia-drive-v1\0");
    hasher.update(kind.as_bytes());
    hasher.update(b"\0");
    hasher.update(value.as_bytes());
    let digest = hasher.finalize();
    hex::encode(&digest[..6])
}

fn weak_id(input: &IdentityInput<'_>) -> String {
    let model = input.model.map(str::trim).unwrap_or("");
    let cap = input.cap.unwrap_or(0);
    hash_id("weak", &format!("{model}\0{cap}\0{}", input.node))
}

/// Assign deterministic 12-hex unsalted hardware IDs with duplicate downgrade to `weak`.
pub fn assign_ids(inputs: &[IdentityInput<'_>]) -> Vec<(String, bool)> {
    let mut primary: Vec<(String, bool)> = inputs
        .iter()
        .map(|item| {
            if let Some(w) = item.wwid.map(str::trim).filter(|s| !s.is_empty()) {
                (hash_id("wwid", w), false)
            } else if let (Some(m), Some(s)) = (
                item.model.map(str::trim).filter(|s| !s.is_empty()),
                item.serial.map(str::trim).filter(|s| !s.is_empty()),
            ) {
                (hash_id("serial", &format!("{m}\0{s}")), false)
            } else {
                (weak_id(item), true)
            }
        })
        .collect();

    let mut counts: HashMap<String, usize> = HashMap::new();
    for (id, _) in &primary {
        *counts.entry(id.clone()).or_insert(0) += 1;
    }
    for (idx, (id, is_weak)) in primary.iter_mut().enumerate() {
        if counts.get(id).copied().unwrap_or(0) > 1 {
            *id = weak_id(&inputs[idx]);
            *is_weak = true;
        }
    }
    primary
}

#[derive(Clone, Debug)]
pub struct Sweep {
    pub g: u32,
    pub captured_at: Instant,
    pub drives: Vec<DriveRecord>,
    pub summary: DrivesSummary,
}

fn run_platform_sweep(g: u32, cfg: &Config) -> Sweep {
    let captured_at = Instant::now();
    let deadline = captured_at + SWEEP_TIMEOUT;

    #[cfg(target_os = "linux")]
    let outcome = linux::sweep(g, cfg, deadline);
    #[cfg(target_os = "macos")]
    let outcome = macos::sweep(g, cfg, deadline);
    #[cfg(target_os = "windows")]
    let outcome = windows::sweep(g, cfg, deadline);
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    let outcome: Result<(Vec<DriveRecord>, bool), Reason> = {
        let _ = (cfg, deadline);
        Err(Reason::Unsupported)
    };

    match outcome {
        Ok((drives, more)) => {
            let n = drives.len() as u8;
            Sweep {
                g,
                captured_at,
                drives,
                summary: DrivesSummary {
                    v: 1,
                    g,
                    n,
                    state: ScanState::Ok,
                    reason: None,
                    more: more.then_some(true),
                },
            }
        }
        Err(reason) => Sweep {
            g,
            captured_at,
            drives: Vec::new(),
            summary: DrivesSummary {
                v: 1,
                g,
                n: 0,
                state: ScanState::Error,
                reason: Some(reason),
                more: None,
            },
        },
    }
}

fn log_reason_changes(last: &mut HashMap<String, Option<Reason>>, sweep: &Sweep) {
    for d in &sweep.drives {
        let prev = last.get(&d.node).copied();
        if prev != Some(d.reason) {
            if let Some(reason) = d.reason {
                eprintln!("drive {}: {:?} ({:?})", d.node, d.state, reason);
            }
            last.insert(d.node.clone(), d.reason);
        }
    }
}

/// One background worker per agent process, independent of P1 reconnects.
#[derive(Clone)]
pub struct Monitor {
    enabled: bool,
    latest: Arc<Mutex<Option<Arc<Sweep>>>>,
}

impl Monitor {
    pub fn spawn() -> Self {
        let cfg = Config::from_env();
        let latest = Arc::new(Mutex::new(None));
        let monitor = Self {
            enabled: cfg.enabled,
            latest: latest.clone(),
        };
        if !cfg.enabled {
            return monitor;
        }
        thread::spawn(move || {
            let mut g: u32 = 1;
            let mut logged: HashMap<String, Option<Reason>> = HashMap::new();
            loop {
                let start = Instant::now();
                let sweep = run_platform_sweep(g, &cfg);
                log_reason_changes(&mut logged, &sweep);
                if let Ok(mut guard) = latest.lock() {
                    *guard = Some(Arc::new(sweep));
                }
                g = g.wrapping_add(1).max(1);
                let wait = SWEEP_INTERVAL.saturating_sub(start.elapsed());
                if !wait.is_zero() {
                    thread::sleep(wait);
                }
            }
        });
        monitor
    }

    #[cfg(test)]
    fn from_shared(enabled: bool, latest: Arc<Mutex<Option<Arc<Sweep>>>>) -> Self {
        Self { enabled, latest }
    }

    pub fn outbox(&self) -> Outbox {
        Outbox {
            monitor: self.clone(),
            last_sent_g: None,
            disabled_sent: false,
            queued: VecDeque::new(),
        }
    }
}

enum QueuedItem {
    Drive {
        record: Box<DriveRecord>,
        captured_at: Instant,
    },
    Summary(DrivesSummary),
}

/// Per-connection pacing queue: emits at most one drive/summary line per 6 s tick.
pub struct Outbox {
    monitor: Monitor,
    last_sent_g: Option<u32>,
    disabled_sent: bool,
    queued: VecDeque<QueuedItem>,
}

impl Outbox {
    pub fn next_line(&mut self) -> Option<String> {
        self.next_line_at(Instant::now())
    }

    fn next_line_at(&mut self, now: Instant) -> Option<String> {
        if !self.monitor.enabled {
            if self.disabled_sent {
                return None;
            }
            self.disabled_sent = true;
            return Some(encode_summary(&DrivesSummary {
                v: 1,
                g: 0,
                n: 0,
                state: ScanState::Disabled,
                reason: None,
                more: None,
            }));
        }

        if self.queued.is_empty()
            && let Ok(guard) = self.monitor.latest.lock()
            && let Some(sweep) = guard.as_ref()
            && self.last_sent_g != Some(sweep.g)
        {
            for d in &sweep.drives {
                self.queued.push_back(QueuedItem::Drive {
                    record: Box::new(d.clone()),
                    captured_at: sweep.captured_at,
                });
            }
            self.queued
                .push_back(QueuedItem::Summary(sweep.summary.clone()));
            self.last_sent_g = Some(sweep.g);
        }

        match self.queued.pop_front()? {
            QueuedItem::Drive {
                record,
                captured_at,
            } => {
                let elapsed = now.saturating_duration_since(captured_at).as_secs();
                let real_age = record
                    .age
                    .saturating_add(u32::try_from(elapsed).unwrap_or(MAX_AGE_SECS))
                    .min(MAX_AGE_SECS);
                Some(encode(&record, real_age))
            }
            QueuedItem::Summary(sum) => Some(encode_summary(&sum)),
        }
    }
}

/// Run one synchronous sweep and return the exact wire lines for `--sample-drives`.
pub fn sample_drives() -> Vec<String> {
    let cfg = Config::from_env();
    if !cfg.enabled {
        return vec![encode_summary(&DrivesSummary {
            v: 1,
            g: 0,
            n: 0,
            state: ScanState::Disabled,
            reason: None,
            more: None,
        })];
    }
    let sweep = run_platform_sweep(1, &cfg);
    let now = Instant::now();
    let elapsed = now.saturating_duration_since(sweep.captured_at).as_secs() as u32;
    let mut lines: Vec<String> = sweep
        .drives
        .iter()
        .map(|d| encode(d, d.age.saturating_add(elapsed).min(MAX_AGE_SECS)))
        .collect();
    lines.push(encode_summary(&sweep.summary));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use penatia_plugin_host_monitor::drive::{Bus, DriveState, Frame, Kind, Source};

    fn dummy_record(id: &str, g: u32, node: &str, age: u32) -> DriveRecord {
        DriveRecord {
            v: 1,
            g,
            id: id.into(),
            node: node.into(),
            model: Some("Test Drive".into()),
            sn: Some("1234".into()),
            bus: Bus::Nvme,
            kind: Kind::Ssd,
            cap: Some(1_000_000_000),
            state: DriveState::Partial,
            reason: Some(Reason::ToolMissing),
            src: Source::Sysfs,
            os: None,
            flags: None,
            weak: None,
            age,
            root: Some(true),
            mounts: vec![],
            more: None,
            m: None,
        }
    }

    #[test]
    fn outbox_sends_one_line_per_tick_then_summary() {
        let now = Instant::now();
        let sweep = Arc::new(Sweep {
            g: 1,
            captured_at: now,
            drives: vec![
                dummy_record("aaaaaaaaaaaa", 1, "nvme0n1", 0),
                dummy_record("bbbbbbbbbbbb", 1, "sda", 0),
            ],
            summary: DrivesSummary {
                v: 1,
                g: 1,
                n: 2,
                state: ScanState::Ok,
                reason: None,
                more: None,
            },
        });
        let monitor = Monitor::from_shared(true, Arc::new(Mutex::new(Some(sweep))));
        let mut outbox = monitor.outbox();

        let l1 = outbox.next_line_at(now).unwrap();
        let l2 = outbox.next_line_at(now + Duration::from_secs(6)).unwrap();
        let l3 = outbox.next_line_at(now + Duration::from_secs(12)).unwrap();
        assert!(outbox.next_line_at(now + Duration::from_secs(18)).is_none());

        assert!(
            matches!(Frame::parse(l1.as_bytes()), Some(Frame::Drive(r)) if r.node == "nvme0n1")
        );
        assert!(
            matches!(Frame::parse(l2.as_bytes()), Some(Frame::Drive(r)) if r.node == "sda" && r.age == 6)
        );
        assert!(matches!(Frame::parse(l3.as_bytes()), Some(Frame::Summary(s)) if s.n == 2));
    }

    #[test]
    fn reconnect_requeues_latest_sweep_with_real_age() {
        let captured = Instant::now();
        let sweep = Arc::new(Sweep {
            g: 3,
            captured_at: captured,
            drives: vec![dummy_record("aaaaaaaaaaaa", 3, "nvme0n1", 5)],
            summary: DrivesSummary {
                v: 1,
                g: 3,
                n: 1,
                state: ScanState::Ok,
                reason: None,
                more: None,
            },
        });
        let monitor = Monitor::from_shared(true, Arc::new(Mutex::new(Some(sweep))));

        // First connection drains the sweep.
        let mut conn1 = monitor.outbox();
        assert!(conn1.next_line_at(captured).is_some());
        assert!(conn1.next_line_at(captured).is_some());
        assert!(conn1.next_line_at(captured).is_none());

        // Reconnect 45 seconds later re-queues the latest sweep with age = 5 + 45 = 50.
        let mut conn2 = monitor.outbox();
        let line = conn2
            .next_line_at(captured + Duration::from_secs(45))
            .unwrap();
        let Frame::Drive(rec) = Frame::parse(line.as_bytes()).unwrap() else {
            panic!("expected Drive");
        };
        assert_eq!(rec.age, 50);
    }

    #[test]
    fn disabled_sends_one_summary() {
        let monitor = Monitor::from_shared(false, Arc::new(Mutex::new(None)));
        let mut outbox = monitor.outbox();
        let line = outbox.next_line().unwrap();
        let Frame::Summary(sum) = Frame::parse(line.as_bytes()).unwrap() else {
            panic!("expected Summary");
        };
        assert_eq!(sum.state, ScanState::Disabled);
        assert_eq!(sum.g, 0);
        assert_eq!(sum.n, 0);
        assert!(outbox.next_line().is_none());
    }
}
