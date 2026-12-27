//! GPU load and VRAM status monitoring wire contract and guest tracker (Penatia #13).
//!
//! Built both natively (shared by `penatia-agent` and unit/property tests) and
//! for `wasm32-unknown-unknown` (inside the host monitor plugin guest).

use serde::{Deserialize, Serialize};

/// Maximum UTF-8 payload bytes for a single signed P1 line (`penatia_wire::MAX_LINE - 66`).
pub const MAX_PAYLOAD_BYTES: usize = 958;
/// Maximum GPUs carried in one wire record.
pub const MAX_GPUS: usize = 4;
/// Maximum distinct GPU IDs a single guest instance will declare.
pub const MAX_KNOWN_IDS: usize = 32;
/// Maximum safe IEEE-754 integer (`2^53 - 1`), matching telemetry float precision.
pub const MAX_SAFE_INT: u64 = (1u64 << 53) - 1;

pub const MAX_MODEL_LEN: usize = 40;
pub const DEGRADED_MODEL_LEN: usize = 16;
pub const MAX_DRIVER_LEN: usize = 24;
pub const GPU_ID_LEN: usize = 12;

pub const SCAN_CAPABILITY: &str = "x.host.gpu-scan";
pub const GPU_CAP_PREFIX: &str = "x.host.gpu-";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpecType {
    Text,
    Number,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SuffixSpec {
    pub suffix: &'static str,
    pub value_type: SpecType,
    pub unit: Option<&'static str>,
    pub min: Option<f64>,
    pub max: Option<f64>,
}

/// One descriptor table driving declaration, publication, and clearing for each GPU.
pub const SUFFIXES: [SuffixSpec; 8] = [
    SuffixSpec {
        suffix: "info",
        value_type: SpecType::Text,
        unit: None,
        min: None,
        max: None,
    },
    SuffixSpec {
        suffix: "utilization",
        value_type: SpecType::Number,
        unit: Some("%"),
        min: Some(0.0),
        max: Some(100.0),
    },
    SuffixSpec {
        suffix: "awake",
        value_type: SpecType::Number,
        unit: Some("%"),
        min: Some(0.0),
        max: Some(100.0),
    },
    SuffixSpec {
        suffix: "vram-used",
        value_type: SpecType::Number,
        unit: Some("B"),
        min: Some(0.0),
        max: None,
    },
    SuffixSpec {
        suffix: "shared-used",
        value_type: SpecType::Number,
        unit: Some("B"),
        min: Some(0.0),
        max: None,
    },
    SuffixSpec {
        suffix: "temperature",
        value_type: SpecType::Number,
        unit: Some("°C"),
        min: Some(-50.0),
        max: Some(200.0),
    },
    SuffixSpec {
        suffix: "power",
        value_type: SpecType::Number,
        unit: Some("W"),
        min: Some(0.0),
        max: None,
    },
    SuffixSpec {
        suffix: "clock",
        value_type: SpecType::Number,
        unit: Some("MHz"),
        min: Some(0.0),
        max: None,
    },
];

pub fn capability_name(id: &str, suffix: &str) -> String {
    format!("{GPU_CAP_PREFIX}{id}-{suffix}")
}

/// Inverse of [`capability_name`] for the 8 per-GPU capabilities.
pub fn split_capability_name(name: &str) -> Option<(&str, &str)> {
    let rest = name.strip_prefix(GPU_CAP_PREFIX)?;
    if rest.len() <= GPU_ID_LEN + 1 || rest.as_bytes()[GPU_ID_LEN] != b'-' {
        return None;
    }
    let id = &rest[..GPU_ID_LEN];
    let suffix = &rest[GPU_ID_LEN + 1..];
    if !is_valid_id(id) || !SUFFIXES.iter().any(|s| s.suffix == suffix) {
        return None;
    }
    Some((id, suffix))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Vendor {
    Nvidia,
    Amd,
    Intel,
    Apple,
    Arm,
    Other,
}

impl Vendor {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Nvidia => "nvidia",
            Self::Amd => "amd",
            Self::Intel => "intel",
            Self::Apple => "apple",
            Self::Arm => "arm",
            Self::Other => "other",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuKind {
    Integrated,
    Discrete,
    Unknown,
}

impl GpuKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Integrated => "integrated",
            Self::Discrete => "discrete",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemKind {
    Dedicated,
    Shared,
    Unknown,
}

impl MemKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dedicated => "dedicated",
            Self::Shared => "shared",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Ok,
    Partial,
    Asleep,
    Unavailable,
}

impl State {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Partial => "partial",
            Self::Asleep => "asleep",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UtilSource {
    #[serde(rename = "nvidia-smi")]
    NvidiaSmi,
    #[serde(rename = "amdgpu")]
    Amdgpu,
    #[serde(rename = "mali-devfreq")]
    MaliDevfreq,
    #[serde(rename = "tegra-sysfs")]
    TegraSysfs,
    #[serde(rename = "apple-agx")]
    AppleAgx,
    #[serde(rename = "pdh-engine")]
    PdhEngine,
    #[serde(rename = "none")]
    None,
}

impl UtilSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NvidiaSmi => "nvidia-smi",
            Self::Amdgpu => "amdgpu",
            Self::MaliDevfreq => "mali-devfreq",
            Self::TegraSysfs => "tegra-sysfs",
            Self::AppleAgx => "apple-agx",
            Self::PdhEngine => "pdh-engine",
            Self::None => "none",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Gpu {
    pub id: String,
    pub model: String,
    pub vendor: Vendor,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drv: Option<String>,
    pub kind: GpuKind,
    pub mem: MemKind,
    pub st: State,
    pub src: UtilSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub util: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub awake: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vram: Option<[u64; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temp: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub power: Option<[Option<f64>; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clock: Option<[Option<f64>; 2]>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub v: u8,
    pub g: Vec<Gpu>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub more: Option<u8>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    gpu: Record,
}

#[derive(Serialize)]
struct ScanInfo {
    v: u8,
    n: usize,
    more: u8,
}

#[derive(Serialize)]
struct GpuInfo<'a> {
    v: u8,
    model: &'a str,
    vendor: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    driver: Option<&'a str>,
    kind: &'static str,
    mem: &'static str,
    state: &'static str,
    src: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    vram_total: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    power_limit: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    clock_max: Option<f64>,
}

/// True when the top-level JSON object carries a `gpu` key. Such lines never
/// reach the host report parser, whether valid or invalid.
pub fn envelope(bytes: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|v| v.as_object().map(|o| o.contains_key("gpu")))
        .unwrap_or(false)
}

pub fn is_valid_id(id: &str) -> bool {
    id.len() == GPU_ID_LEN && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn is_valid_wire_string(s: &str, max_len: usize) -> bool {
    !s.is_empty()
        && s.len() <= max_len
        && s.bytes()
            .all(|b| (0x20..=0x7e).contains(&b) && b != b'"' && b != b'\\')
}

/// Replace non-printable ASCII, `"`, and `\` with `?`, trim whitespace, and cap byte length.
pub fn sanitize_wire_string(raw: &str, max_len: usize) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            let u = c as u32;
            if (0x20..=0x7e).contains(&u) && c != '"' && c != '\\' {
                c
            } else {
                '?'
            }
        })
        .take(max_len)
        .collect();
    cleaned.trim().to_owned()
}

pub fn round1(v: f64) -> f64 {
    let r = (v * 10.0).round() / 10.0;
    if r == 0.0 { 0.0 } else { r }
}

impl Gpu {
    pub fn has_numeric(&self) -> bool {
        self.util.is_some()
            || self.awake.is_some()
            || self.vram.is_some()
            || self.shared.is_some()
            || self.temp.is_some()
            || self.power.is_some()
            || self.clock.is_some()
    }

    /// Recompute `ok` vs `partial` for an active GPU (caller handles `asleep` / `unavailable`).
    pub fn recomputed_active_state(&self) -> State {
        let has_load = self.util.is_some();
        let has_required_vram = self.mem != MemKind::Dedicated || self.vram.is_some();
        if has_load && has_required_vram {
            State::Ok
        } else {
            State::Partial
        }
    }

    /// Recompute the proper wire state given the current measurements and sleeping/unavailable hint.
    pub fn compute_state(&self, asleep: bool) -> State {
        if asleep {
            return State::Asleep;
        }
        if !self.has_numeric() {
            return State::Unavailable;
        }
        self.recomputed_active_state()
    }

    pub fn validate(&self) -> bool {
        if !is_valid_id(&self.id) || !is_valid_wire_string(&self.model, MAX_MODEL_LEN) {
            return false;
        }
        if let Some(drv) = &self.drv
            && !is_valid_wire_string(drv, MAX_DRIVER_LEN)
        {
            return false;
        }
        if let Some(u) = self.util {
            if !u.is_finite() || !(0.0..=100.0).contains(&u) {
                return false;
            }
            if self.src == UtilSource::None {
                return false;
            }
        } else if self.src != UtilSource::None {
            return false;
        }
        if let Some(a) = self.awake
            && (!a.is_finite() || !(0.0..=100.0).contains(&a))
        {
            return false;
        }
        if let Some([used, total]) = self.vram
            && (self.mem != MemKind::Dedicated
                || total == 0
                || total > MAX_SAFE_INT
                || used > total)
        {
            return false;
        }
        if let Some(shared) = self.shared
            && shared > MAX_SAFE_INT
        {
            return false;
        }
        if let Some(t) = self.temp
            && (!t.is_finite() || !(-50.0..=200.0).contains(&t))
        {
            return false;
        }
        if let Some([draw, limit]) = self.power {
            if draw.is_none() && limit.is_none() {
                return false;
            }
            if let Some(d) = draw
                && (!d.is_finite() || !(0.0..=100_000.0).contains(&d))
            {
                return false;
            }
            if let Some(l) = limit
                && (!l.is_finite() || l <= 0.0 || l > 100_000.0)
            {
                return false;
            }
        }
        if let Some([actual, max]) = self.clock {
            if actual.is_none() && max.is_none() {
                return false;
            }
            if let Some(a) = actual
                && (!a.is_finite() || !(0.0..=100_000.0).contains(&a))
            {
                return false;
            }
            if let Some(m) = max
                && (!m.is_finite() || !(0.0..=100_000.0).contains(&m))
            {
                return false;
            }
        }
        match self.st {
            State::Asleep | State::Unavailable => !self.has_numeric(),
            State::Ok | State::Partial => {
                self.has_numeric() && self.st == self.recomputed_active_state()
            }
        }
    }

    fn normalize(&mut self) {
        let model = sanitize_wire_string(&self.model, MAX_MODEL_LEN);
        self.model = if model.is_empty() {
            "GPU".to_owned()
        } else {
            model
        };
        self.drv = self
            .drv
            .as_deref()
            .map(|d| sanitize_wire_string(d, MAX_DRIVER_LEN))
            .filter(|d| !d.is_empty());

        self.util = self
            .util
            .filter(|v| v.is_finite() && (0.0..=100.0).contains(v))
            .map(round1);
        if self.util.is_none() {
            self.src = UtilSource::None;
        }
        self.awake = self
            .awake
            .filter(|v| v.is_finite() && (0.0..=100.0).contains(v))
            .map(round1);
        self.vram = self.vram.filter(|[used, total]| {
            self.mem == MemKind::Dedicated && *total > 0 && *total <= MAX_SAFE_INT && used <= total
        });
        self.shared = self.shared.filter(|s| *s <= MAX_SAFE_INT);
        self.temp = self
            .temp
            .filter(|v| v.is_finite() && (-50.0..=200.0).contains(v))
            .map(round1);
        self.power = self.power.and_then(|[draw, limit]| {
            let d = draw
                .filter(|v| v.is_finite() && (0.0..=100_000.0).contains(v))
                .map(round1);
            let l = limit
                .filter(|v| v.is_finite() && *v > 0.0 && *v <= 100_000.0)
                .map(round1);
            (d.is_some() || l.is_some()).then_some([d, l])
        });
        self.clock = self.clock.and_then(|[actual, max]| {
            let a = actual
                .filter(|v| v.is_finite() && (0.0..=100_000.0).contains(v))
                .map(round1);
            let m = max
                .filter(|v| v.is_finite() && (0.0..=100_000.0).contains(v))
                .map(round1);
            (a.is_some() || m.is_some()).then_some([a, m])
        });
        if matches!(self.st, State::Asleep | State::Unavailable) {
            self.util = None;
            self.src = UtilSource::None;
            self.awake = None;
            self.vram = None;
            self.shared = None;
            self.temp = None;
            self.power = None;
            self.clock = None;
        } else {
            self.st = self.compute_state(false);
        }
    }

    pub fn info_json(&self) -> String {
        let info = GpuInfo {
            v: 1,
            model: &self.model,
            vendor: self.vendor.as_str(),
            driver: self.drv.as_deref(),
            kind: self.kind.as_str(),
            mem: self.mem.as_str(),
            state: self.st.as_str(),
            src: self.src.as_str(),
            vram_total: self.vram.map(|[_, total]| total),
            power_limit: self.power.and_then(|[_, limit]| limit),
            clock_max: self.clock.and_then(|[_, max]| max),
        };
        serde_json::to_string(&info).expect("GpuInfo always serializes")
    }
}

impl Record {
    pub fn empty() -> Self {
        Self {
            v: 1,
            g: Vec::new(),
            more: None,
        }
    }

    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_PAYLOAD_BYTES {
            return None;
        }
        let env: Envelope = serde_json::from_slice(bytes).ok()?;
        let rec = env.gpu;
        if rec.v != 1 || rec.g.len() > MAX_GPUS {
            return None;
        }
        if let Some(m) = rec.more
            && m == 0
        {
            return None;
        }
        for i in 0..rec.g.len() {
            if !rec.g[i].validate() {
                return None;
            }
            if i > 0 && rec.g[i - 1].id >= rec.g[i].id {
                return None;
            }
        }
        Some(rec)
    }
}

/// Encode a GPU record into a compact JSON line strictly within [`MAX_PAYLOAD_BYTES`] (958 bytes).
///
/// Degrades deterministically in fixed order if needed:
/// 1. drop every `drv`,
/// 2. shorten every `model` to at most 16 bytes,
/// 3. drop trailing GPUs and add their count to `more`.
pub fn encode(record: &Record) -> String {
    let mut rec = Record {
        v: 1,
        g: record.g.clone(),
        more: record.more.filter(|m| *m > 0),
    };
    for gpu in &mut rec.g {
        gpu.normalize();
    }
    rec.g.sort_by(|a, b| a.id.cmp(&b.id));
    rec.g.dedup_by(|a, b| a.id == b.id);

    if rec.g.len() > MAX_GPUS {
        let dropped = rec.g.len() - MAX_GPUS;
        rec.g.truncate(MAX_GPUS);
        let more = rec
            .more
            .unwrap_or(0)
            .saturating_add(u8::try_from(dropped).unwrap_or(u8::MAX));
        rec.more = Some(more);
    }

    let serialize = |r: &Record| {
        serde_json::to_string(&Envelope { gpu: r.clone() }).expect("GPU envelope always serializes")
    };

    let line = serialize(&rec);
    if line.len() <= MAX_PAYLOAD_BYTES {
        return line;
    }

    // Step 1: drop every `drv`.
    for gpu in &mut rec.g {
        gpu.drv = None;
    }
    let line = serialize(&rec);
    if line.len() <= MAX_PAYLOAD_BYTES {
        return line;
    }

    // Step 2: shorten every `model` to at most 16 bytes.
    for gpu in &mut rec.g {
        let shortened = sanitize_wire_string(&gpu.model, DEGRADED_MODEL_LEN);
        gpu.model = if shortened.is_empty() {
            "GPU".to_owned()
        } else {
            shortened
        };
    }
    let line = serialize(&rec);
    if line.len() <= MAX_PAYLOAD_BYTES {
        return line;
    }

    // Step 3: drop trailing GPUs and add their count to `more`.
    while !rec.g.is_empty() {
        rec.g.pop();
        let more = rec.more.unwrap_or(0).saturating_add(1);
        rec.more = Some(more);
        let line = serialize(&rec);
        if line.len() <= MAX_PAYLOAD_BYTES {
            return line;
        }
    }

    serialize(&rec)
}

/// Pure, WIT-independent capability declaration produced by [`Tracker`].
#[derive(Clone, Debug, PartialEq)]
pub struct CapDecl {
    pub id: String,
    pub value_type: SpecType,
    pub unit: Option<&'static str>,
    pub min: Option<f64>,
    pub max: Option<f64>,
}

/// Pure, WIT-independent observation value produced by [`Tracker`].
#[derive(Clone, Debug, PartialEq)]
pub enum ObsValue {
    Null,
    Number(f64),
    Text(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TimerAction {
    #[default]
    None,
    Arm,
    Cancel,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrackerOutput {
    pub extend: Vec<CapDecl>,
    pub observations: Vec<(String, ObsValue)>,
    pub timer: TimerAction,
}

/// Pure GPU state tracker owned by the host monitor guest.
#[derive(Clone, Debug, Default)]
pub struct Tracker {
    known: Vec<(String, bool)>,
    host_live: bool,
    scan_set: bool,
}

impl Tracker {
    pub const fn new() -> Self {
        Self {
            known: Vec::new(),
            host_live: false,
            scan_set: false,
        }
    }

    pub fn host_live(&self) -> bool {
        self.host_live
    }

    pub fn on_open(&mut self) -> TimerAction {
        TimerAction::Arm
    }

    pub fn on_host_report(&mut self) {
        self.host_live = true;
    }

    /// Process a validated GPU record.
    pub fn on_record(&mut self, record: &Record) -> TrackerOutput {
        if !self.host_live {
            return TrackerOutput::default();
        }
        let mut out = TrackerOutput::default();

        if record.g.is_empty() {
            self.null_live_gpus(&mut out.observations);
            let scan = serde_json::to_string(&ScanInfo {
                v: 1,
                n: 0,
                more: record.more.unwrap_or(0),
            })
            .expect("ScanInfo always serializes");
            out.observations
                .push((SCAN_CAPABILITY.to_owned(), ObsValue::Text(scan)));
            self.scan_set = true;
            out.timer = TimerAction::Cancel;
            return out;
        }

        let mut accepted: Vec<&Gpu> = Vec::with_capacity(record.g.len());
        let mut overflow: u8 = 0;

        for gpu in &record.g {
            if self.known.iter().any(|(id, _)| id == &gpu.id) {
                accepted.push(gpu);
            } else if self.known.len() < MAX_KNOWN_IDS {
                self.known.push((gpu.id.clone(), false));
                for spec in SUFFIXES {
                    out.extend.push(CapDecl {
                        id: capability_name(&gpu.id, spec.suffix),
                        value_type: spec.value_type,
                        unit: spec.unit,
                        min: spec.min,
                        max: spec.max,
                    });
                }
                accepted.push(gpu);
            } else {
                overflow = overflow.saturating_add(1);
            }
        }

        let more = record.more.unwrap_or(0).saturating_add(overflow);
        let scan = serde_json::to_string(&ScanInfo {
            v: 1,
            n: accepted.len(),
            more,
        })
        .expect("ScanInfo always serializes");
        out.observations
            .push((SCAN_CAPABILITY.to_owned(), ObsValue::Text(scan)));
        self.scan_set = true;

        for gpu in &accepted {
            if let Some((_, live)) = self.known.iter_mut().find(|(id, _)| id == &gpu.id) {
                *live = true;
            }
            push_gpu_observations(gpu, &mut out.observations);
        }

        for (id, live) in &mut self.known {
            if *live && !accepted.iter().any(|g| g.id == *id) {
                *live = false;
                push_null_gpu(id, &mut out.observations);
            }
        }

        out.timer = TimerAction::Arm;
        out
    }

    /// Host went offline (serial closed or host watchdog expired).
    pub fn on_offline(&mut self) -> TrackerOutput {
        self.host_live = false;
        let mut out = TrackerOutput {
            timer: TimerAction::Cancel,
            ..TrackerOutput::default()
        };
        if self.scan_set || self.known.iter().any(|(_, live)| *live) {
            out.observations
                .push((SCAN_CAPABILITY.to_owned(), ObsValue::Null));
            self.null_live_gpus(&mut out.observations);
            self.scan_set = false;
        }
        out
    }

    /// GPU watchdog (timer 4) fired. Always clears `gpu-scan` so stale state
    /// from a previous guest instance is cleared even if no GPU record arrived.
    pub fn on_watchdog(&mut self) -> TrackerOutput {
        let mut out = TrackerOutput::default();
        out.observations
            .push((SCAN_CAPABILITY.to_owned(), ObsValue::Null));
        self.null_live_gpus(&mut out.observations);
        self.scan_set = false;
        out
    }

    fn null_live_gpus(&mut self, observations: &mut Vec<(String, ObsValue)>) {
        for (id, live) in &mut self.known {
            if *live {
                *live = false;
                push_null_gpu(id, observations);
            }
        }
    }
}

fn push_gpu_observations(gpu: &Gpu, out: &mut Vec<(String, ObsValue)>) {
    let opt_num = |v: Option<f64>| v.map_or(ObsValue::Null, ObsValue::Number);
    #[allow(clippy::cast_precision_loss)]
    let vram_used = gpu.vram.map(|[used, _]| used as f64);
    #[allow(clippy::cast_precision_loss)]
    let shared_used = gpu.shared.map(|s| s as f64);
    let power_draw = gpu.power.and_then(|[draw, _]| draw);
    let clock_actual = gpu.clock.and_then(|[actual, _]| actual);

    let values = [
        ObsValue::Text(gpu.info_json()),
        opt_num(gpu.util),
        opt_num(gpu.awake),
        opt_num(vram_used),
        opt_num(shared_used),
        opt_num(gpu.temp),
        opt_num(power_draw),
        opt_num(clock_actual),
    ];
    for (spec, value) in SUFFIXES.iter().zip(values) {
        out.push((capability_name(&gpu.id, spec.suffix), value));
    }
}

fn push_null_gpu(id: &str, out: &mut Vec<(String, ObsValue)>) {
    for spec in SUFFIXES {
        out.push((capability_name(id, spec.suffix), ObsValue::Null));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::{BTreeMap, BTreeSet};

    fn sample_gpu(id: &str) -> Gpu {
        Gpu {
            id: id.to_owned(),
            model: "NVIDIA GeForce RTX 4090".to_owned(),
            vendor: Vendor::Nvidia,
            drv: Some("nvidia 560.35.03".to_owned()),
            kind: GpuKind::Discrete,
            mem: MemKind::Dedicated,
            st: State::Ok,
            src: UtilSource::NvidiaSmi,
            util: Some(62.5),
            awake: None,
            vram: Some([8_589_934_592, 25_769_803_776]),
            shared: None,
            temp: Some(68.0),
            power: Some([Some(312.4), Some(450.0)]),
            clock: Some([Some(2520.0), Some(2850.0)]),
        }
    }

    fn worst_case_gpu(id: &str) -> Gpu {
        Gpu {
            id: id.to_owned(),
            model: "A".repeat(MAX_MODEL_LEN),
            vendor: Vendor::Nvidia,
            drv: Some("D".repeat(MAX_DRIVER_LEN)),
            kind: GpuKind::Integrated,
            mem: MemKind::Dedicated,
            st: State::Ok,
            src: UtilSource::MaliDevfreq,
            util: Some(99.9),
            awake: Some(99.9),
            vram: Some([MAX_SAFE_INT, MAX_SAFE_INT]),
            shared: Some(MAX_SAFE_INT),
            temp: Some(-49.9),
            power: Some([Some(99_999.9), Some(99_999.9)]),
            clock: Some([Some(99_999.9), Some(99_999.9)]),
        }
    }

    #[test]
    fn record_round_trips() {
        let rec = Record {
            v: 1,
            g: vec![
                Gpu {
                    id: "3f9c0a17b2e4".into(),
                    model: "Mali-G52".into(),
                    vendor: Vendor::Arm,
                    drv: Some("mali".into()),
                    kind: GpuKind::Integrated,
                    mem: MemKind::Shared,
                    st: State::Ok,
                    src: UtilSource::MaliDevfreq,
                    util: Some(12.0),
                    awake: None,
                    vram: None,
                    shared: None,
                    temp: Some(47.8),
                    power: None,
                    clock: Some([Some(200.0), Some(800.0)]),
                },
                Gpu {
                    id: "8d21e6f04c7a".into(),
                    model: "Intel UHD Graphics".into(),
                    vendor: Vendor::Intel,
                    drv: Some("i915".into()),
                    kind: GpuKind::Integrated,
                    mem: MemKind::Shared,
                    st: State::Partial,
                    src: UtilSource::None,
                    util: None,
                    awake: Some(3.5),
                    vram: None,
                    shared: None,
                    temp: None,
                    power: None,
                    clock: Some([Some(0.0), Some(1400.0)]),
                },
            ],
            more: None,
        };
        let wire = encode(&rec);
        assert!(wire.len() <= MAX_PAYLOAD_BYTES);
        assert!(envelope(wire.as_bytes()));
        assert_eq!(Record::parse(wire.as_bytes()), Some(rec));

        let empty = encode(&Record::empty());
        assert_eq!(empty, r#"{"gpu":{"v":1,"g":[]}}"#);
        assert_eq!(Record::parse(empty.as_bytes()), Some(Record::empty()));
    }

    #[test]
    fn four_realistic_gpus_fit_958_bytes() {
        // Measure exact encoded lengths for realistic GPUs (pinned here and in docs).
        let mali = Gpu {
            id: "3f9c0a17b2e4".into(),
            model: "Mali-G52".into(),
            vendor: Vendor::Arm,
            drv: Some("mali".into()),
            kind: GpuKind::Integrated,
            mem: MemKind::Shared,
            st: State::Ok,
            src: UtilSource::MaliDevfreq,
            util: Some(25.0),
            awake: None,
            vram: None,
            shared: None,
            temp: Some(47.8),
            power: None,
            clock: Some([Some(200.0), Some(800.0)]),
        };
        let mali_len = encode(&Record {
            v: 1,
            g: vec![mali],
            more: None,
        })
        .len();
        assert!(mali_len < 220, "mali_len={mali_len}");

        let one_nv_len = encode(&Record {
            v: 1,
            g: vec![sample_gpu("000000000001")],
            more: None,
        })
        .len();
        assert!(one_nv_len < 300, "one_nv_len={one_nv_len}");

        // Four realistic discrete GPUs fit within 958 bytes with all 4 GPUs preserved (more=None).
        let rec = Record {
            v: 1,
            g: vec![
                sample_gpu("000000000001"),
                sample_gpu("000000000002"),
                sample_gpu("000000000003"),
                sample_gpu("000000000004"),
            ],
            more: None,
        };
        let wire = encode(&rec);
        assert!(
            wire.len() <= MAX_PAYLOAD_BYTES,
            "four realistic GPUs took {} bytes: {wire}",
            wire.len()
        );
        let parsed = Record::parse(wire.as_bytes()).unwrap();
        assert_eq!(parsed.g.len(), 4);
        assert_eq!(parsed.more, None);

        // Two worst-case GPUs (40-byte model, 24-byte drv, all 7 metrics at max width) fit intact.
        let worst2 = Record {
            v: 1,
            g: vec![
                worst_case_gpu("000000000001"),
                worst_case_gpu("000000000002"),
            ],
            more: None,
        };
        let worst2_wire = encode(&worst2);
        assert!(worst2_wire.len() <= MAX_PAYLOAD_BYTES);
        let parsed2 = Record::parse(worst2_wire.as_bytes()).unwrap();
        assert_eq!(parsed2.g.len(), 2);
        assert!(parsed2.g.iter().all(|g| g.drv.is_some()));
        assert_eq!(parsed2.more, None);
    }

    #[test]
    fn encoder_degrades_in_documented_order() {
        // 1. Construct a 4-GPU record that exceeds 958 bytes only with `drv`, and fits once `drv` is dropped.
        let mut step1_gpus: Vec<Gpu> = (1..=4)
            .map(|i| {
                let mut g = sample_gpu(&format!("{i:012x}"));
                g.model = "NVIDIA RTX 4090 Card".into(); // 20 bytes (> 16)
                g.drv = Some("nvidia 560.35.03-extra!".into()); // 23 bytes
                g.power = None;
                g
            })
            .collect();
        let raw_len = serde_json::to_string(&Envelope {
            gpu: Record {
                v: 1,
                g: step1_gpus.clone(),
                more: None,
            },
        })
        .unwrap()
        .len();
        assert!(raw_len > MAX_PAYLOAD_BYTES, "raw_len={raw_len}");
        let wire1 = encode(&Record {
            v: 1,
            g: step1_gpus.clone(),
            more: None,
        });
        let p1 = Record::parse(wire1.as_bytes()).unwrap();
        assert_eq!(p1.g.len(), 4);
        assert!(p1.g.iter().all(|g| g.drv.is_none()), "drv dropped first");
        assert!(
            p1.g.iter().all(|g| g.model.len() == 20),
            "model kept full length when dropping drv was sufficient"
        );

        // 2. Make models 40 bytes so dropping drv is not enough,
        //    forcing model truncation to 16 bytes while keeping all 4 GPUs.
        for g in &mut step1_gpus {
            g.model = "M".repeat(MAX_MODEL_LEN);
            g.drv = Some("D".repeat(MAX_DRIVER_LEN));
        }
        let wire2 = encode(&Record {
            v: 1,
            g: step1_gpus,
            more: None,
        });
        let p2 = Record::parse(wire2.as_bytes()).unwrap();
        assert_eq!(p2.g.len(), 4);
        assert!(p2.g.iter().all(|g| g.drv.is_none()));
        assert!(
            p2.g.iter().all(|g| g.model.len() == DEGRADED_MODEL_LEN),
            "model shortened to 16 bytes"
        );
        assert_eq!(p2.more, None);

        // 3. Four worst-case GPUs cannot fit even after dropping drv and shortening models;
        //    trailing GPUs are dropped and counted in `more`.
        let worst4 = Record {
            v: 1,
            g: (1..=4)
                .map(|i| worst_case_gpu(&format!("{i:012x}")))
                .collect(),
            more: None,
        };
        let wire3 = encode(&worst4);
        assert!(wire3.len() <= MAX_PAYLOAD_BYTES);
        let p3 = Record::parse(wire3.as_bytes()).unwrap();
        assert!(p3.g.len() < 4 && p3.g.len() >= 2);
        assert_eq!(p3.more, Some((4 - p3.g.len()) as u8));
        assert_eq!(p3.g[0].id, "000000000001");
        assert_eq!(p3.g[1].id, "000000000002");
    }

    #[test]
    fn payload_of_958_passes_and_959_never_occurs() {
        // Construct a valid record whose encoded payload is literally 958 bytes.
        let mut r = Record {
            v: 1,
            g: (1..=4)
                .map(|i| {
                    let mut g = sample_gpu(&format!("{i:012x}"));
                    g.model = "M".into();
                    g.drv = Some("D".into());
                    g.power = None;
                    g
                })
                .collect(),
            more: None,
        };
        loop {
            let s = serde_json::to_string(&Envelope { gpu: r.clone() }).unwrap();
            if s.len() == MAX_PAYLOAD_BYTES {
                assert!(Record::parse(s.as_bytes()).is_some());
                assert_eq!(encode(&r).len(), MAX_PAYLOAD_BYTES);
                break;
            }
            if s.len() < MAX_PAYLOAD_BYTES {
                if let Some(g) = r.g.iter_mut().find(|g| g.model.len() < MAX_MODEL_LEN) {
                    g.model.push('X');
                } else if let Some(g) =
                    r.g.iter_mut()
                        .find(|g| g.drv.as_ref().is_some_and(|d| d.len() < MAX_DRIVER_LEN))
                {
                    g.drv.as_mut().unwrap().push('Y');
                } else {
                    panic!("could not reach 958 bytes, stuck at {}", s.len());
                }
            } else {
                panic!("overshot 958: {}", s.len());
            }
        }
        // Now grow by 1 byte to 959 -> raw parse rejects > 958, and encode degrades to <= 958.
        let mut over = r;
        if let Some(g) = over.g.iter_mut().find(|g| g.model.len() < MAX_MODEL_LEN) {
            g.model.push('Z');
        } else {
            over.g[0].drv.as_mut().unwrap().push('Z');
        }
        let raw_over = serde_json::to_string(&Envelope { gpu: over.clone() }).unwrap();
        assert_eq!(raw_over.len(), MAX_PAYLOAD_BYTES + 1);
        assert!(Record::parse(raw_over.as_bytes()).is_none());
        let encoded_over = encode(&over);
        assert!(encoded_over.len() <= MAX_PAYLOAD_BYTES);
        assert!(Record::parse(encoded_over.as_bytes()).is_some());
    }

    #[test]
    fn rejects_unknown_fields_versions_and_out_of_range_values() {
        let valid_line = encode(&Record {
            v: 1,
            g: vec![sample_gpu("000000000001")],
            more: None,
        });
        assert!(Record::parse(valid_line.as_bytes()).is_some());

        for bad in [
            // Unknown top-level key
            r#"{"gpu":{"v":1,"g":[]},"extra":1}"#,
            // Unknown record key
            r#"{"gpu":{"v":1,"g":[],"extra":1}}"#,
            // Wrong version
            r#"{"gpu":{"v":2,"g":[]}}"#,
            // more == 0
            r#"{"gpu":{"v":1,"g":[],"more":0}}"#,
            // Unknown GPU key
            r#"{"gpu":{"v":1,"g":[{"id":"000000000001","model":"G","vendor":"arm","kind":"integrated","mem":"shared","st":"unavailable","src":"none","extra":1}]}}"#,
            // Uppercase hex id
            r#"{"gpu":{"v":1,"g":[{"id":"00000000000A","model":"G","vendor":"arm","kind":"integrated","mem":"shared","st":"unavailable","src":"none"}]}}"#,
            // Short id
            r#"{"gpu":{"v":1,"g":[{"id":"00000000001","model":"G","vendor":"arm","kind":"integrated","mem":"shared","st":"unavailable","src":"none"}]}}"#,
            // Unsorted or duplicate ids
            r#"{"gpu":{"v":1,"g":[{"id":"000000000002","model":"G","vendor":"arm","kind":"integrated","mem":"shared","st":"unavailable","src":"none"},{"id":"000000000001","model":"G","vendor":"arm","kind":"integrated","mem":"shared","st":"unavailable","src":"none"}]}}"#,
            r#"{"gpu":{"v":1,"g":[{"id":"000000000001","model":"G","vendor":"arm","kind":"integrated","mem":"shared","st":"unavailable","src":"none"},{"id":"000000000001","model":"G","vendor":"arm","kind":"integrated","mem":"shared","st":"unavailable","src":"none"}]}}"#,
            // Out-of-range util / awake / temp / power / clock
            r#"{"gpu":{"v":1,"g":[{"id":"000000000001","model":"G","vendor":"arm","kind":"integrated","mem":"shared","st":"ok","src":"mali-devfreq","util":100.1}]}}"#,
            r#"{"gpu":{"v":1,"g":[{"id":"000000000001","model":"G","vendor":"intel","kind":"integrated","mem":"shared","st":"partial","src":"none","awake":-0.1}]}}"#,
            r#"{"gpu":{"v":1,"g":[{"id":"000000000001","model":"G","vendor":"arm","kind":"integrated","mem":"shared","st":"partial","src":"none","temp":200.1}]}}"#,
            r#"{"gpu":{"v":1,"g":[{"id":"000000000001","model":"G","vendor":"arm","kind":"integrated","mem":"shared","st":"partial","src":"none","temp":-50.1}]}}"#,
            r#"{"gpu":{"v":1,"g":[{"id":"000000000001","model":"G","vendor":"arm","kind":"integrated","mem":"shared","st":"partial","src":"none","power":[null,0]}]}}"#,
            r#"{"gpu":{"v":1,"g":[{"id":"000000000001","model":"G","vendor":"arm","kind":"integrated","mem":"shared","st":"partial","src":"none","power":[null,null]}]}}"#,
            r#"{"gpu":{"v":1,"g":[{"id":"000000000001","model":"G","vendor":"arm","kind":"integrated","mem":"shared","st":"partial","src":"none","clock":[null,null]}]}}"#,
            // Model with escaped quote or backslash
            r#"{"gpu":{"v":1,"g":[{"id":"000000000001","model":"G\"1","vendor":"arm","kind":"integrated","mem":"shared","st":"unavailable","src":"none"}]}}"#,
            r#"{"gpu":{"v":1,"g":[{"id":"000000000001","model":"G\\1","vendor":"arm","kind":"integrated","mem":"shared","st":"unavailable","src":"none"}]}}"#,
            // Non-none src with no util, or none src with util
            r#"{"gpu":{"v":1,"g":[{"id":"000000000001","model":"G","vendor":"arm","kind":"integrated","mem":"shared","st":"ok","src":"none","util":10}]}}"#,
            r#"{"gpu":{"v":1,"g":[{"id":"000000000001","model":"G","vendor":"arm","kind":"integrated","mem":"shared","st":"partial","src":"mali-devfreq","temp":40}]}}"#,
        ] {
            assert!(Record::parse(bad.as_bytes()).is_none(), "accepted: {bad}");
        }
    }

    #[test]
    fn asleep_and_unavailable_carry_no_numbers() {
        for st in ["asleep", "unavailable"] {
            let clean = format!(
                r#"{{"gpu":{{"v":1,"g":[{{"id":"000000000001","model":"G","vendor":"nvidia","kind":"discrete","mem":"dedicated","st":"{st}","src":"none"}}]}}}}"#
            );
            assert!(Record::parse(clean.as_bytes()).is_some(), "{st}");
            let with_temp = format!(
                r#"{{"gpu":{{"v":1,"g":[{{"id":"000000000001","model":"G","vendor":"nvidia","kind":"discrete","mem":"dedicated","st":"{st}","src":"none","temp":40}}]}}}}"#
            );
            assert!(Record::parse(with_temp.as_bytes()).is_none(), "{st}");
        }
    }

    #[test]
    fn state_is_recomputed_and_mismatch_rejected() {
        // Integrated with util -> must be ok, not partial.
        let wrong_partial = r#"{"gpu":{"v":1,"g":[{"id":"000000000001","model":"G","vendor":"arm","kind":"integrated","mem":"shared","st":"partial","src":"mali-devfreq","util":5}]}}"#;
        assert!(Record::parse(wrong_partial.as_bytes()).is_none());

        // Dedicated with util but no vram -> must be partial, not ok.
        let wrong_ok = r#"{"gpu":{"v":1,"g":[{"id":"000000000001","model":"G","vendor":"nvidia","kind":"discrete","mem":"dedicated","st":"ok","src":"nvidia-smi","util":5}]}}"#;
        assert!(Record::parse(wrong_ok.as_bytes()).is_none());
        let right_partial = wrong_ok.replace(r#""st":"ok""#, r#""st":"partial""#);
        assert!(Record::parse(right_partial.as_bytes()).is_some());

        // No util, only awake -> partial, not ok.
        let awake_ok = r#"{"gpu":{"v":1,"g":[{"id":"000000000001","model":"G","vendor":"intel","kind":"integrated","mem":"shared","st":"ok","src":"none","awake":5}]}}"#;
        assert!(Record::parse(awake_ok.as_bytes()).is_none());
    }

    #[test]
    fn vram_requires_dedicated_memory_and_used_within_total() {
        let shared_vram = r#"{"gpu":{"v":1,"g":[{"id":"000000000001","model":"G","vendor":"intel","kind":"integrated","mem":"shared","st":"partial","src":"none","vram":[10,100]}]}}"#;
        assert!(Record::parse(shared_vram.as_bytes()).is_none());

        let used_gt_total = r#"{"gpu":{"v":1,"g":[{"id":"000000000001","model":"G","vendor":"nvidia","kind":"discrete","mem":"dedicated","st":"partial","src":"none","vram":[101,100]}]}}"#;
        assert!(Record::parse(used_gt_total.as_bytes()).is_none());

        let zero_total = r#"{"gpu":{"v":1,"g":[{"id":"000000000001","model":"G","vendor":"nvidia","kind":"discrete","mem":"dedicated","st":"partial","src":"none","vram":[0,0]}]}}"#;
        assert!(Record::parse(zero_total.as_bytes()).is_none());

        let valid = r#"{"gpu":{"v":1,"g":[{"id":"000000000001","model":"G","vendor":"nvidia","kind":"discrete","mem":"dedicated","st":"partial","src":"none","vram":[100,100]}]}}"#;
        assert!(Record::parse(valid.as_bytes()).is_some());
    }

    #[test]
    fn tracker_declares_once_and_publishes_nulls_for_absent_metrics() {
        let mut tracker = Tracker::new();
        tracker.on_host_report();
        let rec = Record {
            v: 1,
            g: vec![Gpu {
                id: "3f9c0a17b2e4".into(),
                model: "Mali-G52".into(),
                vendor: Vendor::Arm,
                drv: Some("mali".into()),
                kind: GpuKind::Integrated,
                mem: MemKind::Shared,
                st: State::Ok,
                src: UtilSource::MaliDevfreq,
                util: Some(15.0),
                awake: None,
                vram: None,
                shared: None,
                temp: Some(47.8),
                power: None,
                clock: Some([Some(200.0), Some(800.0)]),
            }],
            more: None,
        };
        let first = tracker.on_record(&rec);
        assert_eq!(first.extend.len(), 8);
        assert_eq!(first.timer, TimerAction::Arm);
        let obs: BTreeMap<_, _> = first.observations.into_iter().collect();
        assert_eq!(
            obs[SCAN_CAPABILITY],
            ObsValue::Text(r#"{"v":1,"n":1,"more":0}"#.into())
        );
        assert_eq!(
            obs["x.host.gpu-3f9c0a17b2e4-utilization"],
            ObsValue::Number(15.0)
        );
        assert_eq!(obs["x.host.gpu-3f9c0a17b2e4-awake"], ObsValue::Null);
        assert_eq!(obs["x.host.gpu-3f9c0a17b2e4-vram-used"], ObsValue::Null);
        assert_eq!(obs["x.host.gpu-3f9c0a17b2e4-shared-used"], ObsValue::Null);
        assert_eq!(
            obs["x.host.gpu-3f9c0a17b2e4-temperature"],
            ObsValue::Number(47.8)
        );
        assert_eq!(obs["x.host.gpu-3f9c0a17b2e4-power"], ObsValue::Null);
        assert_eq!(
            obs["x.host.gpu-3f9c0a17b2e4-clock"],
            ObsValue::Number(200.0)
        );

        // Second record with same GPU must not re-declare.
        let second = tracker.on_record(&rec);
        assert!(second.extend.is_empty());
        assert_eq!(second.timer, TimerAction::Arm);
    }

    #[test]
    fn missing_gpu_is_nulled_and_resumes_its_series() {
        let mut tracker = Tracker::new();
        tracker.on_host_report();
        let a = sample_gpu("00000000000a");
        let b = sample_gpu("00000000000b");
        let out1 = tracker.on_record(&Record {
            v: 1,
            g: vec![a.clone(), b.clone()],
            more: None,
        });
        assert_eq!(out1.extend.len(), 16);

        // b disappears -> all 8 of b nulled.
        let out2 = tracker.on_record(&Record {
            v: 1,
            g: vec![a.clone()],
            more: None,
        });
        assert!(out2.extend.is_empty());
        let obs2: BTreeMap<_, _> = out2.observations.into_iter().collect();
        for spec in SUFFIXES {
            assert_eq!(
                obs2[&capability_name("00000000000b", spec.suffix)],
                ObsValue::Null
            );
        }

        // b returns -> not re-declared, values resume.
        let out3 = tracker.on_record(&Record {
            v: 1,
            g: vec![a, b],
            more: None,
        });
        assert!(out3.extend.is_empty());
        let obs3: BTreeMap<_, _> = out3.observations.into_iter().collect();
        assert_eq!(
            obs3["x.host.gpu-00000000000b-utilization"],
            ObsValue::Number(62.5)
        );
    }

    #[test]
    fn empty_record_clears_and_cancels_watchdog() {
        let mut tracker = Tracker::new();
        tracker.on_host_report();
        tracker.on_record(&Record {
            v: 1,
            g: vec![sample_gpu("000000000001")],
            more: None,
        });
        let cleared = tracker.on_record(&Record::empty());
        assert_eq!(cleared.timer, TimerAction::Cancel);
        let obs: BTreeMap<_, _> = cleared.observations.into_iter().collect();
        assert_eq!(
            obs[SCAN_CAPABILITY],
            ObsValue::Text(r#"{"v":1,"n":0,"more":0}"#.into())
        );
        for spec in SUFFIXES {
            assert_eq!(
                obs[&capability_name("000000000001", spec.suffix)],
                ObsValue::Null
            );
        }
    }

    #[test]
    fn offline_and_watchdog_clear_everything() {
        let mut tracker = Tracker::new();
        assert_eq!(tracker.on_open(), TimerAction::Arm);
        // Watchdog before any record still clears gpu-scan (for previous-instance leftovers).
        let w0 = tracker.on_watchdog();
        assert_eq!(
            w0.observations,
            vec![(SCAN_CAPABILITY.to_owned(), ObsValue::Null)]
        );
        // Offline before anything was set emits nothing.
        let off0 = tracker.on_offline();
        assert!(off0.observations.is_empty());
        assert_eq!(off0.timer, TimerAction::Cancel);

        tracker.on_host_report();
        tracker.on_record(&Record {
            v: 1,
            g: vec![sample_gpu("000000000001")],
            more: None,
        });
        let w1 = tracker.on_watchdog();
        assert_eq!(w1.observations.len(), 9);
        assert!(w1.observations.iter().all(|(_, v)| *v == ObsValue::Null));

        tracker.on_record(&Record {
            v: 1,
            g: vec![sample_gpu("000000000001")],
            more: None,
        });
        let off1 = tracker.on_offline();
        assert_eq!(off1.timer, TimerAction::Cancel);
        assert_eq!(off1.observations.len(), 9);
        assert!(off1.observations.iter().all(|(_, v)| *v == ObsValue::Null));
        // Second offline emits nothing.
        assert!(tracker.on_offline().observations.is_empty());
    }

    #[test]
    fn records_before_a_host_report_are_ignored() {
        let mut tracker = Tracker::new();
        let out = tracker.on_record(&Record {
            v: 1,
            g: vec![sample_gpu("000000000001")],
            more: None,
        });
        assert!(out.extend.is_empty());
        assert!(out.observations.is_empty());
        assert_eq!(out.timer, TimerAction::None);
    }

    #[test]
    fn known_ids_are_capped_at_32() {
        let mut tracker = Tracker::new();
        tracker.on_host_report();
        for i in 0..MAX_KNOWN_IDS {
            let out = tracker.on_record(&Record {
                v: 1,
                g: vec![sample_gpu(&format!("{i:012x}"))],
                more: None,
            });
            assert_eq!(out.extend.len(), 8);
        }
        // 33rd unique ID is dropped and counted in `more`.
        let out = tracker.on_record(&Record {
            v: 1,
            g: vec![sample_gpu("0000000000ff")],
            more: None,
        });
        assert!(out.extend.is_empty());
        let obs: BTreeMap<_, _> = out.observations.into_iter().collect();
        assert_eq!(
            obs[SCAN_CAPABILITY],
            ObsValue::Text(r#"{"v":1,"n":0,"more":1}"#.into())
        );
    }

    fn arb_id() -> impl Strategy<Value = String> {
        proptest::collection::vec(0u8..16, GPU_ID_LEN).prop_map(|nibbles| {
            nibbles
                .into_iter()
                .map(|n| char::from_digit(u32::from(n), 16).unwrap())
                .collect()
        })
    }

    fn arb_string(max: usize) -> impl Strategy<Value = String> {
        proptest::collection::vec(any::<char>(), 0..=max)
            .prop_map(|chars| chars.into_iter().collect())
    }

    fn arb_gpu() -> impl Strategy<Value = Gpu> {
        let meta = (
            arb_id(),
            arb_string(60),
            prop_oneof![
                Just(Vendor::Nvidia),
                Just(Vendor::Amd),
                Just(Vendor::Intel),
                Just(Vendor::Apple),
                Just(Vendor::Arm),
                Just(Vendor::Other),
            ],
            proptest::option::of(arb_string(40)),
            prop_oneof![
                Just(GpuKind::Integrated),
                Just(GpuKind::Discrete),
                Just(GpuKind::Unknown),
            ],
            prop_oneof![
                Just(MemKind::Dedicated),
                Just(MemKind::Shared),
                Just(MemKind::Unknown),
            ],
            prop_oneof![
                Just(State::Ok),
                Just(State::Partial),
                Just(State::Asleep),
                Just(State::Unavailable),
            ],
            prop_oneof![
                Just(UtilSource::NvidiaSmi),
                Just(UtilSource::Amdgpu),
                Just(UtilSource::MaliDevfreq),
                Just(UtilSource::TegraSysfs),
                Just(UtilSource::AppleAgx),
                Just(UtilSource::PdhEngine),
            ],
        );
        let nums = (
            proptest::option::of(0.0f64..=100.0),
            proptest::option::of(0.0f64..=100.0),
            proptest::option::of((1u64..=MAX_SAFE_INT).prop_flat_map(|t| (0u64..=t, Just(t)))),
            proptest::option::of(0u64..=MAX_SAFE_INT),
            proptest::option::of(-50.0f64..=200.0),
            proptest::option::of((
                proptest::option::of(0.0f64..=100_000.0),
                proptest::option::of(0.1f64..=100_000.0),
            )),
            proptest::option::of((
                proptest::option::of(0.0f64..=100_000.0),
                proptest::option::of(0.0f64..=100_000.0),
            )),
        );
        (meta, nums).prop_map(
            |(
                (id, model, vendor, drv, kind, mem, st, src_if_util),
                (util, awake, vram, shared, temp, power, clock),
            )| {
                Gpu {
                    id,
                    model,
                    vendor,
                    drv,
                    kind,
                    mem,
                    st,
                    src: if util.is_some() {
                        src_if_util
                    } else {
                        UtilSource::None
                    },
                    util,
                    awake,
                    vram: vram.map(|(u, t)| [u, t]),
                    shared,
                    temp,
                    power: power.map(|(d, l)| [d, l]),
                    clock: clock.map(|(a, m)| [a, m]),
                }
            },
        )
    }

    proptest! {
        #[test]
        fn prop_record_parse_never_panics_on_arbitrary_input(bytes in proptest::collection::vec(any::<u8>(), 0..1200)) {
            let _ = envelope(&bytes);
            let _ = Record::parse(&bytes);
        }

        #[test]
        fn prop_encode_never_exceeds_958_and_always_decodes(
            gpus in proptest::collection::vec(arb_gpu(), 0..8),
            more in proptest::option::of(0u8..=20u8),
        ) {
            let rec = Record { v: 1, g: gpus.clone(), more };
            let wire = encode(&rec);
            prop_assert!(wire.len() <= MAX_PAYLOAD_BYTES, "len={}", wire.len());
            let decoded = Record::parse(wire.as_bytes()).expect("encoded line must decode");
            let mut expected_ids: Vec<String> = gpus.into_iter().map(|g| g.id).collect();
            expected_ids.sort();
            expected_ids.dedup();
            let got_ids: Vec<String> = decoded.g.iter().map(|g| g.id.clone()).collect();
            prop_assert_eq!(&got_ids[..], &expected_ids[..got_ids.len()]);
            let dropped = expected_ids.len() - got_ids.len();
            let expected_more = more.unwrap_or(0).saturating_add(dropped as u8);
            prop_assert_eq!(decoded.more.unwrap_or(0), expected_more);
        }

        #[test]
        fn prop_decode_encode_round_trip(
            gpus in proptest::collection::vec(arb_gpu(), 0..4),
        ) {
            let rec = Record { v: 1, g: gpus, more: None };
            let wire1 = encode(&rec);
            let parsed1 = Record::parse(wire1.as_bytes()).unwrap();
            let wire2 = encode(&parsed1);
            let parsed2 = Record::parse(wire2.as_bytes()).unwrap();
            prop_assert_eq!(parsed1, parsed2);
            prop_assert_eq!(wire1, wire2);
        }

        #[test]
        fn prop_capability_names_round_trip(
            id1 in arb_id(),
            id2 in arb_id(),
            s1 in 0usize..SUFFIXES.len(),
            s2 in 0usize..SUFFIXES.len(),
        ) {
            let n1 = capability_name(&id1, SUFFIXES[s1].suffix);
            let n2 = capability_name(&id2, SUFFIXES[s2].suffix);
            prop_assert_eq!(split_capability_name(&n1), Some((id1.as_str(), SUFFIXES[s1].suffix)));
            if (id1, s1) != (id2, s2) {
                prop_assert_ne!(n1, n2);
            }
        }

        #[test]
        fn prop_tracker_matches_reference_model(
            ops in proptest::collection::vec(
                prop_oneof![
                    Just(0u8), // host report
                    Just(1u8), // empty record
                    Just(2u8), // offline
                    Just(3u8), // watchdog
                    Just(4u8), // restart
                    (1u8..8u8).prop_map(|mask| 10u8 + mask), // non-empty subset of 3 IDs
                ],
                1..40,
            )
        ) {
            let ids = ["00000000000a", "00000000000b", "00000000000c"];
            let mut tracker = Tracker::new();
            let mut host_live = false;
            let mut declared: BTreeSet<String> = BTreeSet::new();
            let mut live: BTreeSet<String> = BTreeSet::new();

            for op in ops {
                match op {
                    0 => {
                        tracker.on_host_report();
                        host_live = true;
                    }
                    1 => {
                        let out = tracker.on_record(&Record::empty());
                        if !host_live {
                            prop_assert!(out.extend.is_empty() && out.observations.is_empty());
                        } else {
                            let map: BTreeMap<_, _> = out.observations.into_iter().collect();
                            prop_assert_eq!(map.get(SCAN_CAPABILITY), Some(&ObsValue::Text(r#"{"v":1,"n":0,"more":0}"#.into())));
                            for id in &live {
                                for s in SUFFIXES {
                                    prop_assert_eq!(map.get(&capability_name(id, s.suffix)), Some(&ObsValue::Null));
                                }
                            }
                            live.clear();
                            prop_assert_eq!(out.timer, TimerAction::Cancel);
                        }
                    }
                    2 => {
                        let out = tracker.on_offline();
                        host_live = false;
                        live.clear();
                        prop_assert_eq!(out.timer, TimerAction::Cancel);
                        prop_assert!(out.observations.iter().all(|(_, v)| *v == ObsValue::Null));
                    }
                    3 => {
                        let out = tracker.on_watchdog();
                        live.clear();
                        prop_assert!(out.observations.iter().any(|(k, v)| k == SCAN_CAPABILITY && *v == ObsValue::Null));
                        prop_assert!(out.observations.iter().all(|(_, v)| *v == ObsValue::Null));
                    }
                    4 => {
                        // Guest restart: fresh instance.
                        tracker = Tracker::new();
                        host_live = false;
                        declared.clear();
                        live.clear();
                    }
                    m => {
                        let mask = m - 10;
                        let subset: Vec<Gpu> = ids
                            .iter()
                            .enumerate()
                            .filter(|(i, _)| (mask & (1 << i)) != 0)
                            .map(|(_, id)| sample_gpu(id))
                            .collect();
                        let out = tracker.on_record(&Record { v: 1, g: subset.clone(), more: None });
                        if !host_live {
                            prop_assert!(out.extend.is_empty() && out.observations.is_empty());
                            continue;
                        }
                        for decl in &out.extend {
                            let (id, _) = split_capability_name(&decl.id).unwrap();
                            prop_assert!(!declared.contains(id), "re-declared {id}");
                        }
                        for g in &subset {
                            declared.insert(g.id.clone());
                        }
                        let map: BTreeMap<_, _> = out.observations.into_iter().collect();
                        let expected_scan = format!(r#"{{"v":1,"n":{},"more":0}}"#, subset.len());
                        prop_assert_eq!(map.get(SCAN_CAPABILITY), Some(&ObsValue::Text(expected_scan)));
                        let new_live: BTreeSet<String> = subset.iter().map(|g| g.id.clone()).collect();
                        for gone in live.difference(&new_live) {
                            for s in SUFFIXES {
                                prop_assert_eq!(map.get(&capability_name(gone, s.suffix)), Some(&ObsValue::Null));
                            }
                        }
                        live = new_live;
                        prop_assert_eq!(out.timer, TimerAction::Arm);
                    }
                }
            }
        }
    }
}
