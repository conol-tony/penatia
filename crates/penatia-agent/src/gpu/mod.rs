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
const WORKER_DROP_TIMEOUT: Duration = Duration::from_millis(300);
#[cfg(target_os = "windows")]
const PDH_BUDGET: Duration = Duration::from_millis(1_500);
const BACKOFF_INITIAL: Duration = Duration::from_secs(30);
const BACKOFF_MAX: Duration = Duration::from_secs(300);
const MISSING_BINARY_RETRY: Duration = Duration::from_secs(300);
#[cfg(target_os = "windows")]
const DXGI_INVENTORY_TTL: Duration = Duration::from_secs(60);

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
    Mac(macos::Scan),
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
    exited: bool,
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
        // Construct platform state INSIDE the worker thread so non-Send OS handles
        // (e.g. Windows PDH pointers) never cross thread boundaries.
        Self::start_with(move || {
            let mut state = PlatformWorkerState::new(config);
            move |want_nvidia| state.poll(want_nvidia)
        })
    }

    fn start_with<F, P>(make_provider: F) -> Self
    where
        F: FnOnce() -> P + Send + 'static,
        P: FnMut(bool) -> Option<WorkerPayload> + 'static,
    {
        let shared = Arc::new((Mutex::new(WorkerSlot::default()), Condvar::new()));
        let bg = Arc::clone(&shared);
        let thread = match thread::Builder::new()
            .name("penatia-gpu-worker".into())
            .spawn(move || worker_loop(bg, make_provider))
        {
            Ok(h) => Some(h),
            Err(e) => {
                eprintln!("gpu/worker: failed to start thread: {e}");
                let (lock, cvar) = &*shared;
                if let Ok(mut slot) = lock.lock() {
                    slot.exited = true;
                    cvar.notify_all();
                }
                None
            }
        };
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
        let mut exited = false;
        if let Ok(mut slot) = lock.lock() {
            slot.stop = true;
            cvar.notify_all();
            let deadline = Instant::now() + WORKER_DROP_TIMEOUT;
            while !slot.exited {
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
            exited = slot.exited;
        }
        if exited && let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        // If the worker is stuck inside a blocked OS call past WORKER_DROP_TIMEOUT,
        // detach the JoinHandle instead of stalling shutdown indefinitely.
    }
}

struct ExitSignal(Arc<(Mutex<WorkerSlot>, Condvar)>);

impl Drop for ExitSignal {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        if let Ok(mut slot) = lock.lock() {
            slot.exited = true;
            cvar.notify_all();
        }
    }
}

fn worker_loop<F, P>(shared: Arc<(Mutex<WorkerSlot>, Condvar)>, make_provider: F)
where
    F: FnOnce() -> P,
    P: FnMut(bool) -> Option<WorkerPayload>,
{
    // Declared BEFORE `provider` so Rust's reverse drop order destroys `provider`
    // (including any OS handle destructors) completely before signaling `exited`.
    let _exit_signal = ExitSignal(Arc::clone(&shared));
    let mut provider = make_provider();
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

        // Stamp collection start time so a slow or stalled provider cannot look fresh.
        let started_at = Instant::now();
        let payload = provider(want_nvidia);

        let (lock, cvar) = &*shared;
        let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
        let superseded = target != slot.trigger;
        let fresh_enough = Instant::now().saturating_duration_since(started_at) <= WORKER_FRESHNESS;
        if !slot.stop
            && !superseded
            && fresh_enough
            && let Some(p) = payload
        {
            slot.latest = Some(WorkerSample {
                at: started_at,
                taken: false,
                payload: p,
            });
        }
        slot.completed = target;
        cvar.notify_all();
    }
}

#[cfg(any(target_os = "windows", test))]
type PdhMaps = (HashMap<windows::Luid, f64>, HashMap<windows::Luid, u64>);

/// Dedicated single-flight PDH runner that keeps all non-`Send` PDH handles on
/// its own thread, bounds both open and collect by a hard deadline, and never
/// spawns unbounded threads or blocks NVIDIA sampling when PDH stalls.
#[cfg(any(target_os = "windows", test))]
struct BoundedPdh {
    req_tx: std::sync::mpsc::SyncSender<()>,
    res_rx: std::sync::mpsc::Receiver<Result<PdhMaps, &'static str>>,
    in_flight: bool,
}

#[cfg(any(target_os = "windows", test))]
impl BoundedPdh {
    fn start_with<F, P>(make_backend: F) -> Option<Self>
    where
        F: FnOnce() -> P + Send + 'static,
        P: FnMut() -> Result<PdhMaps, &'static str> + 'static,
    {
        let (req_tx, req_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (res_tx, res_rx) = std::sync::mpsc::sync_channel::<Result<PdhMaps, &'static str>>(1);
        thread::Builder::new()
            .name("penatia-pdh-worker".into())
            .spawn(move || {
                let mut backend = make_backend();
                while req_rx.recv().is_ok() {
                    let res = backend();
                    if res_tx.send(res).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Self {
            req_tx,
            res_rx,
            in_flight: false,
        })
    }

    #[cfg(target_os = "windows")]
    fn start_windows() -> Option<Self> {
        Self::start_with(|| {
            let mut session: Option<windows::ffi::PdhSession> = None;
            move || {
                if session.is_none() {
                    session = windows::ffi::PdhSession::open();
                    if session.is_none() {
                        return Err("PDH session open failed");
                    }
                }
                match session.as_mut().expect("opened").collect() {
                    Ok(maps) => Ok(maps),
                    Err(_) => {
                        session = None;
                        Err("PDH collect failed")
                    }
                }
            }
        })
    }

    fn poll_bounded(&mut self, timeout: Duration) -> Result<PdhMaps, &'static str> {
        // If an earlier open/collect timed out, check non-blockingly whether it
        // finished before issuing a new single-flight request.
        if self.in_flight {
            match self.res_rx.try_recv() {
                Ok(_) => self.in_flight = false,
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    return Err("PDH call still in progress");
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.in_flight = false;
                    return Err("PDH helper exited");
                }
            }
        }
        if self.req_tx.try_send(()).is_err() {
            return Err("PDH helper busy");
        }
        self.in_flight = true;
        match self.res_rx.recv_timeout(timeout) {
            Ok(res) => {
                self.in_flight = false;
                res
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err("PDH timed out"),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                self.in_flight = false;
                Err("PDH helper exited")
            }
        }
    }
}

struct PlatformWorkerState {
    config: Config,
    nv_client: nvidia::Client,
    nv_backoff: Backoff,
    #[cfg(target_os = "macos")]
    mac_backoff: Backoff,
    #[cfg(target_os = "windows")]
    pdh: Option<BoundedPdh>,
    #[cfg(target_os = "windows")]
    pdh_backoff: Backoff,
}

impl PlatformWorkerState {
    fn new(config: Config) -> Self {
        Self {
            config,
            nv_client: nvidia::Client::default(),
            nv_backoff: Backoff::new(),
            #[cfg(target_os = "macos")]
            mac_backoff: Backoff::new(),
            #[cfg(target_os = "windows")]
            pdh: BoundedPdh::start_windows(),
            #[cfg(target_os = "windows")]
            pdh_backoff: Backoff::new(),
        }
    }

    fn poll(&mut self, want_nvidia: bool) -> Option<WorkerPayload> {
        let now = Instant::now();
        #[cfg(target_os = "macos")]
        {
            let _ = (
                want_nvidia,
                &self.config,
                &mut self.nv_client,
                &mut self.nv_backoff,
            );
            if self.mac_backoff.allowed(now) {
                match macos::sample_ioreg() {
                    Ok(readings) => {
                        self.mac_backoff.record_ok();
                        Some(WorkerPayload::Mac(readings))
                    }
                    Err(crate::run::RunError::NotFound) => {
                        self.mac_backoff.record_missing("macos", now);
                        None
                    }
                    Err(crate::run::RunError::Timeout) => {
                        self.mac_backoff
                            .record_failure("macos", "ioreg timed out", now);
                        None
                    }
                    Err(crate::run::RunError::Io(_)) => {
                        self.mac_backoff
                            .record_failure("macos", "ioreg failed", now);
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
            let mut nv_ok = false;
            if want_nvidia && self.nv_backoff.allowed(now) {
                if let Some(bin) = nvidia::find_binary(self.config.nvidia_smi_override.as_deref()) {
                    match self.nv_client.query(&bin) {
                        Ok(rows) => {
                            self.nv_backoff.record_ok();
                            nv_ok = true;
                            for r in rows {
                                nv_map.insert(r.pci_addr.clone(), r);
                            }
                        }
                        Err(nvidia::QueryError::MissingBinary) => {
                            self.nv_backoff.record_missing("nvidia", now);
                        }
                        Err(nvidia::QueryError::Timeout) => {
                            self.nv_backoff
                                .record_failure("nvidia", "nvidia-smi timed out", now);
                        }
                        Err(nvidia::QueryError::Failed) => {
                            self.nv_backoff
                                .record_failure("nvidia", "nvidia-smi failed", now);
                        }
                    }
                } else {
                    self.nv_backoff.record_missing("nvidia", now);
                }
            }
            let mut pdh_util = HashMap::new();
            let mut pdh_mem = HashMap::new();
            let mut pdh_ok = false;
            if self.pdh_backoff.allowed(now) {
                if self.pdh.is_none() {
                    self.pdh = BoundedPdh::start_windows();
                }
                match self.pdh.as_mut() {
                    Some(pdh) => match pdh.poll_bounded(PDH_BUDGET) {
                        Ok((u, m)) => {
                            self.pdh_backoff.record_ok();
                            pdh_util = u;
                            pdh_mem = m;
                            pdh_ok = true;
                        }
                        Err(reason) => {
                            self.pdh_backoff
                                .record_failure("pdh", reason, Instant::now());
                        }
                    },
                    None => {
                        self.pdh_backoff.record_failure(
                            "pdh",
                            "PDH helper failed to start",
                            Instant::now(),
                        );
                    }
                }
            }
            if nv_ok || pdh_ok {
                Some(WorkerPayload::Windows {
                    nvidia: nv_map,
                    pdh_util,
                    pdh_mem,
                })
            } else {
                None
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            if want_nvidia && self.nv_backoff.allowed(now) {
                if let Some(bin) = nvidia::find_binary(self.config.nvidia_smi_override.as_deref()) {
                    match self.nv_client.query(&bin) {
                        Ok(rows) => {
                            self.nv_backoff.record_ok();
                            let map = rows.into_iter().map(|r| (r.pci_addr.clone(), r)).collect();
                            Some(WorkerPayload::Nvidia(map))
                        }
                        Err(nvidia::QueryError::MissingBinary) => {
                            self.nv_backoff.record_missing("nvidia", now);
                            None
                        }
                        Err(nvidia::QueryError::Timeout) => {
                            self.nv_backoff
                                .record_failure("nvidia", "nvidia-smi timed out", now);
                            None
                        }
                        Err(nvidia::QueryError::Failed) => {
                            self.nv_backoff
                                .record_failure("nvidia", "nvidia-smi failed", now);
                            None
                        }
                    }
                } else {
                    self.nv_backoff.record_missing("nvidia", now);
                    None
                }
            } else {
                None
            }
        }
    }
}

/// Known macOS GPU entry retained across transient partial/failed scans.
#[cfg(any(target_os = "macos", test))]
pub type KnownMacGpu = (usize, String, String, Option<String>);

/// Map macOS `ioreg` scan results into wire `Gpu` structs, distinguishing:
/// - no successful scan yet (`Err`),
/// - confirmed empty scan (`Ok(vec![])`),
/// - partial scan where a previously reporting service node is still visible in
///   `ioreg` but temporarily lost `"PerformanceStatistics"` (retained as `Unavailable`
///   without retiring its identity or adding unrelated non-stats services).
#[cfg(any(target_os = "macos", test))]
pub fn resolve_mac_readings(
    known_mac: &mut Option<Vec<KnownMacGpu>>,
    fresh: Option<&macos::Scan>,
) -> Result<Vec<Gpu>, String> {
    use penatia_plugin_host_monitor::gpu::{GpuKind, MemKind, State, UtilSource, Vendor};
    match fresh {
        Some(scan) => {
            let prev = known_mac.take().unwrap_or_default();
            let mut next_known: Vec<KnownMacGpu> = Vec::new();
            let mut out: Vec<Gpu> = Vec::new();

            for r in &scan.readings {
                let id = gpu_id("apple", &format!("{}\0{}", r.model, r.index));
                next_known.push((r.index, id.clone(), r.model.clone(), r.driver.clone()));
                let mut g = Gpu {
                    id,
                    model: r.model.clone(),
                    vendor: Vendor::Apple,
                    drv: r.driver.clone(),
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
                out.push(g);
            }

            // Preserve any previously known service that is still visible in ioreg
            // even if its PerformanceStatistics dictionary temporarily disappeared.
            for (idx, id, model, drv) in prev {
                if !next_known.iter().any(|(i, _, _, _)| *i == idx)
                    && scan.visible_ordinals.contains(&idx)
                {
                    next_known.push((idx, id.clone(), model.clone(), drv.clone()));
                    out.push(Gpu {
                        id,
                        model,
                        vendor: Vendor::Apple,
                        drv,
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
                    });
                }
            }

            next_known.sort_by_key(|(idx, _, _, _)| *idx);
            out.sort_by(|a, b| a.id.cmp(&b.id));
            *known_mac = Some(next_known);
            Ok(out)
        }
        None => match known_mac {
            Some(known) => Ok(known
                .iter()
                .map(|(_, id, model, drv)| Gpu {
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
            None => Err("awaiting initial ioreg scan".into()),
        },
    }
}

pub struct Sampler {
    config: Config,
    started: Instant,
    worker: Option<Worker>,
    #[cfg(target_os = "linux")]
    linux: linux::LinuxCollector,
    #[cfg(target_os = "macos")]
    known_mac: Option<Vec<KnownMacGpu>>,
    #[cfg(target_os = "windows")]
    win_inventory: Option<(Instant, Vec<windows::DxgiAdapter>)>,
    #[cfg(target_os = "windows")]
    win_pci_cache: HashMap<String, windows::CachedPciLink>,
    sent_empty: bool,
    last_had_gpus: bool,
    last_enum_err: Option<String>,
}

impl Sampler {
    pub fn new() -> Self {
        Self::with_config(Config::from_env())
    }

    pub fn with_config(config: Config) -> Self {
        let worker = (!config.disabled).then(|| {
            let w = Worker::start(config.clone());
            // Kick off the initial async collection immediately on command-backed platforms
            // so the first tick has a chance to observe fresh results without waiting.
            if cfg!(any(target_os = "macos", target_os = "windows")) {
                w.request(cfg!(target_os = "windows"));
            }
            w
        });
        #[cfg(target_os = "linux")]
        let linux = linux::LinuxCollector::new(config.linux_root.clone());
        Self {
            config,
            started: Instant::now(),
            worker,
            #[cfg(target_os = "linux")]
            linux,
            #[cfg(target_os = "macos")]
            known_mac: None,
            #[cfg(target_os = "windows")]
            win_inventory: None,
            #[cfg(target_os = "windows")]
            win_pci_cache: HashMap::new(),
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
        let payload = self.worker.as_ref().and_then(Worker::take_fresh);
        let mut gpus = match self.collect_with_payload(&payload) {
            Ok(g) => g,
            Err(reason) => {
                eprintln!("gpu/enum: {reason}");
                return None;
            }
        };
        // Prime a 1-second RC6 baseline when an Intel i915/xe GPU is present so
        // `--sample-gpu` can report `awake` on its own without discarding any
        // NVIDIA/worker metrics captured for sibling adapters on a hybrid host.
        if gpus.iter().any(|g| {
            g.vendor == gpu::Vendor::Intel
                && g.awake.is_none()
                && matches!(g.drv.as_deref(), Some("i915" | "xe"))
        }) {
            thread::sleep(Duration::from_secs(1));
            if let Ok(second) = self.collect_with_payload(&payload) {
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
        let payload = self.worker.as_ref().and_then(Worker::take_fresh);
        let result = self.collect_with_payload(&payload);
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

    fn collect_with_payload(
        &mut self,
        payload: &Option<WorkerPayload>,
    ) -> Result<Vec<Gpu>, String> {
        #[cfg(target_os = "linux")]
        {
            let nv_map = match payload {
                Some(WorkerPayload::Nvidia(map)) => Some(map),
                _ => None,
            };
            let now_ms = self.now_ms();
            self.linux
                .sample_at(now_ms, nv_map)
                .map_err(|e| e.to_string())
        }
        #[cfg(target_os = "macos")]
        {
            let fresh = match payload {
                Some(WorkerPayload::Mac(scan)) => Some(scan),
                _ => None,
            };
            resolve_mac_readings(&mut self.known_mac, fresh)
        }
        #[cfg(target_os = "windows")]
        {
            let now = Instant::now();
            let expired = self
                .win_inventory
                .as_ref()
                .is_none_or(|(at, _)| now.saturating_duration_since(*at) >= DXGI_INVENTORY_TTL);
            if expired {
                match windows::ffi::enumerate_dxgi() {
                    Ok(adapters) => {
                        self.win_inventory = Some((now, adapters));
                    }
                    Err(err) => {
                        // Never report a DXGI enumeration error as an empty GPU set.
                        return Err(err);
                    }
                }
            }
            let adapters = &self.win_inventory.as_ref().expect("just populated").1;
            let (nv_map, pdh_util, pdh_mem) = match payload {
                Some(WorkerPayload::Windows {
                    nvidia,
                    pdh_util,
                    pdh_mem,
                }) => (nvidia, pdh_util, pdh_mem),
                _ => {
                    return Ok(windows::merge_windows_adapters_with_cache(
                        adapters,
                        &HashMap::new(),
                        &HashMap::new(),
                        &HashMap::new(),
                        &mut self.win_pci_cache,
                    ));
                }
            };
            Ok(windows::merge_windows_adapters_with_cache(
                adapters,
                nv_map,
                pdh_util,
                pdh_mem,
                &mut self.win_pci_cache,
            ))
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

    #[test]
    fn mac_provider_failure_never_reports_empty_scan() {
        let mut known = None;
        // Before first successful ioreg scan: must return Err, never Ok(vec![]).
        assert!(resolve_mac_readings(&mut known, None).is_err());

        // Successful scan populates known inventory and returns live reading.
        let m5_scan = macos::Scan {
            readings: vec![macos::Reading {
                index: 0,
                model: "Apple M5".into(),
                driver: Some("AGXAcceleratorG17G".into()),
                util: Some(47.0),
                shared_bytes: Some(2_021_539_840),
            }],
            visible_ordinals: vec![0],
        };
        let live = resolve_mac_readings(&mut known, Some(&m5_scan)).unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].st, State::Ok);
        assert_eq!(live[0].util, Some(47.0));

        // Subsequent failure keeps known GPU listed as unavailable with same ID.
        let degraded = resolve_mac_readings(&mut known, None).unwrap();
        assert_eq!(degraded.len(), 1);
        assert_eq!(degraded[0].id, live[0].id);
        assert_eq!(degraded[0].st, State::Unavailable);
        assert_eq!(degraded[0].util, None);

        // Confirmed empty scan yields Ok(vec![]).
        let mut empty_known = None;
        let empty_scan = macos::Scan {
            readings: vec![],
            visible_ordinals: vec![],
        };
        assert_eq!(
            resolve_mac_readings(&mut empty_known, Some(&empty_scan)).unwrap(),
            vec![]
        );

        // End-to-end good -> malformed -> missing-stats -> good through parse_checked boundary.
        let good_raw = "+-o AGXAcceleratorG17G  <class AGXAcceleratorG17G, id 0x1, registered>\n  {\n    \"model\" = \"Apple M5\"\n    \"PerformanceStatistics\" = {\"Device Utilization %\"=47,\"In use system memory\"=2021539840}\n  }\n";
        let malformed_raw = "ioreg: unable to connect to IOKit\n";
        let missing_stats_raw = "+-o AGXAcceleratorG17G  <class AGXAcceleratorG17G, id 0x1, registered>\n  {\n    \"model\" = \"Apple M5\"\n  }\n";
        let mut known_seq = None;
        let step1 =
            resolve_mac_readings(&mut known_seq, macos::parse_checked(good_raw).ok().as_ref())
                .unwrap();
        assert_eq!(step1.len(), 1);
        assert_eq!(step1[0].st, State::Ok);
        let step2 = resolve_mac_readings(
            &mut known_seq,
            macos::parse_checked(malformed_raw).ok().as_ref(),
        )
        .unwrap();
        assert_eq!(step2.len(), 1);
        assert_eq!(step2[0].id, step1[0].id);
        assert_eq!(step2[0].st, State::Unavailable);
        let step3 = resolve_mac_readings(
            &mut known_seq,
            macos::parse_checked(missing_stats_raw).ok().as_ref(),
        )
        .unwrap();
        assert_eq!(step3.len(), 1);
        assert_eq!(step3[0].id, step1[0].id);
        assert_eq!(step3[0].st, State::Unavailable);
        let step4 =
            resolve_mac_readings(&mut known_seq, macos::parse_checked(good_raw).ok().as_ref())
                .unwrap();
        assert_eq!(step4.len(), 1);
        assert_eq!(step4[0].id, step1[0].id);
        assert_eq!(step4[0].st, State::Ok);

        // Complete -> partial -> complete across two services (+ one unrelated non-stats service):
        // losing PerformanceStatistics on ordinal 0 keeps ordinal 0 Unavailable (never retired),
        // and never adds the unrelated ordinal 2 service.
        let complete_two = format!(
            "{good_raw}{good_raw}+-o DummyService <class DummyAccel, id 0x3, registered>\n  {{\n    \"model\" = \"Dummy\"\n  }}\n"
        );
        let partial_two = format!(
            "{missing_stats_raw}{good_raw}+-o DummyService <class DummyAccel, id 0x3, registered>\n  {{\n    \"model\" = \"Dummy\"\n  }}\n"
        );
        let mut known_multi = None;
        let m1 = resolve_mac_readings(
            &mut known_multi,
            macos::parse_checked(&complete_two).ok().as_ref(),
        )
        .unwrap();
        assert_eq!(m1.len(), 2, "unrelated non-stats service must not be added");
        let id0 = gpu_id("apple", "Apple M5\x000");
        let id1 = gpu_id("apple", "Apple M5\x001");
        assert_eq!(m1.iter().find(|g| g.id == id0).unwrap().st, State::Ok);
        assert_eq!(m1.iter().find(|g| g.id == id1).unwrap().st, State::Ok);

        let m2 = resolve_mac_readings(
            &mut known_multi,
            macos::parse_checked(&partial_two).ok().as_ref(),
        )
        .unwrap();
        assert_eq!(
            m2.len(),
            2,
            "visible service missing stats must stay unavailable, not retire"
        );
        assert_eq!(
            m2.iter().find(|g| g.id == id0).unwrap().st,
            State::Unavailable
        );
        assert_eq!(m2.iter().find(|g| g.id == id1).unwrap().st, State::Ok);

        let m3 = resolve_mac_readings(
            &mut known_multi,
            macos::parse_checked(&complete_two).ok().as_ref(),
        )
        .unwrap();
        assert_eq!(m3.len(), 2);
        assert_eq!(m3.iter().find(|g| g.id == id0).unwrap().st, State::Ok);
        assert_eq!(m3.iter().find(|g| g.id == id1).unwrap().st, State::Ok);
    }

    #[test]
    fn worker_rejects_superseded_results_and_drops_within_bound() {
        use std::sync::mpsc;

        // 1. Superseded generation: worker blocks on request 1 while request 2 arrives;
        //    request 1's late result MUST NOT be stored as fresh.
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker = Worker::start_with(move || {
            move |_| {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                Some(WorkerPayload::Nvidia(HashMap::new()))
            }
        });
        let req1 = worker.request(true);
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let req2 = worker.request(true);
        assert_ne!(req1, req2);
        release_tx.send(()).unwrap();
        // Wait until request 1 completes (req2 will immediately start and block on release_rx).
        worker.wait_for(req1, Duration::from_secs(1));
        assert!(
            worker.take_fresh().is_none(),
            "superseded request 1 result must not be published"
        );
        // Drop while worker is blocked inside request 2: drop MUST return within ~WORKER_DROP_TIMEOUT!
        let drop_start = Instant::now();
        drop(worker);
        assert!(
            drop_start.elapsed() < Duration::from_millis(600),
            "Worker::drop hung on blocked provider: {:?}",
            drop_start.elapsed()
        );
        let _ = release_tx.send(());

        // 2. Slow destructor on provider state: Drop MUST still return within ~WORKER_DROP_TIMEOUT
        //    (ExitSignal must NOT fire before the provider finishes dropping).
        struct SlowDrop(Duration);
        impl Drop for SlowDrop {
            fn drop(&mut self) {
                thread::sleep(self.0);
            }
        }
        let slow_worker = Worker::start_with(|| {
            let guard = SlowDrop(Duration::from_millis(1_050));
            move |_| {
                let _ = &guard;
                Some(WorkerPayload::Nvidia(HashMap::new()))
            }
        });
        let t = slow_worker.request(true);
        slow_worker.wait_for(t, Duration::from_secs(1));
        assert!(slow_worker.take_fresh().is_some());
        let drop_start = Instant::now();
        drop(slow_worker);
        assert!(
            drop_start.elapsed() < Duration::from_millis(600),
            "Worker::drop waited on slow provider destructor: {:?}",
            drop_start.elapsed()
        );

        // 3. BoundedPdh: a blocked open/collect times out promptly at budget, rejects new
        //    work while in-flight without spawning another thread, and recovers once unblocked.
        let (pdh_unblock_tx, pdh_unblock_rx) = mpsc::channel();
        let mut pdh = BoundedPdh::start_with(move || {
            let mut first = true;
            move || {
                if first {
                    first = false;
                    let _ = pdh_unblock_rx.recv();
                }
                Ok((HashMap::from([((0, 1), 42.0)]), HashMap::new()))
            }
        })
        .unwrap();
        let t0 = Instant::now();
        assert!(pdh.poll_bounded(Duration::from_millis(80)).is_err());
        assert!(t0.elapsed() < Duration::from_millis(300));
        // Second call while still blocked returns immediately as busy.
        let t1 = Instant::now();
        assert!(pdh.poll_bounded(Duration::from_millis(80)).is_err());
        assert!(t1.elapsed() < Duration::from_millis(50));
        // Unblock and verify recovery on next poll.
        pdh_unblock_tx.send(()).unwrap();
        thread::sleep(Duration::from_millis(30));
        let (u, _) = pdh.poll_bounded(Duration::from_millis(200)).unwrap();
        assert_eq!(u.get(&(0, 1)), Some(&42.0));
    }

    #[cfg(all(target_os = "linux", unix))]
    #[test]
    fn hybrid_sample_blocking_preserves_nvidia_and_intel_awake() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        // Card 0: NVIDIA discrete card.
        let nv_dev = dir.path().join("sys/class/drm/card0/device");
        fs::create_dir_all(&nv_dev).unwrap();
        fs::write(
            nv_dev.join("uevent"),
            "DRIVER=nvidia\nPCI_SLOT_NAME=0000:01:00.0\n",
        )
        .unwrap();
        fs::write(nv_dev.join("vendor"), "0x10de\n").unwrap();
        fs::write(nv_dev.join("device"), "0x2684\n").unwrap();

        // Card 1: Intel i915 integrated GPU.
        let i915_dev = dir.path().join("sys/class/drm/card1/device");
        let i915_gt = dir.path().join("sys/class/drm/card1/gt/gt0");
        fs::create_dir_all(&i915_dev).unwrap();
        fs::create_dir_all(&i915_gt).unwrap();
        fs::write(
            i915_dev.join("uevent"),
            "DRIVER=i915\nPCI_SLOT_NAME=0000:00:02.0\n",
        )
        .unwrap();
        fs::write(i915_dev.join("vendor"), "0x8086\n").unwrap();
        fs::write(i915_dev.join("device"), "0xa7a8\n").unwrap();
        fs::write(i915_gt.join("rps_act_freq_mhz"), "0\n").unwrap();
        fs::write(i915_gt.join("rps_max_freq_mhz"), "1400\n").unwrap();
        fs::write(i915_gt.join("rc6_enable"), "1\n").unwrap();
        fs::write(i915_gt.join("rc6_residency_ms"), "100000\n").unwrap();

        // Fake nvidia-smi executable returning single RTX 4090 row.
        let fake_cli = dir.path().join("fake-nvidia-smi");
        fs::write(
            &fake_cli,
            "#!/bin/sh\nprintf '00000000:01:00.0, 0x268410DE, 560.35.03, 62, 8192, 24564, 68, 312.40, 450.00, 2520, 2850, NVIDIA GeForce RTX 4090\\n'\n",
        )
        .unwrap();
        fs::set_permissions(&fake_cli, fs::Permissions::from_mode(0o755)).unwrap();

        let mut sampler = Sampler::with_config(Config {
            disabled: false,
            linux_root: dir.path().to_path_buf(),
            nvidia_smi_override: Some(fake_cli),
        });
        let wire = sampler
            .sample_blocking()
            .expect("hybrid sample must succeed");
        let rec = Record::parse(wire.as_bytes()).expect("hybrid wire line must decode");
        assert_eq!(rec.g.len(), 2);
        let nv = rec.g.iter().find(|g| g.vendor == Vendor::Nvidia).unwrap();
        let intel = rec.g.iter().find(|g| g.vendor == Vendor::Intel).unwrap();
        assert_eq!(
            nv.st,
            State::Ok,
            "NVIDIA must NOT drop to unavailable after Intel RC6 sleep"
        );
        assert_eq!(nv.util, Some(62.0));
        assert!(nv.vram.is_some());
        assert!(intel.awake.is_some());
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
            util in prop_oneof![Just("[N/A]".to_owned()), (0u32..=120).prop_map(|n| n.to_string())],
            used_mib in 0u64..=40_000,
            total_mib in 0u64..=40_000,
            temp in prop_oneof![Just("N/A".to_owned()), (-60i32..=220).prop_map(|t| t.to_string())],
            p_draw in prop_oneof![Just("-".to_owned()), (0.0f64..=1200.0).prop_map(|v| format!("{v:.2}"))],
            p_limit in prop_oneof![
                Just("[Not Supported]".to_owned()),
                (0.001f64..=0.09).prop_map(|v| format!("{v:.3}")),
                (0.1f64..=1200.0).prop_map(|v| format!("{v:.2}")),
            ],
            mac_util in 0u32..=110,
            mac_mem in 0u64..=1_000_000_000_000u64,
            pdh_util in -5.0f64..=105.0,
        ) {
            let nv_csv = format!(
                "00000000:01:00.0, 0x268410DE, 560.35.03, {util}, {used_mib}, {total_mib}, {temp}, {p_draw}, {p_limit}, 2100, 2520, NVIDIA RTX, Test\n"
            );
            let nv_rows = nvidia::parse(&nv_csv);
            prop_assert_eq!(nv_rows.len(), 1);
            let nv_map: HashMap<_, _> = nv_rows.into_iter().map(|r| (r.pci_addr.clone(), r)).collect();

            // Production Windows merge covering BOTH nvidia-smi AND PDH-only (Intel + unmatched NVIDIA)
            // plus reduced/ambiguous multi-NVIDIA queries without misassignment.
            let nv_adapter = windows::DxgiAdapter {
                luid: (0, 0x1001),
                description: "NVIDIA RTX".into(),
                vendor_id: 0x10de,
                device_id: 0x2684,
                subsys_id: 0x1111,
                revision: 1,
                dedicated_video_memory: 24 * 1024 * 1024 * 1024,
                vendor: Vendor::Nvidia,
                kind: gpu::GpuKind::Discrete,
                mem: gpu::MemKind::Dedicated,
            };
            let intel_adapter = windows::DxgiAdapter {
                luid: (0, 0x2002),
                description: "Intel UHD Graphics".into(),
                vendor_id: 0x8086,
                device_id: 0xa7a8,
                subsys_id: 0x2222,
                revision: 1,
                dedicated_video_memory: 0,
                vendor: Vendor::Intel,
                kind: gpu::GpuKind::Integrated,
                mem: gpu::MemKind::Shared,
            };
            let mut agg = windows::PdhAggregator::new();
            let pdh_samples = [
                ("pid_1_luid_0x0_0x1001_phys_0_eng_0_engtype_3D", pdh_util),
                ("pid_2_luid_0x0_0x2002_phys_0_eng_0_engtype_3D", pdh_util),
            ];
            let _ = agg.collect_engine(&pdh_samples);
            let pdh_u = agg.collect_engine(&pdh_samples);
            let pdh_m = HashMap::from([((0, 0x1001), used_mib.saturating_mul(1024 * 1024))]);
            let mut gpus = windows::merge_windows_adapters(
                &[nv_adapter.clone(), intel_adapter.clone()],
                &nv_map,
                &pdh_u,
                &pdh_m,
            );
            prop_assert_eq!(gpus.len(), 2);

            // Also verify PDH-only path (empty nv_map) is wire-valid and never shadowed.
            let pdh_only = windows::merge_windows_adapters(
                &[nv_adapter, intel_adapter],
                &HashMap::new(),
                &pdh_u,
                &pdh_m,
            );
            let pdh_wire = gpu::encode(&Record { v: 1, g: pdh_only, more: None });
            prop_assert!(pdh_wire.len() <= MAX_PAYLOAD_BYTES);
            let pdh_parsed = Record::parse(pdh_wire.as_bytes()).expect("PDH-only output must be wire-valid");
            prop_assert_eq!(pdh_parsed.g.len(), 2);

            // Production Linux Mali devfreq + Intel i915 RC6 path.
            let mali_dir = tempfile::tempdir().unwrap();
            let devfreq = mali_dir.path().join("sys/class/devfreq/fde60000.gpu");
            fs::create_dir_all(devfreq.join("device/of_node")).unwrap();
            fs::write(devfreq.join("device/of_node/compatible"), "arm,mali-bifrost\0").unwrap();
            fs::write(devfreq.join("device/gpuinfo"), "Mali-G52 2 cores\n").unwrap();
            fs::write(devfreq.join("load"), format!("{}@800000000Hz\n", mac_util)).unwrap();
            fs::write(devfreq.join("max_freq"), "800000000\n").unwrap();
            let mut lc = linux::LinuxCollector::new(mali_dir.path().to_path_buf());
            let linux_gpus = lc.sample_at(1_000, None).unwrap();
            prop_assert_eq!(linux_gpus.len(), 1);
            gpus.extend(linux_gpus);

            // Production macOS parser + resolve_mac_readings path.
            let mac_raw = format!(
                "+-o AGXAcceleratorG17G  <class AGXAcceleratorG17G, id 0x1, registered>\n  {{\n    \"model\" = \"Apple M5\"\n    \"PerformanceStatistics\" = {{\"Device Utilization %\"={mac_util},\"In use system memory\"={mac_mem}}}\n  }}\n"
            );
            let mac_scan = macos::parse_checked(&mac_raw).unwrap();
            prop_assert_eq!(mac_scan.readings.len(), 1);
            let mut known = None;
            let mac_gpus = resolve_mac_readings(&mut known, Some(&mac_scan)).unwrap();
            prop_assert_eq!(mac_gpus.len(), 1);
            gpus.extend(mac_gpus);

            let wire = gpu::encode(&Record { v: 1, g: gpus, more: None });
            prop_assert!(wire.len() <= MAX_PAYLOAD_BYTES);
            let parsed = Record::parse(wire.as_bytes()).expect("collector output must be wire-valid");
            prop_assert_eq!(parsed.g.len(), 4);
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
