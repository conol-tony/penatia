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
pub struct MeasuredDrive {
    pub record: DriveRecord,
    /// Monotonic instant when `record.age` was accurate, so slow sibling probes
    /// do not double-count into an export file's age.
    pub measured_at: Instant,
}

#[derive(Clone, Debug)]
pub struct Sweep {
    pub g: u32,
    pub drives: Vec<MeasuredDrive>,
    pub summary: DrivesSummary,
}

fn build_sweep(g: u32, outcome: Result<(Vec<(DriveRecord, Instant)>, bool), Reason>) -> Sweep {
    match outcome {
        Ok((raw_drives, more)) => {
            let mut drives = Vec::with_capacity(raw_drives.len());
            for (record, measured_at) in raw_drives {
                if !record.is_valid() {
                    // Never drop an unsendable record and emit ScanState::Ok with a reduced `n`,
                    // which could falsely retire an existing drive on the gateway.
                    eprintln!(
                        "drive {}: invalid record encountered; reporting scan error",
                        record.node
                    );
                    return Sweep {
                        g,
                        drives: Vec::new(),
                        summary: DrivesSummary {
                            v: 1,
                            g,
                            n: 0,
                            state: ScanState::Error,
                            reason: Some(Reason::Invalid),
                            more: None,
                        },
                    };
                }
                drives.push(MeasuredDrive {
                    record,
                    measured_at,
                });
            }
            let n = drives.len() as u8;
            Sweep {
                g,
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

fn run_platform_sweep(g: u32, cfg: &Config) -> Sweep {
    let deadline = Instant::now() + SWEEP_TIMEOUT;

    #[cfg(target_os = "linux")]
    let outcome = linux::sweep(g, cfg, deadline);
    #[cfg(target_os = "macos")]
    let outcome = macos::sweep(g, cfg, deadline);
    #[cfg(target_os = "windows")]
    let outcome = windows::sweep(g, cfg, deadline);
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    let outcome: Result<(Vec<(DriveRecord, Instant)>, bool), Reason> = {
        let _ = (cfg, deadline);
        Err(Reason::Unsupported)
    };

    build_sweep(g, outcome)
}

fn log_reason_changes(last: &mut HashMap<String, Option<Reason>>, sweep: &Sweep) {
    for d in &sweep.drives {
        let prev = last.get(&d.record.node).copied();
        if prev != Some(d.record.reason) {
            if let Some(reason) = d.record.reason {
                eprintln!(
                    "drive {}: {:?} ({:?})",
                    d.record.node, d.record.state, reason
                );
            }
            last.insert(d.record.node.clone(), d.record.reason);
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
        measured_at: Instant,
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
                    record: Box::new(d.record.clone()),
                    measured_at: d.measured_at,
                });
            }
            self.queued
                .push_back(QueuedItem::Summary(sweep.summary.clone()));
            self.last_sent_g = Some(sweep.g);
        }

        match self.queued.pop_front()? {
            QueuedItem::Drive {
                record,
                measured_at,
            } => {
                let elapsed = now.saturating_duration_since(measured_at).as_secs();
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
    let mut lines: Vec<String> = sweep
        .drives
        .iter()
        .map(|d| {
            let elapsed = now.saturating_duration_since(d.measured_at).as_secs();
            let real_age = d
                .record
                .age
                .saturating_add(u32::try_from(elapsed).unwrap_or(MAX_AGE_SECS))
                .min(MAX_AGE_SECS);
            encode(&d.record, real_age)
        })
        .collect();
    lines.push(encode_summary(&sweep.summary));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use penatia_plugin_host_monitor::drive::{
        Bus, CapValue, DriveState, Frame, Kind, MAX_PAYLOAD, Metrics, Source, Tracker,
        capability_id,
    };
    use proptest::prelude::*;
    use std::collections::BTreeMap;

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
        let sweep = Arc::new(build_sweep(
            1,
            Ok((
                vec![
                    (dummy_record("aaaaaaaaaaaa", 1, "nvme0n1", 0), now),
                    (dummy_record("bbbbbbbbbbbb", 1, "sda", 0), now),
                ],
                false,
            )),
        ));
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
        let sweep = Arc::new(build_sweep(
            3,
            Ok((
                vec![(dummy_record("aaaaaaaaaaaa", 3, "nvme0n1", 5), captured)],
                false,
            )),
        ));
        let monitor = Monitor::from_shared(true, Arc::new(Mutex::new(Some(sweep))));

        let mut conn1 = monitor.outbox();
        assert!(conn1.next_line_at(captured).is_some());
        assert!(conn1.next_line_at(captured).is_some());
        assert!(conn1.next_line_at(captured).is_none());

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

    #[test]
    fn failed_enumeration_preserves_existing_failing_drive_in_tracker() {
        let now = Instant::now();
        let mut failing = dummy_record("aaaaaaaaaaaa", 1, "sda", 1);
        failing.state = DriveState::Ok;
        failing.reason = None;
        failing.src = Source::Smartctl;
        failing.m = Some(Metrics {
            pass: Some(false),
            ..Metrics::default()
        });

        let shared = Arc::new(Mutex::new(Some(Arc::new(build_sweep(
            1,
            Ok((vec![(failing, now)], false)),
        )))));
        let monitor = Monitor::from_shared(true, shared.clone());
        let mut outbox = monitor.outbox();
        let mut tracker = Tracker::new();
        tracker.on_host_report();

        let mut published: BTreeMap<String, CapValue> = BTreeMap::new();
        while let Some(line) = outbox.next_line_at(now) {
            let frame = Frame::parse(line.as_bytes()).unwrap();
            for obs in tracker.on_frame(&frame).observations {
                published.insert(obs.capability, obs.value);
            }
        }
        assert_eq!(
            published.get(&capability_id("aaaaaaaaaaaa", "health")),
            Some(&CapValue::Bool(false))
        );

        // Feed actual malformed Windows, macOS, Linux, and unsendable-record outcomes through
        // build_sweep -> Outbox -> Frame::parse -> Tracker; the failing drive must survive every one!
        let mut bad_rec = dummy_record("bbbbbbbbbbbb", 6, "sdb", 0);
        bad_rec.v = 2; // invalid record

        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("sys/block/sda/device")).unwrap();
        std::fs::write(dir.path().join("sys/block/sda/removable"), b"0\n").unwrap(); // missing size!

        let malformed_sweeps = vec![
            build_sweep(
                2,
                windows::parse_storage_json(br#"{"disks":null,"parts":[]}"#, 2)
                    .map(|(r, m)| (r.into_iter().map(|x| (x, now)).collect(), m))
                    .ok_or(Reason::Invalid),
            ),
            build_sweep(
                3,
                windows::parse_storage_json(br#"{"disks":[null,{"DeviceId":"1"}]}"#, 3)
                    .map(|(r, m)| (r.into_iter().map(|x| (x, now)).collect(), m))
                    .ok_or(Reason::Invalid),
            ),
            build_sweep(
                4,
                macos::parse_system_profiler(br#"{"SPNVMeDataType":[{"_items":42}]}"#)
                    .map(|_| (vec![], false)),
            ),
            build_sweep(
                5,
                linux::scan_sysfs(dir.path())
                    .map(|_| (vec![], false))
                    .map_err(|_| Reason::Invalid),
            ),
            build_sweep(6, Ok((vec![(bad_rec, now)], false))),
        ];

        for (step, sweep) in malformed_sweeps.into_iter().enumerate() {
            assert_eq!(sweep.summary.state, ScanState::Error, "step {step}");
            *shared.lock().unwrap() = Some(Arc::new(sweep));
            while let Some(line) =
                outbox.next_line_at(now + Duration::from_secs(600 * (step as u64 + 1)))
            {
                let frame = Frame::parse(line.as_bytes()).unwrap();
                for obs in tracker.on_frame(&frame).observations {
                    published.insert(obs.capability, obs.value);
                }
            }
            assert_eq!(
                published.get(&capability_id("aaaaaaaaaaaa", "health")),
                Some(&CapValue::Bool(false)),
                "step {step} must not retire existing failing drive"
            );
        }
    }

    #[test]
    fn macos_missing_bsd_name_preserves_failing_drive_while_valid_empty_retires() {
        let now = Instant::now();
        let fixture: serde_json::Value = serde_json::from_slice(include_bytes!(
            "../../tests/fixtures/drive_health/macos_system_profiler.json"
        ))
        .unwrap();

        // Generation 1: failing macOS disk from real system_profiler fixture.
        let mut failing_json = fixture.clone();
        failing_json["SPNVMeDataType"][0]["_items"][0]["smart_status"] =
            serde_json::json!("Failing");
        let disks1 =
            macos::parse_system_profiler(&serde_json::to_vec(&failing_json).unwrap()).unwrap();
        assert_eq!(disks1.len(), 1);
        let recs1 = macos::build_records(
            1,
            &disks1,
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
        );
        let drive_id = recs1[0].id.clone();

        let shared = Arc::new(Mutex::new(Some(Arc::new(build_sweep(
            1,
            Ok((recs1.into_iter().map(|r| (r, now)).collect(), false)),
        )))));
        let monitor = Monitor::from_shared(true, shared.clone());
        let mut outbox = monitor.outbox();
        let mut tracker = Tracker::new();
        tracker.on_host_report();

        let mut published: BTreeMap<String, CapValue> = BTreeMap::new();
        while let Some(line) = outbox.next_line_at(now) {
            let frame = Frame::parse(line.as_bytes()).unwrap();
            for obs in tracker.on_frame(&frame).observations {
                published.insert(obs.capability, obs.value);
            }
        }
        let info_cap = capability_id(&drive_id, "info");
        assert!(
            matches!(published.get(&info_cap), Some(CapValue::Text(s)) if s.contains("\"failing\"")),
            "gen 1 must publish failing macOS verdict"
        );

        // Generation 2: delete ONLY `bsd_name`, leaving model/serial/size/failure intact.
        let mut missing_bsd = failing_json;
        missing_bsd["SPNVMeDataType"][0]["_items"][0]
            .as_object_mut()
            .unwrap()
            .remove("bsd_name");
        let res2 = macos::parse_system_profiler(&serde_json::to_vec(&missing_bsd).unwrap());
        assert_eq!(res2, Err(Reason::Invalid));
        let sweep2 = build_sweep(2, res2.map(|_| (vec![], false)));
        assert_eq!(sweep2.summary.state, ScanState::Error);
        assert_eq!(sweep2.summary.reason, Some(Reason::Invalid));
        *shared.lock().unwrap() = Some(Arc::new(sweep2));
        while let Some(line) = outbox.next_line_at(now + Duration::from_secs(600)) {
            let frame = Frame::parse(line.as_bytes()).unwrap();
            for obs in tracker.on_frame(&frame).observations {
                published.insert(obs.capability, obs.value);
            }
        }
        assert!(
            matches!(published.get(&info_cap), Some(CapValue::Text(s)) if s.contains("\"failing\"")),
            "missing bsd_name must preserve prior failing drive rather than retiring it"
        );

        // Generation 3 (positive retirement control): valid empty controller inventory retires cleanly.
        let empty_res = macos::parse_system_profiler(
            br#"{"SPNVMeDataType":[{"_name":"Apple Fabric","_items":[]}],"SPSerialATADataType":[]}"#,
        );
        assert_eq!(empty_res, Ok(vec![]));
        let sweep3 = build_sweep(3, empty_res.map(|_| (vec![], false)));
        assert_eq!(sweep3.summary.state, ScanState::Ok);
        assert_eq!(sweep3.summary.n, 0);
        *shared.lock().unwrap() = Some(Arc::new(sweep3));
        while let Some(line) = outbox.next_line_at(now + Duration::from_secs(1200)) {
            let frame = Frame::parse(line.as_bytes()).unwrap();
            for obs in tracker.on_frame(&frame).observations {
                published.insert(obs.capability, obs.value);
            }
        }
        assert_eq!(
            published.get(&info_cap),
            Some(&CapValue::Null),
            "valid empty inventory must retire previously known drive"
        );
    }

    proptest! {
        #[test]
        fn prop_outbox_to_tracker_converges_across_sweeps_and_reconnects(
            sweeps in prop::collection::vec(
                (prop::collection::vec(0usize..3, 0..=3), any::<bool>(), any::<bool>()),
                1..=12
            )
        ) {
            let ids = ["aaaaaaaaaaaa", "bbbbbbbbbbbb", "cccccccccccc"];
            let nodes = ["nvme0n1", "sda", "sdb"];
            let base = Instant::now();
            let shared: Arc<Mutex<Option<Arc<Sweep>>>> = Arc::new(Mutex::new(None));
            let monitor = Monitor::from_shared(true, shared.clone());
            let mut outbox = monitor.outbox();
            let mut tracker = Tracker::new();
            tracker.on_host_report();
            let mut published: BTreeMap<String, CapValue> = BTreeMap::new();
            let mut tick = 0u64;

            for (g, (idxs, is_error, reconnect)) in (1u32..).zip(sweeps) {
                let mut unique = Vec::new();
                for i in idxs {
                    if !unique.contains(&i) {
                        unique.push(i);
                    }
                }
                let sweep = if is_error {
                    build_sweep(g, Err(Reason::Timeout))
                } else {
                    let drives = unique
                        .iter()
                        .map(|&i| (dummy_record(ids[i], g, nodes[i], 0), base + Duration::from_secs(tick)))
                        .collect();
                    build_sweep(g, Ok((drives, false)))
                };
                *shared.lock().unwrap() = Some(Arc::new(sweep));
                if reconnect {
                    outbox = monitor.outbox();
                }

                let mut sent_drives = 0usize;
                while let Some(line) = outbox.next_line_at(base + Duration::from_secs(tick)) {
                    tick += 6;
                    prop_assert!(line.len() <= MAX_PAYLOAD);
                    let frame = Frame::parse(line.as_bytes()).expect("outbox must emit valid wire lines");
                    match &frame {
                        Frame::Drive(_) => sent_drives += 1,
                        Frame::Summary(s) if s.state == ScanState::Ok => {
                            prop_assert_eq!(sent_drives, usize::from(s.n));
                            sent_drives = 0;
                        }
                        _ => {}
                    }
                    for obs in tracker.on_frame(&frame).observations {
                        published.insert(obs.capability, obs.value);
                    }
                }

                if !is_error {
                    // After a successful sweep drains, live set matches `unique` exactly.
                    for (i, id) in ids.iter().enumerate() {
                        let info_val = published.get(&capability_id(id, "info"));
                        if unique.contains(&i) {
                            prop_assert!(matches!(info_val, Some(CapValue::Text(_))));
                        } else if let Some(val) = info_val {
                            prop_assert_eq!(val, &CapValue::Null);
                        }
                    }
                }
            }
        }
    }
}
