//! GPU status collection, identity, background worker, and wire emission.

#[cfg(any(target_os = "linux", test))]
pub mod linux;
#[cfg(any(target_os = "macos", test))]
pub mod macos;
pub mod nvidia;
#[cfg(any(target_os = "windows", test))]
pub mod windows;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use penatia_plugin_host_monitor::gpu::{self, Gpu, Record};
use sha2::{Digest, Sha256};

const WORKER_FRESHNESS: Duration = Duration::from_secs(8);
const BACKOFF_INITIAL: Duration = Duration::from_secs(30);
const BACKOFF_MAX: Duration = Duration::from_secs(300);
const MISSING_BINARY_RETRY: Duration = Duration::from_secs(300);

/// Compute the stable 12-hex GPU ID:
/// `hex(SHA-256("penatia-gpu-v1\0" + kind + "\0" + value))[..12]`.
pub fn gpu_id(kind: &str, value: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"penatia-gpu-v1\0");
    hasher.update(kind.as_bytes());
    hasher.update(b"\0");
    hasher.update(value.as_bytes());
    let digest = hasher.finalize();
    let hex = hex::encode(digest);
    hex[..gpu::GPU_ID_LEN].to_owned()
}

/// Configuration resolved from environment variables.
#[derive(Clone, Debug)]
pub struct Config {
    pub disabled: bool,
    pub linux_root: PathBuf,
    pub nvidia_smi_override: Option<PathBuf>,
}

impl Config {
    pub fn from_env() -> Self {
        let disabled = std::env::var("PENATIA_GPU")
            .ok()
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("off"));
        let linux_root = std::env::var_os("PENATIA_GPU_ROOT")
            .filter(|v| !v.is_empty())
            .map_or_else(|| PathBuf::from("/"), PathBuf::from);
        let nvidia_smi_override = std::env::var_os("PENATIA_NVIDIA_SMI")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Self {
            disabled,
            linux_root,
            nvidia_smi_override,
        }
    }
}

#[derive(Clone, Debug)]
pub enum WorkerPayload {
    Nvidia(HashMap<String, nvidia::Reading>),
    #[cfg(target_os = "macos")]
    Mac(Vec<macos::Reading>),
    #[cfg(target_os = "windows")]
    Windows {
        nvidia: HashMap<String, nvidia::Reading>,
        pdh_util: HashMap<windows::Luid, f64>,
        pdh_mem: HashMap<windows::Luid, u64>,
    },
}

#[derive(Clone, Debug)]
struct WorkerSample {
    at: Instant,
    taken: bool,
    payload: WorkerPayload,
}

#[derive(Default)]
struct WorkerSlot {
    latest: Option<WorkerSample>,
    trigger: u64,
    completed: u64,
    stop: bool,
    want_nvidia: bool,
}

impl WorkerSlot {
    /// Take the latest result if unused and within `max_age`.
    fn take_fresh(&mut self, now: Instant, max_age: Duration) -> Option<WorkerPayload> {
        let sample = self.latest.as_mut()?;
        if sample.taken || now.saturating_duration_since(sample.at) > max_age {
            return None;
        }
        sample.taken = true;
        Some(sample.payload.clone())
    }
}

struct Backoff {
    consecutive_failures: u32,
    next_allowed: Option<Instant>,
    last_reason: Option<&'static str>,
}

impl Backoff {
    const fn new() -> Self {
        Self {
            consecutive_failures: 0,
            next_allowed: None,
            last_reason: None,
        }
    }

    fn allowed(&self, now: Instant) -> bool {
        self.next_allowed.is_none_or(|t| now >= t)
    }

    fn record_ok(&mut self) {
        self.consecutive_failures = 0;
        self.next_allowed = None;
        self.last_reason = None;
    }

    fn record_missing(&mut self, provider: &str, now: Instant) {
        self.next_allowed = Some(now + MISSING_BINARY_RETRY);
        self.log_once(provider, "binary not found");
    }

    fn record_failure(&mut self, provider: &str, reason: &'static str, now: Instant) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= 3 {
            let shift = (self.consecutive_failures - 3).min(4);
            let delay = (BACKOFF_INITIAL.saturating_mul(1u32 << shift)).min(BACKOFF_MAX);
            self.next_allowed = Some(now + delay);
        }
        self.log_once(provider, reason);
    }

    fn log_once(&mut self, provider: &str, reason: &'static str) {
        if self.last_reason != Some(reason) {
            self.last_reason = Some(reason);
            eprintln!("gpu/{provider}: {reason}");
        }
    }
}

struct Worker {
    shared: Arc<(Mutex<WorkerSlot>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn start(config: Config) -> Self {
        let shared = Arc::new((Mutex::new(WorkerSlot::default()), Condvar::new()));
        let bg = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("penatia-gpu-worker".into())
            .spawn(move || worker_loop(bg, config))
            .ok();
        Self { shared, thread }
    }

    fn request(&self, want_nvidia: bool) -> u64 {
        let (lock, cvar) = &*self.shared;
        let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
        slot.want_nvidia = want_nvidia;
        slot.trigger = slot.trigger.wrapping_add(1);
        let target = slot.trigger;
        cvar.notify_one();
        target
    }

    fn wait_for(&self, target: u64, timeout: Duration) {
        let (lock, cvar) = &*self.shared;
        let deadline = Instant::now() + timeout;
        let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
        while slot.completed != target && !slot.stop {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (guard, wait_res) = cvar
                .wait_timeout(slot, rem)
                .unwrap_or_else(|e| e.into_inner());
            slot = guard;
            if wait_res.timed_out() {
                break;
            }
        }
    }

    fn take_fresh(&self) -> Option<WorkerPayload> {
        let (lock, _) = &*self.shared;
        let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
        slot.take_fresh(Instant::now(), WORKER_FRESHNESS)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut slot) = lock.lock() {
            slot.stop = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn worker_loop(shared: Arc<(Mutex<WorkerSlot>, Condvar)>, config: Config) {
    let mut nv_client = nvidia::Client::default();
    let mut nv_backoff = Backoff::new();
    #[cfg(target_os = "macos")]
    let mut mac_backoff = Backoff::new();
    #[cfg(target_os = "windows")]
    let mut pdh = windows::ffi::PdhSession::open();

    let mut last_seen = 0u64;
    loop {
        let (target, want_nvidia) = {
            let (lock, cvar) = &*shared;
            let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !slot.stop && slot.trigger == last_seen {
                slot = cvar.wait(slot).unwrap_or_else(|e| e.into_inner());
            }
            if slot.stop {
                return;
            }
            (slot.trigger, slot.want_nvidia)
        };
        last_seen = target;

        let now = Instant::now();
        let payload: Option<WorkerPayload> = {
            #[cfg(target_os = "macos")]
            {
                let _ = (want_nvidia, &mut nv_client, &mut nv_backoff);
                if mac_backoff.allowed(now) {
                    match macos::sample_ioreg() {
                        Ok(readings) => {
                            mac_backoff.record_ok();
                            Some(WorkerPayload::Mac(readings))
                        }
                        Err(crate::run::RunError::NotFound) => {
                            mac_backoff.record_missing("macos", now);
                            None
                        }
                        Err(crate::run::RunError::Timeout) => {
                            mac_backoff.record_failure("macos", "ioreg timed out", now);
                            None
                        }
                        Err(crate::run::RunError::Io(_)) => {
                            mac_backoff.record_failure("macos", "ioreg failed", now);
                            None
                        }
                    }
                } else {
                    None
                }
            }
            #[cfg(target_os = "windows")]
            {
                let mut nv_map = HashMap::new();
                if want_nvidia && nv_backoff.allowed(now) {
                    if let Some(bin) = nvidia::find_binary(config.nvidia_smi_override.as_deref()) {
                        match nv_client.query(&bin) {
                            Ok(rows) => {
                                nv_backoff.record_ok();
                                for r in rows {
                                    nv_map.insert(r.pci_addr.clone(), r);
                                }
                            }
                            Err(nvidia::QueryError::MissingBinary) => {
                                nv_backoff.record_missing("nvidia", now);
                            }
                            Err(nvidia::QueryError::Timeout) => {
                                nv_backoff.record_failure("nvidia", "nvidia-smi timed out", now);
                            }
                            Err(nvidia::QueryError::Failed) => {
                                nv_backoff.record_failure("nvidia", "nvidia-smi failed", now);
                            }
                        }
                    } else {
                        nv_backoff.record_missing("nvidia", now);
                    }
                }
                let (pdh_util, pdh_mem) = pdh
                    .as_mut()
                    .map_or_else(|| (HashMap::new(), HashMap::new()), |s| s.collect());
                Some(WorkerPayload::Windows {
                    nvidia: nv_map,
                    pdh_util,
                    pdh_mem,
                })
            }
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            {
                if want_nvidia && nv_backoff.allowed(now) {
                    if let Some(bin) = nvidia::find_binary(config.nvidia_smi_override.as_deref()) {
                        match nv_client.query(&bin) {
                            Ok(rows) => {
                                nv_backoff.record_ok();
                                let map =
                                    rows.into_iter().map(|r| (r.pci_addr.clone(), r)).collect();
                                Some(WorkerPayload::Nvidia(map))
                            }
                            Err(nvidia::QueryError::MissingBinary) => {
                                nv_backoff.record_missing("nvidia", now);
                                None
                            }
                            Err(nvidia::QueryError::Timeout) => {
                                nv_backoff.record_failure("nvidia", "nvidia-smi timed out", now);
                                None
                            }
                            Err(nvidia::QueryError::Failed) => {
                                nv_backoff.record_failure("nvidia", "nvidia-smi failed", now);
                                None
                            }
                        }
                    } else {
                        nv_backoff.record_missing("nvidia", now);
                        None
                    }
                } else {
                    None
                }
            }
        };

        let (lock, cvar) = &*shared;
        let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = payload {
            slot.latest = Some(WorkerSample {
                at: Instant::now(),
                taken: false,
                payload: p,
            });
        }
        slot.completed = target;
        cvar.notify_all();
    }
}

pub struct Sampler {
    config: Config,
    started: Instant,
    worker: Option<Worker>,
    #[cfg(target_os = "linux")]
    linux: linux::LinuxCollector,
    #[cfg(target_os = "macos")]
    known_mac: Vec<(String, String, Option<String>)>,
    sent_empty: bool,
    last_had_gpus: bool,
    last_enum_err: Option<String>,
}

impl Sampler {
    pub fn new() -> Self {
        Self::with_config(Config::from_env())
    }

    pub fn with_config(config: Config) -> Self {
        let worker = (!config.disabled).then(|| Worker::start(config.clone()));
        #[cfg(target_os = "linux")]
        let linux = linux::LinuxCollector::new(config.linux_root.clone());
        Self {
            config,
            started: Instant::now(),
            worker,
            #[cfg(target_os = "linux")]
            linux,
            #[cfg(target_os = "macos")]
            known_mac: Vec::new(),
            sent_empty: false,
            last_had_gpus: false,
            last_enum_err: None,
        }
    }

    #[cfg(test)]
    pub fn is_disabled(&self) -> bool {
        self.config.disabled
    }

    /// Reset per-connection empty-record state when a new P1 session opens.
    pub fn reset_connection(&mut self) {
        self.sent_empty = false;
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Collect one GPU record synchronously for `--sample-gpu`, waiting for one
    /// background worker cycle if needed.
    pub fn sample_blocking(&mut self) -> Option<String> {
        if self.config.disabled {
            return None;
        }
        let want_nvidia = self.want_nvidia();
        if let Some(worker) = &self.worker {
            let needs_wait = want_nvidia || cfg!(any(target_os = "macos", target_os = "windows"));
            if needs_wait {
                let target = worker.request(want_nvidia);
                worker.wait_for(target, Duration::from_secs(2));
            }
        }
        let mut gpus = self.collect_once().ok()?;
        // Prime a 1-second RC6 baseline when an Intel i915/xe GPU is present so
        // `--sample-gpu` can report `awake` on its own.
        if gpus.iter().any(|g| {
            g.vendor == gpu::Vendor::Intel
                && g.awake.is_none()
                && matches!(g.drv.as_deref(), Some("i915" | "xe"))
        }) {
            thread::sleep(Duration::from_secs(1));
            if let Ok(second) = self.collect_once() {
                gpus = second;
            }
        }
        let rec = Record {
            v: 1,
            g: gpus,
            more: None,
        };
        Some(gpu::encode(&rec))
    }

    /// Non-blocking per-tick wire line.
    ///
    /// - Disabled: always `None`.
    /// - Enumeration error: `None` (never sent as empty; guest watchdog expires old data).
    /// - Non-empty GPU set: always `Some(line)`.
    /// - Empty GPU set: `Some(empty_line)` once per connection and once when transitioning
    ///   from non-empty to empty, then `None`.
    pub fn next_wire_line(&mut self) -> Option<String> {
        if self.config.disabled {
            return None;
        }
        let result = self.collect_once();
        // Trigger next async worker cycle after consuming current slot.
        let want_nvidia = self.want_nvidia();
        if let Some(worker) = &self.worker
            && (want_nvidia || cfg!(any(target_os = "macos", target_os = "windows")))
        {
            worker.request(want_nvidia);
        }

        let gpus = match result {
            Ok(g) => {
                self.last_enum_err = None;
                g
            }
            Err(reason) => {
                if self.last_enum_err.as_deref() != Some(reason.as_str()) {
                    eprintln!("gpu/enum: {reason}");
                    self.last_enum_err = Some(reason);
                }
                return None;
            }
        };

        if gpus.is_empty() {
            if !self.sent_empty || self.last_had_gpus {
                self.sent_empty = true;
                self.last_had_gpus = false;
                return Some(gpu::encode(&Record::empty()));
            }
            return None;
        }

        self.sent_empty = false;
        self.last_had_gpus = true;
        Some(gpu::encode(&Record {
            v: 1,
            g: gpus,
            more: None,
        }))
    }

    fn want_nvidia(&mut self) -> bool {
        #[cfg(target_os = "linux")]
        {
            let now_ms = self.now_ms();
            self.linux.has_active_nvidia(now_ms)
        }
        #[cfg(target_os = "windows")]
        {
            true
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            false
        }
    }

    fn collect_once(&mut self) -> Result<Vec<Gpu>, String> {
        let payload = self.worker.as_ref().and_then(Worker::take_fresh);
        #[cfg(target_os = "linux")]
        {
            let nv_map = match payload {
                Some(WorkerPayload::Nvidia(map)) => Some(map),
                _ => None,
            };
            let now_ms = self.now_ms();
            self.linux
                .sample_at(now_ms, nv_map.as_ref())
                .map_err(|e| e.to_string())
        }
        #[cfg(target_os = "macos")]
        {
            use penatia_plugin_host_monitor::gpu::{GpuKind, MemKind, State, UtilSource, Vendor};
            match payload {
                Some(WorkerPayload::Mac(readings)) => {
                    self.known_mac = readings
                        .iter()
                        .map(|r| {
                            (
                                gpu_id("apple", &format!("{}\0{}", r.model, r.index)),
                                r.model.clone(),
                                r.driver.clone(),
                            )
                        })
                        .collect();
                    Ok(readings
                        .into_iter()
                        .map(|r| {
                            let id = gpu_id("apple", &format!("{}\0{}", r.model, r.index));
                            let mut g = Gpu {
                                id,
                                model: r.model,
                                vendor: Vendor::Apple,
                                drv: r.driver,
                                kind: GpuKind::Integrated,
                                mem: MemKind::Shared,
                                st: State::Unavailable,
                                src: if r.util.is_some() {
                                    UtilSource::AppleAgx
                                } else {
                                    UtilSource::None
                                },
                                util: r.util,
                                awake: None,
                                vram: None,
                                shared: r.shared_bytes,
                                temp: None,
                                power: None,
                                clock: None,
                            };
                            g.st = g.compute_state(false);
                            g
                        })
                        .collect())
                }
                _ => Ok(self
                    .known_mac
                    .iter()
                    .map(|(id, model, drv)| Gpu {
                        id: id.clone(),
                        model: model.clone(),
                        vendor: Vendor::Apple,
                        drv: drv.clone(),
                        kind: GpuKind::Integrated,
                        mem: MemKind::Shared,
                        st: State::Unavailable,
                        src: UtilSource::None,
                        util: None,
                        awake: None,
                        vram: None,
                        shared: None,
                        temp: None,
                        power: None,
                        clock: None,
                    })
                    .collect()),
            }
        }
        #[cfg(target_os = "windows")]
        {
            use penatia_plugin_host_monitor::gpu::{GpuKind, MemKind, State, UtilSource, Vendor};
            let adapters = windows::ffi::enumerate_dxgi();
            let (nv_map, pdh_util, pdh_mem) = match payload {
                Some(WorkerPayload::Windows {
                    nvidia,
                    pdh_util,
                    pdh_mem,
                }) => (nvidia, pdh_util, pdh_mem),
                _ => (HashMap::new(), HashMap::new(), HashMap::new()),
            };
            let mut by_sig: HashMap<String, usize> = HashMap::new();
            let mut out = Vec::new();
            let mut nv_used = false;
            if !nv_map.is_empty() {
                // Replace NVIDIA DXGI adapters with nvidia-smi results when working.
                let mut nv_rows: Vec<&nvidia::Reading> = nv_map.values().collect();
                nv_rows.sort_by(|a, b| a.pci_addr.cmp(&b.pci_addr));
                for r in nv_rows {
                    let pci_val = match &r.pci_vendor_device {
                        Some(vd) => format!("{}\0{vd}", r.pci_addr),
                        None => format!("{}\010de:0000", r.pci_addr),
                    };
                    let mut g = Gpu {
                        id: gpu_id("pci", &pci_val),
                        model: r.name.clone(),
                        vendor: Vendor::Nvidia,
                        drv: r
                            .driver_version
                            .as_ref()
                            .map(|v| format!("nvidia {v}"))
                            .or_else(|| Some("nvidia".into())),
                        kind: GpuKind::Discrete,
                        mem: MemKind::Dedicated,
                        st: State::Unavailable,
                        src: if r.util.is_some() {
                            UtilSource::NvidiaSmi
                        } else {
                            UtilSource::None
                        },
                        util: r.util,
                        awake: None,
                        vram: r.vram,
                        shared: None,
                        temp: r.temp,
                        power: r.power,
                        clock: r.clock,
                    };
                    g.st = g.compute_state(false);
                    out.push(g);
                }
                nv_used = true;
            }
            for a in adapters {
                if nv_used && a.vendor == Vendor::Nvidia {
                    continue;
                }
                let sig = format!(
                    "{:04x}:{:04x}:{:08x}:{:02x}",
                    a.vendor_id, a.device_id, a.subsys_id, a.revision
                );
                let ord = *by_sig
                    .entry(sig.clone())
                    .and_modify(|n| *n += 1)
                    .or_insert(0);
                let id = gpu_id("win", &format!("{sig}\0{ord}"));
                let util = pdh_util.get(&a.luid).copied();
                let vram = if a.kind == GpuKind::Discrete && a.dedicated_video_memory > 0 {
                    pdh_mem
                        .get(&a.luid)
                        .copied()
                        .filter(|u| *u <= a.dedicated_video_memory)
                        .map(|u| [u, a.dedicated_video_memory])
                } else {
                    None
                };
                let mut g = Gpu {
                    id,
                    model: if a.description.is_empty() {
                        "Windows GPU".into()
                    } else {
                        a.description
                    },
                    vendor: a.vendor,
                    drv: Some("dxgi".into()),
                    kind: a.kind,
                    mem: a.mem,
                    st: State::Unavailable,
                    src: if util.is_some() {
                        UtilSource::PdhEngine
                    } else {
                        UtilSource::None
                    },
                    util,
                    awake: None,
                    vram,
                    shared: None,
                    temp: None,
                    power: None,
                    clock: None,
                };
                g.st = g.compute_state(false);
                out.push(g);
            }
            Ok(out)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            let _ = payload;
            Ok(Vec::new())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use penatia_plugin_host_monitor::gpu::{MAX_PAYLOAD_BYTES, State, UtilSource, Vendor};
    use proptest::prelude::*;
    use std::fs;

    #[test]
    fn wire_budget_matches_penatia_wire_constant() {
        assert_eq!(MAX_PAYLOAD_BYTES + 66, penatia_wire::MAX_LINE);
    }

    #[test]
    fn ids_ignore_card_numbering_and_sensor_failures() {
        let dir1 = tempfile::tempdir().unwrap();
        let dev1 = dir1.path().join("sys/class/drm/card0/device");
        fs::create_dir_all(&dev1).unwrap();
        fs::write(
            dev1.join("uevent"),
            "DRIVER=i915\nPCI_SLOT_NAME=0000:00:02.0\n",
        )
        .unwrap();
        fs::write(dev1.join("vendor"), "0x8086\n").unwrap();
        fs::write(dev1.join("device"), "0xa7a8\n").unwrap();

        let dir2 = tempfile::tempdir().unwrap();
        let dev2 = dir2.path().join("sys/class/drm/card3/device");
        fs::create_dir_all(dir2.path().join("sys/class/drm/card3/gt/gt0")).unwrap();
        fs::create_dir_all(&dev2).unwrap();
        fs::write(
            dev2.join("uevent"),
            "DRIVER=i915\nPCI_SLOT_NAME=0000:00:02.0\n",
        )
        .unwrap();
        fs::write(dev2.join("vendor"), "0x8086\n").unwrap();
        fs::write(dev2.join("device"), "0xa7a8\n").unwrap();
        fs::write(
            dir2.path()
                .join("sys/class/drm/card3/gt/gt0/rps_act_freq_mhz"),
            "300\n",
        )
        .unwrap();

        let mut c1 = linux::LinuxCollector::new(dir1.path().to_path_buf());
        let mut c2 = linux::LinuxCollector::new(dir2.path().to_path_buf());
        let g1 = c1.sample_at(1_000, None).unwrap();
        let g2 = c2.sample_at(1_000, None).unwrap();
        assert_eq!(g1.len(), 1);
        assert_eq!(g2.len(), 1);
        assert_eq!(g1[0].id, g2[0].id);
        assert_eq!(g1[0].st, State::Unavailable);
        assert_eq!(g2[0].st, State::Partial);
    }

    #[test]
    fn nvidia_card_in_sysfs_and_cli_appears_once() {
        let dir = tempfile::tempdir().unwrap();
        let dev = dir.path().join("sys/class/drm/card0/device");
        fs::create_dir_all(&dev).unwrap();
        fs::write(
            dev.join("uevent"),
            "DRIVER=nvidia\nPCI_SLOT_NAME=0000:01:00.0\n",
        )
        .unwrap();
        fs::write(dev.join("vendor"), "0x10de\n").unwrap();
        fs::write(dev.join("device"), "0x2684\n").unwrap();

        let csv = "00000000:01:00.0, 0x268410DE, 560.35.03, 62, 8192, 24564, 68, 312.40, 450.00, 2520, 2850, NVIDIA GeForce RTX 4090\n";
        let readings: HashMap<String, nvidia::Reading> = nvidia::parse(csv)
            .into_iter()
            .map(|r| (r.pci_addr.clone(), r))
            .collect();

        let mut c = linux::LinuxCollector::new(dir.path().to_path_buf());
        let gpus = c.sample_at(1_000, Some(&readings)).unwrap();
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].id, gpu_id("pci", "0000:01:00.0\x0010de:2684"));
        assert_eq!(gpus[0].vendor, Vendor::Nvidia);
        assert_eq!(gpus[0].st, State::Ok);
        assert_eq!(gpus[0].src, UtilSource::NvidiaSmi);
        assert_eq!(gpus[0].util, Some(62.0));
        assert_eq!(gpus[0].drv.as_deref(), Some("nvidia 560.35.03"));

        // When nvidia-smi fails (None), the same card stays listed with same ID as unavailable.
        let unavailable = c.sample_at(2_000, None).unwrap();
        assert_eq!(unavailable.len(), 1);
        assert_eq!(unavailable[0].id, gpus[0].id);
        assert_eq!(unavailable[0].st, State::Unavailable);
        assert_eq!(unavailable[0].util, None);
    }

    #[test]
    fn late_or_reused_worker_result_is_not_reported() {
        let now = Instant::now();
        let mut slot = WorkerSlot {
            latest: Some(WorkerSample {
                at: now,
                taken: false,
                payload: WorkerPayload::Nvidia(HashMap::new()),
            }),
            ..WorkerSlot::default()
        };
        // Fresh, unused -> taken once.
        assert!(
            slot.take_fresh(now + Duration::from_secs(2), WORKER_FRESHNESS)
                .is_some()
        );
        // Reused -> None.
        assert!(
            slot.take_fresh(now + Duration::from_secs(3), WORKER_FRESHNESS)
                .is_none()
        );

        // Stale (> 8 s old) -> None even if unused.
        slot.latest = Some(WorkerSample {
            at: now,
            taken: false,
            payload: WorkerPayload::Nvidia(HashMap::new()),
        });
        assert!(
            slot.take_fresh(now + Duration::from_secs(9), WORKER_FRESHNESS)
                .is_none()
        );
    }

    #[test]
    fn suspended_card_is_asleep_without_spawning() {
        let dir = tempfile::tempdir().unwrap();
        let dev = dir.path().join("sys/class/drm/card0/device");
        fs::create_dir_all(dev.join("power")).unwrap();
        fs::write(
            dev.join("uevent"),
            "DRIVER=nvidia\nPCI_SLOT_NAME=0000:01:00.0\n",
        )
        .unwrap();
        fs::write(dev.join("vendor"), "0x10de\n").unwrap();
        fs::write(dev.join("device"), "0x2684\n").unwrap();
        fs::write(dev.join("power/runtime_status"), "suspended\n").unwrap();

        let mut c = linux::LinuxCollector::new(dir.path().to_path_buf());
        assert!(
            !c.has_active_nvidia(1_000),
            "must not spawn nvidia-smi when suspended"
        );
        let gpus = c.sample_at(1_000, None).unwrap();
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].st, State::Asleep);
        assert!(!gpus[0].has_numeric());
    }

    #[test]
    fn disabled_sends_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut sampler = Sampler::with_config(Config {
            disabled: true,
            linux_root: dir.path().to_path_buf(),
            nvidia_smi_override: None,
        });
        assert!(sampler.is_disabled());
        assert_eq!(sampler.next_wire_line(), None);
        assert_eq!(sampler.sample_blocking(), None);
    }

    proptest! {
        #[test]
        fn prop_parsers_never_panic_on_arbitrary_input(
            bytes in proptest::collection::vec(any::<u8>(), 0..512),
            text in proptest::collection::vec(any::<char>(), 0..256).prop_map(|v| v.into_iter().collect::<String>()),
        ) {
            let _ = Record::parse(&bytes);
            let _ = nvidia::parse(&text);
            let _ = nvidia::parse_reduced(&text);
            let _ = macos::parse(&text);
            let _ = windows::parse_engine_instance(&text);
            let _ = windows::parse_memory_instance(&text);
            let _ = linux::parse_devfreq_load(&text);
            let _ = linux::pci_ids::lookup_in(&text, "8086", "a7a8");
        }

        #[test]
        fn prop_collector_output_is_wire_valid(
            nv_text in proptest::collection::vec(any::<char>(), 0..200).prop_map(|v| v.into_iter().collect::<String>()),
            mac_text in proptest::collection::vec(any::<char>(), 0..200).prop_map(|v| v.into_iter().collect::<String>()),
        ) {
            let mut gpus: Vec<Gpu> = Vec::new();
            for r in nvidia::parse(&nv_text) {
                let mut g = Gpu {
                    id: gpu_id("pci", &format!("{}\010de:0001", r.pci_addr)),
                    model: r.name,
                    vendor: Vendor::Nvidia,
                    drv: r.driver_version.map(|v| format!("nvidia {v}")),
                    kind: gpu::GpuKind::Discrete,
                    mem: gpu::MemKind::Dedicated,
                    st: State::Unavailable,
                    src: if r.util.is_some() { UtilSource::NvidiaSmi } else { UtilSource::None },
                    util: r.util,
                    awake: None,
                    vram: r.vram,
                    shared: None,
                    temp: r.temp,
                    power: r.power,
                    clock: r.clock,
                };
                g.st = g.compute_state(false);
                gpus.push(g);
            }
            for r in macos::parse(&mac_text) {
                let mut g = Gpu {
                    id: gpu_id("apple", &format!("{}\0{}", r.model, r.index)),
                    model: r.model,
                    vendor: Vendor::Apple,
                    drv: r.driver,
                    kind: gpu::GpuKind::Integrated,
                    mem: gpu::MemKind::Shared,
                    st: State::Unavailable,
                    src: if r.util.is_some() { UtilSource::AppleAgx } else { UtilSource::None },
                    util: r.util,
                    awake: None,
                    vram: None,
                    shared: r.shared_bytes,
                    temp: None,
                    power: None,
                    clock: None,
                };
                g.st = g.compute_state(false);
                gpus.push(g);
            }
            let wire = gpu::encode(&Record { v: 1, g: gpus, more: None });
            prop_assert!(wire.len() <= MAX_PAYLOAD_BYTES);
            let parsed = Record::parse(wire.as_bytes()).expect("collector output must be wire-valid");
            for g in &parsed.g {
                prop_assert!(g.validate());
            }
        }

        #[test]
        fn prop_ids_are_stable_under_reorder_and_renumber(
            n1 in 0u8..16,
            n2 in 0u8..16,
        ) {
            prop_assume!(n1 != n2);
            let build = |c_a: u8, c_b: u8| {
                let dir = tempfile::tempdir().unwrap();
                for (card, slot, dev_id) in [(c_a, "0000:00:02.0", "0xa7a8"), (c_b, "0000:01:00.0", "0x2684")] {
                    let d = dir.path().join(format!("sys/class/drm/card{card}/device"));
                    fs::create_dir_all(&d).unwrap();
                    let drv = if dev_id == "0xa7a8" { "i915" } else { "nvidia" };
                    let ven = if dev_id == "0xa7a8" { "0x8086" } else { "0x10de" };
                    fs::write(d.join("uevent"), format!("DRIVER={drv}\nPCI_SLOT_NAME={slot}\n")).unwrap();
                    fs::write(d.join("vendor"), format!("{ven}\n")).unwrap();
                    fs::write(d.join("device"), format!("{dev_id}\n")).unwrap();
                }
                let mut c = linux::LinuxCollector::new(dir.path().to_path_buf());
                c.sample_at(1_000, None).unwrap().into_iter().map(|g| g.id).collect::<Vec<_>>()
            };
            let ids1 = build(n1, n2);
            let ids2 = build(n2, n1);
            prop_assert_eq!(ids1, ids2);
        }

        #[test]
        fn prop_awake_is_in_range_or_null(
            prev in any::<u64>(),
            curr in any::<u64>(),
            dt in any::<u64>(),
        ) {
            if let Some(v) = linux::compute_awake(prev, curr, dt) {
                prop_assert!(v.is_finite() && (0.0..=100.0).contains(&v));
            }
        }
    }
}
