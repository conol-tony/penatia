//! Per-drive SMART health wire contract (v1) and guest-side tracker.
//!
//! Built both natively (for the agent and unit/property tests) and for
//! `wasm32-unknown-unknown` (for the host plugin guest).

use serde::de::{self, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt;

/// Maximum unsigned payload bytes on a P1 session (`penatia_wire::MAX_LINE - 66`).
pub const MAX_PAYLOAD: usize = 958;
/// Maximum `info` JSON bytes published into `x.host.drive-<id>-info`.
pub const MAX_INFO_BYTES: usize = 700;
pub const MAX_AGE_SECS: u32 = 1_800;
pub const WATCHDOG_BASE_MS: u32 = 1_800_000;
pub const MAX_DRIVES_PER_SWEEP: u8 = 16;
pub const MAX_TRACKED_DRIVES: usize = 32;
pub const MAX_MOUNTS: usize = 8;
pub const MAX_MOUNT_LEN: usize = 128;
pub const MAX_MODEL_LEN: usize = 40;
pub const MAX_SN_LEN: usize = 4;
pub const MAX_NODE_LEN: usize = 16;
pub const MAX_SAFE_INT: u64 = (1u64 << 53) - 1;
pub const STORAGE_ENDPOINT: u16 = 4;
pub const DRIVE_SCAN_CAP: &str = "x.host.drive-scan";

macro_rules! impl_str_enum {
    ($ty:ty, $expect:literal, { $($lit:literal => $variant:expr),+ $(,)? }) => {
        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct StrEnumVisitor;
                impl<'de> Visitor<'de> for StrEnumVisitor {
                    type Value = $ty;
                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                        f.write_str($expect)
                    }
                    fn visit_str<E: de::Error>(self, v: &str) -> Result<$ty, E> {
                        match v {
                            $($lit => Ok($variant),)+
                            other => Err(E::unknown_variant(other, &[$($lit),+])),
                        }
                    }
                }
                deserializer.deserialize_str(StrEnumVisitor)
            }
        }
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Bus {
    Nvme,
    Sata,
    Sas,
    Usb,
    Mmc,
    Virtual,
    Other,
}

impl_str_enum!(Bus, "a bus string", {
    "nvme" => Bus::Nvme,
    "sata" => Bus::Sata,
    "sas" => Bus::Sas,
    "usb" => Bus::Usb,
    "mmc" => Bus::Mmc,
    "virtual" => Bus::Virtual,
    "other" => Bus::Other,
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    Ssd,
    Hdd,
    Unknown,
}

impl_str_enum!(Kind, "a drive kind string", {
    "ssd" => Kind::Ssd,
    "hdd" => Kind::Hdd,
    "unknown" => Kind::Unknown,
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DriveState {
    Ok,
    Partial,
    Asleep,
    Unavailable,
}

impl_str_enum!(DriveState, "a drive state string", {
    "ok" => DriveState::Ok,
    "partial" => DriveState::Partial,
    "asleep" => DriveState::Asleep,
    "unavailable" => DriveState::Unavailable,
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Reason {
    ToolMissing,
    ToolIncompatible,
    Permission,
    Unsupported,
    Timeout,
    Invalid,
    ExportStale,
    ExportMismatch,
}

impl_str_enum!(Reason, "a reason string", {
    "tool-missing" => Reason::ToolMissing,
    "tool-incompatible" => Reason::ToolIncompatible,
    "permission" => Reason::Permission,
    "unsupported" => Reason::Unsupported,
    "timeout" => Reason::Timeout,
    "invalid" => Reason::Invalid,
    "export-stale" => Reason::ExportStale,
    "export-mismatch" => Reason::ExportMismatch,
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    Smartctl,
    Export,
    Sysfs,
    Diskutil,
    Windows,
    None,
}

impl_str_enum!(Source, "a source string", {
    "smartctl" => Source::Smartctl,
    "export" => Source::Export,
    "sysfs" => Source::Sysfs,
    "diskutil" => Source::Diskutil,
    "windows" => Source::Windows,
    "none" => Source::None,
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum OsVerdict {
    Verified,
    Failing,
    Healthy,
    Warning,
    Unhealthy,
}

impl_str_enum!(OsVerdict, "an OS verdict string", {
    "verified" => OsVerdict::Verified,
    "failing" => OsVerdict::Failing,
    "healthy" => OsVerdict::Healthy,
    "warning" => OsVerdict::Warning,
    "unhealthy" => OsVerdict::Unhealthy,
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScanState {
    Ok,
    Error,
    Disabled,
}

impl_str_enum!(ScanState, "a scan state string", {
    "ok" => ScanState::Ok,
    "error" => ScanState::Error,
    "disabled" => ScanState::Disabled,
});

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Metrics {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pass: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temp: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wear: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub realloc: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uncorr: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crit: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hours: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub written: Option<f64>,
}

impl Metrics {
    pub fn is_valid(&self) -> bool {
        if let Some(t) = self.temp
            && (!t.is_finite() || !(-40.0..=150.0).contains(&t))
        {
            return false;
        }
        if let Some(m) = self.media
            && m > MAX_SAFE_INT
        {
            return false;
        }
        if let Some(h) = self.hours
            && h > MAX_SAFE_INT
        {
            return false;
        }
        if let Some(w) = self.written
            && (!w.is_finite() || w < 0.0)
        {
            return false;
        }
        true
    }

    pub fn is_empty(&self) -> bool {
        self.pass.is_none()
            && self.temp.is_none()
            && self.wear.is_none()
            && self.realloc.is_none()
            && self.pending.is_none()
            && self.uncorr.is_none()
            && self.media.is_none()
            && self.crit.is_none()
            && self.hours.is_none()
            && self.written.is_none()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DriveRecord {
    pub v: u8,
    pub g: u32,
    pub id: String,
    pub node: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sn: Option<String>,
    pub bus: Bus,
    pub kind: Kind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cap: Option<u64>,
    pub state: DriveState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<Reason>,
    pub src: Source,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os: Option<OsVerdict>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flags: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weak: Option<bool>,
    pub age: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mounts: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub more: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub m: Option<Metrics>,
}

impl DriveRecord {
    pub fn is_valid(&self) -> bool {
        if self.v != 1 {
            return false;
        }
        if !is_valid_id(&self.id) || !is_valid_node(&self.node) {
            return false;
        }
        if let Some(model) = &self.model
            && (model.is_empty()
                || model.len() > MAX_MODEL_LEN
                || !model.bytes().all(|b| (0x20..=0x7e).contains(&b)))
        {
            return false;
        }
        if let Some(sn) = &self.sn
            && (sn.is_empty()
                || sn.len() > MAX_SN_LEN
                || !sn.bytes().all(|b| b.is_ascii_alphanumeric()))
        {
            return false;
        }
        if let Some(cap) = self.cap
            && (cap == 0 || cap > MAX_SAFE_INT)
        {
            return false;
        }
        match self.state {
            DriveState::Ok => {
                if self.reason.is_some() {
                    return false;
                }
            }
            DriveState::Asleep => {
                if self.reason.is_some() || self.m.is_some() {
                    return false;
                }
            }
            DriveState::Partial => {
                if self.reason.is_none() {
                    return false;
                }
            }
            DriveState::Unavailable => {
                if self.reason.is_none() || self.m.is_some() {
                    return false;
                }
            }
        }
        if let Some(flags) = self.flags
            && flags & 0x07 != 0
        {
            return false;
        }
        if self.age > MAX_AGE_SECS {
            return false;
        }
        if self.mounts.len() > MAX_MOUNTS {
            return false;
        }
        let mut seen = HashSet::with_capacity(self.mounts.len());
        for mount in &self.mounts {
            if !is_valid_mount(mount) || !seen.insert(mount.as_str()) {
                return false;
            }
        }
        if let Some(m) = &self.m
            && !m.is_valid()
        {
            return false;
        }
        true
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DrivesSummary {
    pub v: u8,
    pub g: u32,
    pub n: u8,
    pub state: ScanState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<Reason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub more: Option<bool>,
}

impl DrivesSummary {
    pub fn is_valid(&self) -> bool {
        if self.v != 1 || self.n > MAX_DRIVES_PER_SWEEP {
            return false;
        }
        match self.state {
            ScanState::Ok => self.reason.is_none(),
            ScanState::Error => self.reason.is_some(),
            ScanState::Disabled => self.g == 0 && self.n == 0 && self.reason.is_none(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Frame {
    Drive(Box<DriveRecord>),
    Summary(DrivesSummary),
}

// --- Strict map-only deserializers (no arrays, no explicit nulls, no duplicate/unknown keys) ---

fn set_once<T, E: de::Error>(slot: &mut Option<T>, val: T, name: &'static str) -> Result<(), E> {
    if slot.is_some() {
        return Err(E::duplicate_field(name));
    }
    *slot = Some(val);
    Ok(())
}

impl<'de> Deserialize<'de> for Metrics {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MetricsVisitor;
        impl<'de> Visitor<'de> for MetricsVisitor {
            type Value = Metrics;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a drive metrics JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Metrics, A::Error> {
                let mut m = Metrics::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "pass" => set_once(&mut m.pass, map.next_value()?, "pass")?,
                        "temp" => set_once(&mut m.temp, map.next_value()?, "temp")?,
                        "wear" => set_once(&mut m.wear, map.next_value()?, "wear")?,
                        "realloc" => set_once(&mut m.realloc, map.next_value()?, "realloc")?,
                        "pending" => set_once(&mut m.pending, map.next_value()?, "pending")?,
                        "uncorr" => set_once(&mut m.uncorr, map.next_value()?, "uncorr")?,
                        "media" => set_once(&mut m.media, map.next_value()?, "media")?,
                        "crit" => set_once(&mut m.crit, map.next_value()?, "crit")?,
                        "hours" => set_once(&mut m.hours, map.next_value()?, "hours")?,
                        "written" => set_once(&mut m.written, map.next_value()?, "written")?,
                        other => return Err(de::Error::unknown_field(other, &[])),
                    }
                }
                Ok(m)
            }
        }
        deserializer.deserialize_map(MetricsVisitor)
    }
}

impl<'de> Deserialize<'de> for DriveRecord {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DriveVisitor;
        impl<'de> Visitor<'de> for DriveVisitor {
            type Value = DriveRecord;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a drive record JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<DriveRecord, A::Error> {
                let mut v = None;
                let mut g = None;
                let mut id = None;
                let mut node = None;
                let mut model = None;
                let mut sn = None;
                let mut bus = None;
                let mut kind = None;
                let mut cap = None;
                let mut state = None;
                let mut reason = None;
                let mut src = None;
                let mut os = None;
                let mut flags = None;
                let mut weak = None;
                let mut age = None;
                let mut root = None;
                let mut mounts: Option<Vec<String>> = None;
                let mut more = None;
                let mut m = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "v" => set_once(&mut v, map.next_value()?, "v")?,
                        "g" => set_once(&mut g, map.next_value()?, "g")?,
                        "id" => set_once(&mut id, map.next_value()?, "id")?,
                        "node" => set_once(&mut node, map.next_value()?, "node")?,
                        "model" => set_once(&mut model, map.next_value()?, "model")?,
                        "sn" => set_once(&mut sn, map.next_value()?, "sn")?,
                        "bus" => set_once(&mut bus, map.next_value()?, "bus")?,
                        "kind" => set_once(&mut kind, map.next_value()?, "kind")?,
                        "cap" => set_once(&mut cap, map.next_value()?, "cap")?,
                        "state" => set_once(&mut state, map.next_value()?, "state")?,
                        "reason" => set_once(&mut reason, map.next_value()?, "reason")?,
                        "src" => set_once(&mut src, map.next_value()?, "src")?,
                        "os" => set_once(&mut os, map.next_value()?, "os")?,
                        "flags" => set_once(&mut flags, map.next_value()?, "flags")?,
                        "weak" => set_once(&mut weak, map.next_value()?, "weak")?,
                        "age" => set_once(&mut age, map.next_value()?, "age")?,
                        "root" => set_once(&mut root, map.next_value()?, "root")?,
                        "mounts" => set_once(&mut mounts, map.next_value()?, "mounts")?,
                        "more" => set_once(&mut more, map.next_value()?, "more")?,
                        "m" => set_once(&mut m, map.next_value()?, "m")?,
                        other => return Err(de::Error::unknown_field(other, &[])),
                    }
                }

                Ok(DriveRecord {
                    v: v.ok_or_else(|| de::Error::missing_field("v"))?,
                    g: g.ok_or_else(|| de::Error::missing_field("g"))?,
                    id: id.ok_or_else(|| de::Error::missing_field("id"))?,
                    node: node.ok_or_else(|| de::Error::missing_field("node"))?,
                    model,
                    sn,
                    bus: bus.ok_or_else(|| de::Error::missing_field("bus"))?,
                    kind: kind.ok_or_else(|| de::Error::missing_field("kind"))?,
                    cap,
                    state: state.ok_or_else(|| de::Error::missing_field("state"))?,
                    reason,
                    src: src.ok_or_else(|| de::Error::missing_field("src"))?,
                    os,
                    flags,
                    weak,
                    age: age.ok_or_else(|| de::Error::missing_field("age"))?,
                    root,
                    mounts: mounts.unwrap_or_default(),
                    more,
                    m,
                })
            }
        }
        deserializer.deserialize_map(DriveVisitor)
    }
}

impl<'de> Deserialize<'de> for DrivesSummary {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SummaryVisitor;
        impl<'de> Visitor<'de> for SummaryVisitor {
            type Value = DrivesSummary;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a drives summary JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<DrivesSummary, A::Error> {
                let mut v = None;
                let mut g = None;
                let mut n = None;
                let mut state = None;
                let mut reason = None;
                let mut more = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "v" => set_once(&mut v, map.next_value()?, "v")?,
                        "g" => set_once(&mut g, map.next_value()?, "g")?,
                        "n" => set_once(&mut n, map.next_value()?, "n")?,
                        "state" => set_once(&mut state, map.next_value()?, "state")?,
                        "reason" => set_once(&mut reason, map.next_value()?, "reason")?,
                        "more" => set_once(&mut more, map.next_value()?, "more")?,
                        other => return Err(de::Error::unknown_field(other, &[])),
                    }
                }
                Ok(DrivesSummary {
                    v: v.ok_or_else(|| de::Error::missing_field("v"))?,
                    g: g.ok_or_else(|| de::Error::missing_field("g"))?,
                    n: n.ok_or_else(|| de::Error::missing_field("n"))?,
                    state: state.ok_or_else(|| de::Error::missing_field("state"))?,
                    reason,
                    more,
                })
            }
        }
        deserializer.deserialize_map(SummaryVisitor)
    }
}

struct StrictFrame(Frame);

impl<'de> Deserialize<'de> for StrictFrame {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FrameVisitor;
        impl<'de> Visitor<'de> for FrameVisitor {
            type Value = StrictFrame;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a single-key JSON object with 'drive' or 'drives'")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<StrictFrame, A::Error> {
                let Some(key) = map.next_key::<String>()? else {
                    return Err(de::Error::custom("empty envelope"));
                };
                let frame = match key.as_str() {
                    "drive" => Frame::Drive(Box::new(map.next_value::<DriveRecord>()?)),
                    "drives" => Frame::Summary(map.next_value::<DrivesSummary>()?),
                    other => return Err(de::Error::unknown_field(other, &["drive", "drives"])),
                };
                // Enforce exactly ONE top-level key (rejects `{"drive":null,"drives":...}` and any extras).
                if map.next_key::<IgnoredAny>()?.is_some() {
                    return Err(de::Error::custom("envelope must have exactly one key"));
                }
                Ok(StrictFrame(frame))
            }
        }
        deserializer.deserialize_map(FrameVisitor)
    }
}

#[derive(Serialize)]
struct DriveEnvelope<'a> {
    drive: &'a DriveRecord,
}

#[derive(Serialize)]
struct SummaryEnvelope<'a> {
    drives: &'a DrivesSummary,
}

fn strip_transport_lf(bytes: &[u8]) -> Option<&[u8]> {
    let payload = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    if payload.is_empty() || payload.contains(&b'\n') || payload.contains(&b'\r') {
        return None;
    }
    Some(payload)
}

impl Frame {
    /// Strictly decode and validate a `{"drive":...}` or `{"drives":...}` line.
    /// Accepts an optional single trailing LF from the P1 serial transport,
    /// enforces `payload.len() <= MAX_PAYLOAD` (958), rejects arrays, explicit
    /// nulls, duplicate keys, and unknown or extra top-level keys.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let payload = strip_transport_lf(bytes)?;
        if payload.len() > MAX_PAYLOAD {
            return None;
        }
        let StrictFrame(frame) = serde_json::from_slice::<StrictFrame>(payload).ok()?;
        match &frame {
            Frame::Drive(rec) if rec.is_valid() => Some(frame),
            Frame::Summary(sum) if sum.is_valid() => Some(frame),
            _ => None,
        }
    }
}

struct EnvelopeProbe(bool);

impl<'de> Deserialize<'de> for EnvelopeProbe {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ProbeVisitor;
        impl<'de> Visitor<'de> for ProbeVisitor {
            type Value = EnvelopeProbe;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<EnvelopeProbe, A::Error> {
                let mut found = false;
                while let Some(key) = map.next_key::<String>()? {
                    if key == "drive" || key == "drives" {
                        found = true;
                    }
                    // Skip arbitrary values without overflowing f64 (e.g. 1e400).
                    let _ = map.next_value::<IgnoredAny>()?;
                }
                Ok(EnvelopeProbe(found))
            }
            fn visit_seq<A: de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<EnvelopeProbe, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(EnvelopeProbe(false))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<EnvelopeProbe, E> {
                Ok(EnvelopeProbe(false))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<EnvelopeProbe, E> {
                Ok(EnvelopeProbe(false))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<EnvelopeProbe, E> {
                Ok(EnvelopeProbe(false))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<EnvelopeProbe, E> {
                Ok(EnvelopeProbe(false))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<EnvelopeProbe, E> {
                Ok(EnvelopeProbe(false))
            }
            fn visit_unit<E: de::Error>(self) -> Result<EnvelopeProbe, E> {
                Ok(EnvelopeProbe(false))
            }
        }
        deserializer.deserialize_any(ProbeVisitor)
    }
}

/// True when the top-level JSON object carries a `drive` or `drives` key.
/// Uses `IgnoredAny` for values so malformed nested values (like `1e400`) are
/// still intercepted and never fall through to `Report::parse`.
pub fn is_envelope(bytes: &[u8]) -> bool {
    let payload = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    serde_json::from_slice::<EnvelopeProbe>(payload)
        .map(|p| p.0)
        .unwrap_or(false)
}

/// Parse a drive envelope line when valid.
pub fn envelope(bytes: &[u8]) -> Option<Frame> {
    Frame::parse(bytes)
}

/// Encode a `DriveRecord` at the given `age` (clamped to `MAX_AGE_SECS`),
/// trimming trailing `mounts` and setting `more: true` until `len <= MAX_PAYLOAD`.
pub fn encode(record: &DriveRecord, age: u32) -> String {
    let mut rec = record.clone();
    rec.age = age.min(MAX_AGE_SECS);
    if let Some(m) = &mut rec.m {
        if let Some(t) = &mut m.temp
            && *t == 0.0
        {
            *t = 0.0;
        }
        if let Some(w) = &mut m.written
            && *w == 0.0
        {
            *w = 0.0;
        }
    }
    loop {
        let line = serde_json::to_string(&DriveEnvelope { drive: &rec })
            .expect("DriveRecord serialization cannot fail");
        if line.len() <= MAX_PAYLOAD || rec.mounts.is_empty() {
            return line;
        }
        rec.mounts.pop();
        rec.more = Some(true);
    }
}

/// Encode a `DrivesSummary` line.
pub fn encode_summary(summary: &DrivesSummary) -> String {
    serde_json::to_string(&SummaryEnvelope { drives: summary })
        .expect("DrivesSummary serialization cannot fail")
}

pub fn is_valid_id(s: &str) -> bool {
    s.len() == 12
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn is_valid_node(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_NODE_LEN
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn is_valid_mount(s: &str) -> bool {
    if s.is_empty() || s.len() > MAX_MOUNT_LEN {
        return false;
    }
    if s.chars().any(char::is_control) {
        return false;
    }
    if s.starts_with('/') {
        return s != "/";
    }
    let b = s.as_bytes();
    b.len() == 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\'
}

/// Sanitize a raw hardware model string to ≤ 40 bytes of printable ASCII.
pub fn sanitize_model(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(trimmed.len().min(MAX_MODEL_LEN));
    for ch in trimmed.chars() {
        if out.len() >= MAX_MODEL_LEN {
            break;
        }
        if ch.is_ascii() && (0x20..=0x7e).contains(&(ch as u8)) {
            out.push(ch);
        } else {
            out.push('?');
        }
    }
    let final_str = out.trim();
    (!final_str.is_empty()).then(|| final_str.to_owned())
}

/// Extract the last 4 ASCII alphanumeric characters of a serial number,
/// omitting short serials (≤ 4 alphanumeric characters) so the full serial is
/// never disclosed on the plaintext link.
pub fn sanitize_sn(raw: &str) -> Option<String> {
    let alnum: Vec<char> = raw
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if alnum.len() <= MAX_SN_LEN {
        return None;
    }
    let start = alnum.len() - MAX_SN_LEN;
    Some(alnum[start..].iter().collect())
}

// --- Capability descriptors and guest-side tracker ---

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapType {
    Text,
    Bool,
    Int,
    Float,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SuffixSpec {
    pub suffix: &'static str,
    pub value_type: CapType,
    pub unit: Option<&'static str>,
    pub min: Option<f64>,
    pub max: Option<f64>,
}

/// One descriptor table for declaration, publication, and clearing (11 per drive).
pub const SUFFIXES: [SuffixSpec; 11] = [
    SuffixSpec {
        suffix: "info",
        value_type: CapType::Text,
        unit: None,
        min: None,
        max: None,
    },
    SuffixSpec {
        suffix: "health",
        value_type: CapType::Bool,
        unit: None,
        min: None,
        max: None,
    },
    SuffixSpec {
        suffix: "temperature",
        value_type: CapType::Float,
        unit: Some("°C"),
        min: Some(-40.0),
        max: Some(150.0),
    },
    SuffixSpec {
        suffix: "wear",
        value_type: CapType::Int,
        unit: Some("%"),
        min: Some(0.0),
        max: Some(255.0),
    },
    SuffixSpec {
        suffix: "reallocated",
        value_type: CapType::Int,
        unit: None,
        min: Some(0.0),
        max: None,
    },
    SuffixSpec {
        suffix: "pending",
        value_type: CapType::Int,
        unit: None,
        min: Some(0.0),
        max: None,
    },
    SuffixSpec {
        suffix: "uncorrectable",
        value_type: CapType::Int,
        unit: None,
        min: Some(0.0),
        max: None,
    },
    SuffixSpec {
        suffix: "media-errors",
        value_type: CapType::Int,
        unit: None,
        min: Some(0.0),
        max: None,
    },
    SuffixSpec {
        suffix: "critical-warning",
        value_type: CapType::Int,
        unit: None,
        min: Some(0.0),
        max: Some(255.0),
    },
    SuffixSpec {
        suffix: "power-on-hours",
        value_type: CapType::Int,
        unit: Some("h"),
        min: Some(0.0),
        max: None,
    },
    SuffixSpec {
        suffix: "written",
        value_type: CapType::Float,
        unit: Some("B"),
        min: Some(0.0),
        max: None,
    },
];

pub fn capability_id(drive_id: &str, suffix: &str) -> String {
    format!("x.host.drive-{drive_id}-{suffix}")
}

#[derive(Clone, Debug, PartialEq)]
pub enum CapValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct DriveObs {
    pub capability: String,
    pub value: CapValue,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimerAction {
    Set(u32),
    Cancel,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrackerOutput {
    /// Newly seen drive IDs whose 11 capabilities must be declared via `emit::extend`.
    pub extend_ids: Vec<String>,
    pub observations: Vec<DriveObs>,
    pub timer: Option<TimerAction>,
}

#[derive(Serialize)]
struct InfoJson<'a> {
    v: u8,
    node: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sn: Option<&'a str>,
    bus: Bus,
    kind: Kind,
    #[serde(skip_serializing_if = "Option::is_none")]
    cap: Option<u64>,
    state: DriveState,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<Reason>,
    src: Source,
    #[serde(skip_serializing_if = "Option::is_none")]
    os: Option<OsVerdict>,
    #[serde(skip_serializing_if = "Option::is_none")]
    flags: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    weak: Option<bool>,
    age: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    root: Option<bool>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    mounts: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    more: Option<bool>,
}

#[derive(Serialize)]
struct ScanJson {
    v: u8,
    state: ScanState,
    n: u8,
    more: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<Reason>,
}

/// Rebuild compact `info` JSON from validated `DriveRecord` fields, guaranteed ≤ 700 bytes.
pub fn build_info_json(rec: &DriveRecord) -> String {
    let mut len = rec.mounts.len();
    let mut more = rec.more;
    loop {
        let info = InfoJson {
            v: 1,
            node: &rec.node,
            model: rec.model.as_deref(),
            sn: rec.sn.as_deref(),
            bus: rec.bus,
            kind: rec.kind,
            cap: rec.cap,
            state: rec.state,
            reason: rec.reason,
            src: rec.src,
            os: rec.os,
            flags: rec.flags,
            weak: rec.weak,
            age: rec.age,
            root: rec.root,
            mounts: &rec.mounts[..len],
            more,
        };
        let json = serde_json::to_string(&info).expect("InfoJson serialization cannot fail");
        if json.len() <= MAX_INFO_BYTES || len == 0 {
            return json;
        }
        len -= 1;
        more = Some(true);
    }
}

fn metric_value(suffix: &str, m: Option<&Metrics>) -> CapValue {
    let Some(m) = m else {
        return CapValue::Null;
    };
    match suffix {
        "health" => m.pass.map_or(CapValue::Null, CapValue::Bool),
        "temperature" => m.temp.map_or(CapValue::Null, CapValue::Float),
        "wear" => m
            .wear
            .map_or(CapValue::Null, |v| CapValue::Int(i64::from(v))),
        "reallocated" => m
            .realloc
            .map_or(CapValue::Null, |v| CapValue::Int(i64::from(v))),
        "pending" => m
            .pending
            .map_or(CapValue::Null, |v| CapValue::Int(i64::from(v))),
        "uncorrectable" => m
            .uncorr
            .map_or(CapValue::Null, |v| CapValue::Int(i64::from(v))),
        "media-errors" => m.media.map_or(CapValue::Null, |v| CapValue::Int(v as i64)),
        "critical-warning" => m
            .crit
            .map_or(CapValue::Null, |v| CapValue::Int(i64::from(v))),
        "power-on-hours" => m.hours.map_or(CapValue::Null, |v| CapValue::Int(v as i64)),
        "written" => m.written.map_or(CapValue::Null, CapValue::Float),
        _ => CapValue::Null,
    }
}

fn null_drive_obs(drive_id: &str, out: &mut Vec<DriveObs>) {
    for spec in SUFFIXES {
        out.push(DriveObs {
            capability: capability_id(drive_id, spec.suffix),
            value: CapValue::Null,
        });
    }
}

#[derive(Clone, Debug)]
struct Known {
    id: String,
    g: u32,
    live: bool,
    age: u32,
}

/// Pure guest-side drive tracker (section 5.2).
#[derive(Default)]
pub struct Tracker {
    known: Vec<Known>,
    host_live: bool,
    scan_set: bool,
    overflow_more: bool,
}

impl Tracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn on_host_report(&mut self) {
        self.host_live = true;
    }

    pub fn on_frame(&mut self, frame: &Frame) -> TrackerOutput {
        if !self.host_live {
            return TrackerOutput::default();
        }
        match frame {
            Frame::Drive(rec) => self.on_drive(rec),
            Frame::Summary(sum) => self.on_summary(sum),
        }
    }

    fn on_drive(&mut self, rec: &DriveRecord) -> TrackerOutput {
        let mut out = TrackerOutput::default();
        if let Some(entry) = self.known.iter_mut().find(|k| k.id == rec.id) {
            entry.g = rec.g;
            entry.live = true;
            entry.age = rec.age;
        } else if self.known.len() < MAX_TRACKED_DRIVES {
            self.known.push(Known {
                id: rec.id.clone(),
                g: rec.g,
                live: true,
                age: rec.age,
            });
            out.extend_ids.push(rec.id.clone());
        } else {
            self.overflow_more = true;
            return out;
        }

        out.observations.push(DriveObs {
            capability: capability_id(&rec.id, "info"),
            value: CapValue::Text(build_info_json(rec)),
        });

        match rec.state {
            DriveState::Ok | DriveState::Partial => {
                for spec in &SUFFIXES[1..] {
                    out.observations.push(DriveObs {
                        capability: capability_id(&rec.id, spec.suffix),
                        value: metric_value(spec.suffix, rec.m.as_ref()),
                    });
                }
            }
            DriveState::Unavailable => {
                for spec in &SUFFIXES[1..] {
                    out.observations.push(DriveObs {
                        capability: capability_id(&rec.id, spec.suffix),
                        value: CapValue::Null,
                    });
                }
            }
            DriveState::Asleep => {
                // Leave metrics untouched so last measured values and timestamps remain.
            }
        }
        out
    }

    fn on_summary(&mut self, sum: &DrivesSummary) -> TrackerOutput {
        let mut out = TrackerOutput::default();
        let more = sum.more.unwrap_or(false) || self.overflow_more;
        self.overflow_more = false;

        match sum.state {
            ScanState::Ok => {
                let matching_count = self.known.iter().filter(|k| k.live && k.g == sum.g).count();
                if matching_count == usize::from(sum.n) {
                    for k in &mut self.known {
                        if k.live && k.g != sum.g {
                            null_drive_obs(&k.id, &mut out.observations);
                            k.live = false;
                        }
                    }
                }
                let max_age = self
                    .known
                    .iter()
                    .filter(|k| k.live && k.g == sum.g)
                    .map(|k| k.age)
                    .max()
                    .unwrap_or(0);
                let scan = ScanJson {
                    v: 1,
                    state: ScanState::Ok,
                    n: sum.n,
                    more,
                    reason: None,
                };
                out.observations.push(DriveObs {
                    capability: DRIVE_SCAN_CAP.to_owned(),
                    value: CapValue::Text(
                        serde_json::to_string(&scan).expect("ScanJson serialization cannot fail"),
                    ),
                });
                self.scan_set = true;
                out.timer = Some(TimerAction::Set(
                    WATCHDOG_BASE_MS.saturating_sub(max_age.saturating_mul(1_000)),
                ));
            }
            ScanState::Error => {
                let scan = ScanJson {
                    v: 1,
                    state: ScanState::Error,
                    n: sum.n,
                    more,
                    reason: sum.reason,
                };
                out.observations.push(DriveObs {
                    capability: DRIVE_SCAN_CAP.to_owned(),
                    value: CapValue::Text(
                        serde_json::to_string(&scan).expect("ScanJson serialization cannot fail"),
                    ),
                });
                self.scan_set = true;
            }
            ScanState::Disabled => {
                for k in &mut self.known {
                    if k.live {
                        null_drive_obs(&k.id, &mut out.observations);
                        k.live = false;
                    }
                }
                let scan = ScanJson {
                    v: 1,
                    state: ScanState::Disabled,
                    n: 0,
                    more: false,
                    reason: None,
                };
                out.observations.push(DriveObs {
                    capability: DRIVE_SCAN_CAP.to_owned(),
                    value: CapValue::Text(
                        serde_json::to_string(&scan).expect("ScanJson serialization cannot fail"),
                    ),
                });
                self.scan_set = true;
                out.timer = Some(TimerAction::Cancel);
            }
        }
        out
    }

    pub fn on_offline(&mut self) -> TrackerOutput {
        self.host_live = false;
        self.clear_live(true)
    }

    pub fn on_watchdog(&mut self) -> TrackerOutput {
        self.clear_live(false)
    }

    fn clear_live(&mut self, cancel_timer: bool) -> TrackerOutput {
        let mut out = TrackerOutput::default();
        self.overflow_more = false;
        let any_live = self.known.iter().any(|k| k.live);
        if !any_live && !self.scan_set {
            return out;
        }
        for k in &mut self.known {
            if k.live {
                null_drive_obs(&k.id, &mut out.observations);
                k.live = false;
            }
        }
        out.observations.push(DriveObs {
            capability: DRIVE_SCAN_CAP.to_owned(),
            value: CapValue::Null,
        });
        self.scan_set = false;
        if cancel_timer {
            out.timer = Some(TimerAction::Cancel);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::{BTreeMap, BTreeSet};

    fn sample_drive(id: &str, g: u32) -> DriveRecord {
        DriveRecord {
            v: 1,
            g,
            id: id.into(),
            node: "nvme0n1".into(),
            model: Some("Example SSD 1TB".into()),
            sn: Some("4B81".into()),
            bus: Bus::Nvme,
            kind: Kind::Ssd,
            cap: Some(1_000_204_886_016),
            state: DriveState::Ok,
            reason: None,
            src: Source::Smartctl,
            os: None,
            flags: None,
            weak: None,
            age: 2,
            root: Some(true),
            mounts: vec!["/boot".into()],
            more: None,
            m: Some(Metrics {
                pass: Some(true),
                temp: Some(42.0),
                wear: Some(7),
                realloc: None,
                pending: None,
                uncorr: None,
                media: Some(0),
                crit: Some(0),
                hours: Some(7_800),
                written: Some(18_432_000_000_000.0),
            }),
        }
    }

    #[test]
    fn drive_line_round_trips() {
        let rec = sample_drive("76d4f8102b90", 17);
        let wire = encode(&rec, 2);
        assert!(wire.len() <= MAX_PAYLOAD);
        let parsed = Frame::parse(wire.as_bytes()).unwrap();
        assert_eq!(parsed, Frame::Drive(Box::new(rec.clone())));
        // Optional single transport LF is accepted.
        assert_eq!(
            Frame::parse(format!("{wire}\n").as_bytes()),
            Some(Frame::Drive(Box::new(rec)))
        );

        let sum = DrivesSummary {
            v: 1,
            g: 17,
            n: 2,
            state: ScanState::Ok,
            reason: None,
            more: None,
        };
        let swire = encode_summary(&sum);
        assert!(swire.len() <= 131);
        assert_eq!(Frame::parse(swire.as_bytes()), Some(Frame::Summary(sum)));
    }

    #[test]
    fn short_serials_are_never_disclosed_in_full() {
        for short in ["", "A", "AB", "XYZ", "ABCD", " A-B-1-2 ", "12-34"] {
            assert_eq!(sanitize_sn(short), None, "must omit short serial {short:?}");
        }
        assert_eq!(sanitize_sn("ABCDE").as_deref(), Some("BCDE"));
        assert_eq!(sanitize_sn(" A-B-1-2-3 ").as_deref(), Some("B123"));
        assert_eq!(sanitize_sn("EXNVME00004B81").as_deref(), Some("4B81"));

        let mut rec = sample_drive("76d4f8102b90", 1);
        rec.sn = sanitize_sn("XYZ");
        let wire = encode(&rec, 1);
        let info = build_info_json(&rec);
        assert!(!wire.contains("XYZ") && !info.contains("XYZ"));
    }

    #[test]
    fn worst_case_line_fits_958_bytes() {
        let rec = DriveRecord {
            v: 1,
            g: u32::MAX,
            id: "0123456789ab".into(),
            node: "0123456789abcdef".into(),
            model: Some("\"".repeat(MAX_MODEL_LEN)),
            sn: Some("ABCD".into()),
            bus: Bus::Virtual,
            kind: Kind::Unknown,
            cap: Some(MAX_SAFE_INT),
            state: DriveState::Partial,
            reason: Some(Reason::ToolIncompatible),
            src: Source::Smartctl,
            os: Some(OsVerdict::Unhealthy),
            flags: Some(0xF8),
            weak: Some(true),
            age: MAX_AGE_SECS,
            root: Some(true),
            mounts: vec![],
            more: Some(true),
            m: Some(Metrics {
                pass: Some(false),
                temp: Some(-39.123_456_789_012_34),
                wear: Some(255),
                realloc: Some(u32::MAX),
                pending: Some(u32::MAX),
                uncorr: Some(u32::MAX),
                media: Some(MAX_SAFE_INT),
                crit: Some(255),
                hours: Some(MAX_SAFE_INT),
                written: Some(1.797_693_134_862_315_7e308),
            }),
        };
        assert!(rec.is_valid());
        let wire = encode(&rec, MAX_AGE_SECS);
        assert!(
            wire.len() <= MAX_PAYLOAD,
            "mount-free worst-case was {} bytes (limit {MAX_PAYLOAD}): {wire}",
            wire.len()
        );
        assert_eq!(
            Frame::parse(wire.as_bytes()),
            Some(Frame::Drive(Box::new(rec)))
        );
    }

    #[test]
    fn mounts_are_trimmed_with_more_flag() {
        let mut rec = sample_drive("76d4f8102b90", 1);
        rec.mounts = (0..MAX_MOUNTS)
            .map(|i| format!("/mnt/vol{i}/{}", "a".repeat(110)))
            .collect();
        let wire = encode(&rec, 5);
        assert!(wire.len() <= MAX_PAYLOAD, "wire len={}", wire.len());
        let Frame::Drive(decoded) = Frame::parse(wire.as_bytes()).unwrap() else {
            panic!("expected Drive");
        };
        assert!(decoded.mounts.len() < MAX_MOUNTS);
        assert_eq!(decoded.more, Some(true));
        assert_eq!(decoded.mounts, rec.mounts[..decoded.mounts.len()]);
        assert!(build_info_json(&decoded).len() <= MAX_INFO_BYTES);
    }

    #[test]
    fn rejects_unknown_fields_versions_and_out_of_range_values() {
        let valid = sample_drive("76d4f8102b90", 1);
        let valid_json = encode(&valid, 2);
        assert!(Frame::parse(valid_json.as_bytes()).is_some());

        // Regression tests for Astra #2: dual keys with null, positional arrays,
        // explicit nulls, duplicate keys, >958 padding, and 1e400 envelope probe.
        for bad in [
            r#"{"drive":null}"#.to_owned(),
            r#"{"other":{}}"#.to_owned(),
            r#"{"drive":null,"drives":{"v":1,"g":2,"n":0,"state":"ok"}}"#.to_owned(),
            r#"{"drives":{"v":1,"g":2,"n":0,"state":"ok"},"drive":null}"#.to_owned(),
            r#"{"drives":{"v":1,"g":2,"n":0,"state":{"ok":null}}}"#.to_owned(),
            r#"{"drives":{"v":1,"g":0,"n":0,"state":{"disabled":null}}}"#.to_owned(),
            r#"{"drive":{"v":1,"g":1,"id":"76d4f8102b90","node":"sda","bus":{"sata":null},"kind":"hdd","state":{"ok":null},"src":{"smartctl":null},"age":1}}"#.to_owned(),
            r#"{"drives":[1,2,0,"ok",null,null]}"#.to_owned(),
            r#"{"drives":{"v":1,"v":1,"g":2,"n":0,"state":"ok"}}"#.to_owned(),
            r#"{"drives":{"v":1,"g":2,"n":0,"state":"ok","reason":null}}"#.to_owned(),
            r#"{"drives":{"v":1,"g":1,"n":0,"state":"ok","extra":true}}"#.to_owned(),
            format!(
                r#"{{"drive":{},"extra":1}}"#,
                &valid_json[9..valid_json.len() - 1]
            ),
            valid_json.replace(r#""model":"Example SSD 1TB""#, r#""model":null"#),
            valid_json.replace(r#""pass":true"#, r#""pass":null"#),
            r#"{"drive":{"v":1,"g":1,"id":"76d4f8102b90","node":"sda","bus":"sata","kind":"hdd","state":"ok","src":"smartctl","age":1,"m":[true,42,null,null,null,null,null,null,null,null]}}"#.to_owned(),
            format!("{valid_json}\n\n"),
            format!("{valid_json}\r\n"),
        ] {
            assert!(Frame::parse(bad.as_bytes()).is_none(), "should reject: {bad}");
        }

        // Exact 958-byte summary + LF passes; 959-byte summary is rejected.
        let base_sum = r#"{"drives":{"v":1,"g":1,"n":0,"state":"ok"}}"#;
        let pad_958 = format!("{}{}", " ".repeat(MAX_PAYLOAD - base_sum.len()), base_sum);
        assert_eq!(pad_958.len(), MAX_PAYLOAD);
        assert!(Frame::parse(pad_958.as_bytes()).is_some());
        assert!(Frame::parse(format!("{pad_958}\n").as_bytes()).is_some());
        let pad_959 = format!(" {pad_958}");
        assert_eq!(pad_959.len(), MAX_PAYLOAD + 1);
        assert!(Frame::parse(pad_959.as_bytes()).is_none());
        assert!(Frame::parse(format!("{pad_959}\n").as_bytes()).is_none());

        // `is_envelope` intercepts malformed nested values like `1e400`.
        let hostile = r#"{"drive":{"x":1e400},"cpu":9,"memory":[3,4],"swap":[0,0],"root":[5,8],"network":[1,2],"disk":null,"load":[1,2,3],"agents":[0,0,0,0,0,0,0,0]}"#;
        assert!(is_envelope(hostile.as_bytes()));
        assert!(Frame::parse(hostile.as_bytes()).is_none());

        // Bad version.
        let mut bad = valid.clone();
        bad.v = 2;
        assert!(Frame::parse(encode(&bad, 2).as_bytes()).is_none());

        // Bad id, node, model, sn, cap, flags, temp, written.
        for bad_id in ["76D4F8102B90", "76d4f8102b9", "76d4f8102b9g", ""] {
            let mut b = valid.clone();
            b.id = bad_id.into();
            assert!(Frame::parse(encode(&b, 2).as_bytes()).is_none(), "{bad_id}");
        }
        for bad_node in ["", "a/b", "a b", "0123456789abcdefg"] {
            let mut b = valid.clone();
            b.node = bad_node.into();
            assert!(
                Frame::parse(encode(&b, 2).as_bytes()).is_none(),
                "{bad_node}"
            );
        }
        let mut b = valid.clone();
        b.model = Some("a".repeat(MAX_MODEL_LEN + 1));
        assert!(Frame::parse(encode(&b, 2).as_bytes()).is_none());
        let mut b = valid.clone();
        b.model = Some("bad\x01model".into());
        assert!(Frame::parse(encode(&b, 2).as_bytes()).is_none());
        let mut b = valid.clone();
        b.sn = Some("12345".into());
        assert!(Frame::parse(encode(&b, 2).as_bytes()).is_none());
        let mut b = valid.clone();
        b.sn = Some("12-4".into());
        assert!(Frame::parse(encode(&b, 2).as_bytes()).is_none());
        let mut b = valid.clone();
        b.cap = Some(0);
        assert!(Frame::parse(encode(&b, 2).as_bytes()).is_none());
        let mut b = valid.clone();
        b.cap = Some(MAX_SAFE_INT + 1);
        assert!(Frame::parse(encode(&b, 2).as_bytes()).is_none());
        let mut b = valid.clone();
        b.flags = Some(0x01);
        assert!(Frame::parse(encode(&b, 2).as_bytes()).is_none());
        let mut b = valid.clone();
        b.m.as_mut().unwrap().temp = Some(151.0);
        assert!(Frame::parse(encode(&b, 2).as_bytes()).is_none());
        let mut b = valid.clone();
        b.m.as_mut().unwrap().temp = Some(-41.0);
        assert!(Frame::parse(encode(&b, 2).as_bytes()).is_none());
        let mut b = valid.clone();
        b.m.as_mut().unwrap().written = Some(-1.0);
        assert!(Frame::parse(encode(&b, 2).as_bytes()).is_none());

        // Bad mounts: "/", duplicate, C0 and C1 control chars, relative, bad Windows path.
        for bad_mounts in [
            vec!["/".into()],
            vec!["/boot".into(), "/boot".into()],
            vec!["/mnt/\x07bad".into()],
            vec!["/mnt/\u{0085}c1".into()],
            vec!["relative".into()],
            vec!["C:/".into()],
        ] {
            let mut b = valid.clone();
            b.mounts = bad_mounts.clone();
            assert!(
                Frame::parse(encode(&b, 2).as_bytes()).is_none(),
                "{bad_mounts:?}"
            );
        }
        let mut win = valid.clone();
        win.mounts = vec!["D:\\".into()];
        assert!(Frame::parse(encode(&win, 2).as_bytes()).is_some());

        let over_age = valid_json.replace(r#""age":2"#, r#""age":1801"#);
        assert!(Frame::parse(over_age.as_bytes()).is_none());

        assert!(
            Frame::parse(r#"{"drives":{"v":1,"g":1,"n":17,"state":"ok"}}"#.as_bytes()).is_none()
        );
        assert!(
            Frame::parse(r#"{"drives":{"v":1,"g":1,"n":0,"state":"disabled"}}"#.as_bytes())
                .is_none()
        );
        assert!(
            Frame::parse(r#"{"drives":{"v":1,"g":1,"n":0,"state":"error"}}"#.as_bytes()).is_none()
        );
    }

    #[test]
    fn asleep_and_unavailable_carry_no_metrics() {
        let mut asleep = sample_drive("76d4f8102b90", 1);
        asleep.state = DriveState::Asleep;
        asleep.reason = None;
        assert!(Frame::parse(encode(&asleep, 2).as_bytes()).is_none());
        asleep.m = None;
        assert!(Frame::parse(encode(&asleep, 2).as_bytes()).is_some());

        let mut unavail = sample_drive("76d4f8102b90", 1);
        unavail.state = DriveState::Unavailable;
        unavail.reason = Some(Reason::Timeout);
        assert!(Frame::parse(encode(&unavail, 2).as_bytes()).is_none());
        unavail.m = None;
        assert!(Frame::parse(encode(&unavail, 2).as_bytes()).is_some());
        unavail.reason = None;
        assert!(Frame::parse(encode(&unavail, 2).as_bytes()).is_none());
    }

    #[test]
    fn tracker_declares_once_and_publishes_nulls_for_absent_metrics() {
        let mut t = Tracker::new();
        t.on_host_report();
        let rec = sample_drive("76d4f8102b90", 1);
        let first = t.on_frame(&Frame::Drive(Box::new(rec.clone())));
        assert_eq!(first.extend_ids, vec!["76d4f8102b90"]);
        assert_eq!(first.observations.len(), 11);
        assert!(first.observations.iter().any(|o| {
            o.capability == "x.host.drive-76d4f8102b90-reallocated" && o.value == CapValue::Null
        }));
        assert!(first.observations.iter().any(|o| {
            o.capability == "x.host.drive-76d4f8102b90-temperature"
                && o.value == CapValue::Float(42.0)
        }));

        let second = t.on_frame(&Frame::Drive(Box::new(rec)));
        assert!(second.extend_ids.is_empty());
        assert_eq!(second.observations.len(), 11);
    }

    #[test]
    fn summary_retires_only_on_matching_count() {
        let mut t = Tracker::new();
        t.on_host_report();
        let a = sample_drive("aaaaaaaaaaaa", 1);
        let b = sample_drive("bbbbbbbbbbbb", 1);
        t.on_frame(&Frame::Drive(Box::new(a.clone())));
        t.on_frame(&Frame::Drive(Box::new(b)));
        let s1 = t.on_frame(&Frame::Summary(DrivesSummary {
            v: 1,
            g: 1,
            n: 2,
            state: ScanState::Ok,
            reason: None,
            more: None,
        }));
        assert_eq!(s1.observations.len(), 1);
        assert_eq!(s1.timer, Some(TimerAction::Set(WATCHDOG_BASE_MS - 2_000)));

        let mut a2 = a.clone();
        a2.g = 2;
        a2.age = 10;
        t.on_frame(&Frame::Drive(Box::new(a2)));
        let mismatch = t.on_frame(&Frame::Summary(DrivesSummary {
            v: 1,
            g: 2,
            n: 2,
            state: ScanState::Ok,
            reason: None,
            more: None,
        }));
        assert_eq!(mismatch.observations.len(), 1);

        let matched = t.on_frame(&Frame::Summary(DrivesSummary {
            v: 1,
            g: 2,
            n: 1,
            state: ScanState::Ok,
            reason: None,
            more: None,
        }));
        assert_eq!(matched.observations.len(), 12);
        let nulled_caps: BTreeSet<&str> = matched
            .observations
            .iter()
            .filter(|o| o.value == CapValue::Null)
            .map(|o| o.capability.as_str())
            .collect();
        let expected_b: BTreeSet<String> = SUFFIXES
            .iter()
            .map(|s| capability_id("bbbbbbbbbbbb", s.suffix))
            .collect();
        assert_eq!(nulled_caps, expected_b.iter().map(String::as_str).collect());
        assert_eq!(
            matched.timer,
            Some(TimerAction::Set(WATCHDOG_BASE_MS - 10_000))
        );
    }

    #[test]
    fn error_summary_retires_nothing() {
        let mut t = Tracker::new();
        t.on_host_report();
        t.on_frame(&Frame::Drive(Box::new(sample_drive("aaaaaaaaaaaa", 1))));
        let err = t.on_frame(&Frame::Summary(DrivesSummary {
            v: 1,
            g: 2,
            n: 0,
            state: ScanState::Error,
            reason: Some(Reason::Timeout),
            more: None,
        }));
        assert_eq!(err.observations.len(), 1);
        assert_eq!(err.observations[0].capability, DRIVE_SCAN_CAP);
        assert!(err.timer.is_none());
    }

    #[test]
    fn asleep_leaves_metrics_untouched() {
        let mut t = Tracker::new();
        t.on_host_report();
        let mut rec = sample_drive("aaaaaaaaaaaa", 1);
        t.on_frame(&Frame::Drive(Box::new(rec.clone())));
        rec.g = 2;
        rec.state = DriveState::Asleep;
        rec.m = None;
        let asleep_out = t.on_frame(&Frame::Drive(Box::new(rec)));
        assert!(asleep_out.extend_ids.is_empty());
        assert_eq!(asleep_out.observations.len(), 1);
        assert_eq!(
            asleep_out.observations[0].capability,
            "x.host.drive-aaaaaaaaaaaa-info"
        );
    }

    #[test]
    fn offline_and_watchdog_clear_everything() {
        let mut t = Tracker::new();
        assert!(t.on_offline().observations.is_empty());

        t.on_host_report();
        t.on_frame(&Frame::Drive(Box::new(sample_drive("aaaaaaaaaaaa", 1))));
        let wd = t.on_watchdog();
        assert_eq!(wd.observations.len(), 12);
        assert!(wd.observations.iter().all(|o| o.value == CapValue::Null));

        let again = t.on_frame(&Frame::Drive(Box::new(sample_drive("aaaaaaaaaaaa", 2))));
        assert!(again.extend_ids.is_empty());
        assert_eq!(again.observations.len(), 11);

        let off = t.on_offline();
        assert_eq!(off.observations.len(), 12);
        assert_eq!(off.timer, Some(TimerAction::Cancel));
        assert!(t.on_offline().observations.is_empty());
    }

    #[test]
    fn frames_before_a_host_report_are_ignored() {
        let mut t = Tracker::new();
        let out = t.on_frame(&Frame::Drive(Box::new(sample_drive("aaaaaaaaaaaa", 1))));
        assert!(out.extend_ids.is_empty() && out.observations.is_empty());
        let sum = t.on_frame(&Frame::Summary(DrivesSummary {
            v: 1,
            g: 1,
            n: 0,
            state: ScanState::Ok,
            reason: None,
            more: None,
        }));
        assert!(sum.observations.is_empty() && sum.timer.is_none());
    }

    #[test]
    fn known_ids_are_capped_at_32() {
        let mut t = Tracker::new();
        t.on_host_report();
        for i in 0..MAX_TRACKED_DRIVES {
            let id = format!("{i:012x}");
            let out = t.on_frame(&Frame::Drive(Box::new(sample_drive(&id, 1))));
            assert_eq!(out.extend_ids, vec![id]);
        }
        // 33rd ID dropped and marks next summary more=true.
        let overflow = t.on_frame(&Frame::Drive(Box::new(sample_drive("ffffffffffff", 1))));
        assert!(overflow.extend_ids.is_empty());
        assert!(overflow.observations.is_empty());

        // Known ID reappearing after overflow still updates cleanly without re-extending.
        let existing = t.on_frame(&Frame::Drive(Box::new(sample_drive("000000000000", 2))));
        assert!(existing.extend_ids.is_empty());
        assert_eq!(existing.observations.len(), 11);

        let sum = t.on_frame(&Frame::Summary(DrivesSummary {
            v: 1,
            g: 1,
            n: 16,
            state: ScanState::Ok,
            reason: None,
            more: None,
        }));
        let CapValue::Text(scan) = &sum.observations.last().unwrap().value else {
            panic!("expected scan text");
        };
        assert!(scan.contains(r#""more":true"#), "{scan}");

        // Full 32-drive clear emits all 32 * 11 + 1 = 353 nulls.
        let off = t.on_offline();
        assert_eq!(off.observations.len(), MAX_TRACKED_DRIVES * 11 + 1);
        assert!(off.observations.iter().all(|o| o.value == CapValue::Null));
    }

    // --- Property tests (section 8.2 + formal verification hardening) ---

    fn arb_bus() -> impl Strategy<Value = Bus> {
        prop_oneof![
            Just(Bus::Nvme),
            Just(Bus::Sata),
            Just(Bus::Sas),
            Just(Bus::Usb),
            Just(Bus::Mmc),
            Just(Bus::Virtual),
            Just(Bus::Other),
        ]
    }

    fn arb_kind() -> impl Strategy<Value = Kind> {
        prop_oneof![Just(Kind::Ssd), Just(Kind::Hdd), Just(Kind::Unknown)]
    }

    fn arb_reason() -> impl Strategy<Value = Reason> {
        prop_oneof![
            Just(Reason::ToolMissing),
            Just(Reason::ToolIncompatible),
            Just(Reason::Permission),
            Just(Reason::Unsupported),
            Just(Reason::Timeout),
            Just(Reason::Invalid),
            Just(Reason::ExportStale),
            Just(Reason::ExportMismatch),
        ]
    }

    fn arb_source() -> impl Strategy<Value = Source> {
        prop_oneof![
            Just(Source::Smartctl),
            Just(Source::Export),
            Just(Source::Sysfs),
            Just(Source::Diskutil),
            Just(Source::Windows),
            Just(Source::None),
        ]
    }

    fn arb_os() -> impl Strategy<Value = OsVerdict> {
        prop_oneof![
            Just(OsVerdict::Verified),
            Just(OsVerdict::Failing),
            Just(OsVerdict::Healthy),
            Just(OsVerdict::Warning),
            Just(OsVerdict::Unhealthy),
        ]
    }

    fn arb_metrics() -> impl Strategy<Value = Metrics> {
        (
            prop::option::of(any::<bool>()),
            prop::option::of((-4000i32..=15000i32).prop_map(|t| f64::from(t) / 100.0)),
            prop::option::of(any::<u8>()),
            prop::option::of(any::<u32>()),
            prop::option::of(any::<u32>()),
            prop::option::of(any::<u32>()),
            prop::option::of(0u64..=MAX_SAFE_INT),
            prop::option::of(any::<u8>()),
            prop::option::of(0u64..=MAX_SAFE_INT),
            prop::option::of((0u64..=100_000_000_000u64).prop_map(|v| (v as f64) * 512_000.0)),
        )
            .prop_map(
                |(pass, temp, wear, realloc, pending, uncorr, media, crit, hours, written)| {
                    Metrics {
                        pass,
                        temp,
                        wear,
                        realloc,
                        pending,
                        uncorr,
                        media,
                        crit,
                        hours,
                        written,
                    }
                },
            )
    }

    fn arb_mount() -> impl Strategy<Value = String> {
        prop_oneof![
            "[a-zA-Z0-9_.\"-\\\\]{1,120}".prop_map(|s| format!("/{s}")),
            // Multibyte UTF-8 mount paths within MAX_MOUNT_LEN bytes.
            "[a-z]{1,12}".prop_map(|s| format!("/mnt/数据-{s}-备份")),
            "[A-Z]".prop_map(|c| format!("{c}:\\")),
        ]
    }

    fn arb_drive_record() -> impl Strategy<Value = DriveRecord> {
        (
            (
                any::<u32>(),
                "[0-9a-f]{12}",
                "[A-Za-z0-9._-]{1,16}",
                prop::option::of("[ -~]{1,40}"),
                prop::option::of("[A-Za-z0-9]{1,4}"),
                arb_bus(),
                arb_kind(),
                prop::option::of(1u64..=MAX_SAFE_INT),
            ),
            (
                prop_oneof![
                    Just(DriveState::Ok),
                    Just(DriveState::Partial),
                    Just(DriveState::Asleep),
                    Just(DriveState::Unavailable),
                ],
                arb_reason(),
                arb_source(),
                prop::option::of(arb_os()),
                prop::option::of((0u8..=31u8).prop_map(|b| b << 3)),
                prop::option::of(any::<bool>()),
                0u32..=MAX_AGE_SECS,
                prop::option::of(any::<bool>()),
                prop::collection::vec(arb_mount(), 0..=MAX_MOUNTS),
                prop::option::of(any::<bool>()),
                prop::option::of(arb_metrics()),
            ),
        )
            .prop_map(
                |(
                    (g, id, node, model, sn, bus, kind, cap),
                    (state, reason_val, src, os, flags, weak, age, root, raw_mounts, more, m_val),
                )| {
                    let mut seen = HashSet::new();
                    let mounts: Vec<String> = raw_mounts
                        .into_iter()
                        .filter(|m| is_valid_mount(m) && seen.insert(m.clone()))
                        .collect();
                    let (reason, m) = match state {
                        DriveState::Ok => (None, m_val),
                        DriveState::Partial => (Some(reason_val), m_val),
                        DriveState::Asleep => (None, None),
                        DriveState::Unavailable => (Some(reason_val), None),
                    };
                    DriveRecord {
                        v: 1,
                        g,
                        id,
                        node,
                        model,
                        sn,
                        bus,
                        kind,
                        cap,
                        state,
                        reason,
                        src,
                        os,
                        flags,
                        weak,
                        age,
                        root,
                        mounts,
                        more,
                        m,
                    }
                },
            )
    }

    proptest! {
        #[test]
        fn prop_encode_never_exceeds_958(rec in arb_drive_record(), age in 0u32..=5000u32) {
            prop_assert!(rec.is_valid());
            let wire = encode(&rec, age);
            prop_assert!(wire.len() <= MAX_PAYLOAD, "len {} > {}", wire.len(), MAX_PAYLOAD);
            prop_assert!(!wire.contains('\n'));
            let Frame::Drive(decoded) = Frame::parse(wire.as_bytes()).expect("must decode") else {
                prop_assert!(false, "expected Drive frame");
                unreachable!();
            };
            prop_assert!(build_info_json(&decoded).len() <= MAX_INFO_BYTES);
        }

        #[test]
        fn prop_decode_encode_round_trip(rec in arb_drive_record(), age in 0u32..=2400u32) {
            let wire = encode(&rec, age);
            let Frame::Drive(decoded) = Frame::parse(wire.as_bytes()).expect("valid wire") else {
                prop_assert!(false, "expected Drive frame");
                unreachable!();
            };
            let clamped_age = age.min(MAX_AGE_SECS);
            let mut expected = rec.clone();
            expected.age = clamped_age;
            // Prefix of mounts preserved; if trimmed, `more` must be Some(true).
            prop_assert!(decoded.mounts.len() <= expected.mounts.len());
            prop_assert_eq!(&decoded.mounts[..], &expected.mounts[..decoded.mounts.len()]);
            if decoded.mounts.len() < expected.mounts.len() {
                prop_assert_eq!(decoded.more, Some(true));
                // Adding one more mount back would have exceeded MAX_PAYLOAD.
                let mut plus_one = (*decoded).clone();
                plus_one.mounts.push(expected.mounts[decoded.mounts.len()].clone());
                let check = serde_json::to_string(&DriveEnvelope { drive: &plus_one }).unwrap();
                prop_assert!(check.len() > MAX_PAYLOAD);
            } else {
                prop_assert_eq!(decoded.more, expected.more);
            }
            // All non-mount, non-more fields must match the original record exactly!
            expected.mounts = decoded.mounts.clone();
            expected.more = decoded.more;
            prop_assert_eq!(*decoded, expected);
        }

        #[test]
        fn prop_parse_never_panics_on_arbitrary_bytes(bytes in prop::collection::vec(any::<u8>(), 0..=1024)) {
            let _ = is_envelope(&bytes);
            let _ = Frame::parse(&bytes);
        }

        #[test]
        fn prop_structured_mutations_reach_validators_without_panic(
            rec in arb_drive_record(),
            mut_kind in 0u8..12u8,
            extra_val in prop_oneof![
                Just(serde_json::Value::Null),
                Just(serde_json::json!(99999999999999999u64)),
                Just(serde_json::json!(-9999)),
                Just(serde_json::json!([1, 2, 3])),
                Just(serde_json::json!("bad\u{0085}value")),
                Just(serde_json::json!({"ok": null})),
                Just(serde_json::json!({"nested": true})),
            ],
        ) {
            let wire = encode(&rec, rec.age);
            let mut val: serde_json::Value = serde_json::from_str(&wire).unwrap();
            let key = match mut_kind {
                0 => "v",
                1 => "id",
                2 => "node",
                3 => "model",
                4 => "sn",
                5 => "cap",
                6 => "state",
                7 => "reason",
                8 => "flags",
                9 => "age",
                10 => "mounts",
                _ => "unknown_extra_field",
            };
            val["drive"][key] = extra_val;
            let mutated = serde_json::to_vec(&val).unwrap();
            let _ = is_envelope(&mutated);
            if let Some(Frame::Drive(parsed)) = Frame::parse(&mutated) {
                prop_assert!(parsed.is_valid());
            }
        }
    }

    #[derive(Clone, Debug)]
    enum Step {
        HostReport,
        Offline,
        Watchdog,
        Drive {
            idx: usize,
            g: u32,
            state_kind: u8, // 0=Ok, 1=Partial, 2=Asleep, 3=Unavailable
            age: u32,
            temp: Option<f64>,
        },
        SummaryOk {
            g: u32,
            n: u8,
        },
        SummaryError {
            g: u32,
        },
        SummaryDisabled,
    }

    fn arb_step() -> impl Strategy<Value = Step> {
        prop_oneof![
            Just(Step::HostReport),
            Just(Step::Offline),
            Just(Step::Watchdog),
            (
                0usize..4,
                1u32..=4,
                0u8..4,
                prop_oneof![Just(0u32), Just(1800u32), 1u32..1800u32],
                prop::option::of((200i32..800i32).prop_map(|t| f64::from(t) / 10.0)),
            )
                .prop_map(|(idx, g, state_kind, age, temp)| Step::Drive {
                    idx,
                    g,
                    state_kind,
                    age,
                    temp,
                }),
            (1u32..=4, 0u8..=4).prop_map(|(g, n)| Step::SummaryOk { g, n }),
            (1u32..=4).prop_map(|g| Step::SummaryError { g }),
            Just(Step::SummaryDisabled),
        ]
    }

    proptest! {
        #[test]
        fn prop_tracker_matches_reference_model(steps in prop::collection::vec(arb_step(), 1..=80)) {
            let ids = [
                "aaaaaaaaaaaa",
                "bbbbbbbbbbbb",
                "cccccccccccc",
                "dddddddddddd",
            ];
            let mut tracker = Tracker::new();

            // Value-map reference oracle: tracks actual published value of every capability!
            let mut host_live = false;
            let mut declared: BTreeSet<String> = BTreeSet::new();
            let mut published: BTreeMap<String, CapValue> = BTreeMap::new();
            let mut live = [false; 4];
            let mut gen_of = [0u32; 4];
            let mut age_of = [0u32; 4];
            let mut scan_set = false;

            let fold = |out: &TrackerOutput,
                        declared: &mut BTreeSet<String>,
                        published: &mut BTreeMap<String, CapValue>| -> Result<(), TestCaseError> {
                for id in &out.extend_ids {
                    prop_assert!(declared.insert(id.clone()), "duplicate extend for {id}");
                }
                for obs in &out.observations {
                    if obs.capability != DRIVE_SCAN_CAP {
                        let id_part = obs
                            .capability
                            .strip_prefix("x.host.drive-")
                            .and_then(|s| s.get(..12))
                            .unwrap_or("");
                        prop_assert!(declared.contains(id_part), "published undeclared cap {}", obs.capability);
                    }
                    published.insert(obs.capability.clone(), obs.value.clone());
                }
                Ok(())
            };

            for step in steps {
                match step {
                    Step::HostReport => {
                        host_live = true;
                        tracker.on_host_report();
                    }
                    Step::Offline => {
                        host_live = false;
                        let out = tracker.on_offline();
                        let had_anything = live.iter().any(|&v| v) || scan_set;
                        if !had_anything {
                            prop_assert!(out.observations.is_empty() && out.timer.is_none());
                        } else {
                            prop_assert_eq!(out.timer, Some(TimerAction::Cancel));
                            fold(&out, &mut declared, &mut published)?;
                            // Every capability in published map must now be Null.
                            for (cap, val) in &published {
                                prop_assert_eq!(val, &CapValue::Null, "offline left {} non-null", cap);
                            }
                        }
                        live = [false; 4];
                        scan_set = false;
                    }
                    Step::Watchdog => {
                        let out = tracker.on_watchdog();
                        let had_anything = live.iter().any(|&v| v) || scan_set;
                        if !had_anything {
                            prop_assert!(out.observations.is_empty());
                        } else {
                            fold(&out, &mut declared, &mut published)?;
                            for (cap, val) in &published {
                                prop_assert_eq!(val, &CapValue::Null, "watchdog left {} non-null", cap);
                            }
                        }
                        live = [false; 4];
                        scan_set = false;
                    }
                    Step::Drive { idx, g, state_kind, age, temp } => {
                        let id = ids[idx];
                        let mut rec = sample_drive(id, g);
                        rec.age = age;
                        match state_kind {
                            0 => {
                                rec.state = DriveState::Ok;
                                rec.reason = None;
                                rec.m = Some(Metrics { pass: Some(true), temp, ..Metrics::default() });
                            }
                            1 => {
                                rec.state = DriveState::Partial;
                                rec.reason = Some(Reason::Permission);
                                rec.m = temp.map(|t| Metrics { temp: Some(t), ..Metrics::default() });
                            }
                            2 => {
                                rec.state = DriveState::Asleep;
                                rec.reason = None;
                                rec.m = None;
                            }
                            _ => {
                                rec.state = DriveState::Unavailable;
                                rec.reason = Some(Reason::Timeout);
                                rec.m = None;
                            }
                        }
                        let before_metrics: Vec<Option<CapValue>> = SUFFIXES[1..]
                            .iter()
                            .map(|s| published.get(&capability_id(id, s.suffix)).cloned())
                            .collect();
                        let out = tracker.on_frame(&Frame::Drive(Box::new(rec.clone())));
                        if !host_live {
                            prop_assert!(out.extend_ids.is_empty() && out.observations.is_empty() && out.timer.is_none());
                        } else {
                            let expected_ext = !declared.contains(id);
                            prop_assert_eq!(!out.extend_ids.is_empty(), expected_ext);
                            fold(&out, &mut declared, &mut published)?;
                            live[idx] = true;
                            gen_of[idx] = g;
                            age_of[idx] = age;
                            prop_assert_eq!(
                                published.get(&capability_id(id, "info")),
                                Some(&CapValue::Text(build_info_json(&rec)))
                            );
                            if state_kind == 2 {
                                // Asleep leaves all 10 metrics untouched.
                                let after_metrics: Vec<Option<CapValue>> = SUFFIXES[1..]
                                    .iter()
                                    .map(|s| published.get(&capability_id(id, s.suffix)).cloned())
                                    .collect();
                                prop_assert_eq!(after_metrics, before_metrics);
                            } else if state_kind == 3 {
                                // Unavailable nulls all 10 metrics.
                                for s in &SUFFIXES[1..] {
                                    prop_assert_eq!(
                                        published.get(&capability_id(id, s.suffix)),
                                        Some(&CapValue::Null)
                                    );
                                }
                            } else {
                                // Ok/Partial sets temperature to Float or Null.
                                let expected_temp = temp.map_or(CapValue::Null, CapValue::Float);
                                prop_assert_eq!(
                                    published.get(&capability_id(id, "temperature")),
                                    Some(&expected_temp)
                                );
                            }
                        }
                    }
                    Step::SummaryOk { g, n } => {
                        let out = tracker.on_frame(&Frame::Summary(DrivesSummary {
                            v: 1,
                            g,
                            n,
                            state: ScanState::Ok,
                            reason: None,
                            more: None,
                        }));
                        if !host_live {
                            prop_assert!(out.observations.is_empty() && out.timer.is_none());
                        } else {
                            let matching = (0..4).filter(|&i| live[i] && gen_of[i] == g).count();
                            let mut retired_ids = Vec::new();
                            if matching == usize::from(n) {
                                for i in 0..4 {
                                    if live[i] && gen_of[i] != g {
                                        live[i] = false;
                                        retired_ids.push(ids[i]);
                                    }
                                }
                            }
                            let max_age = (0..4)
                                .filter(|&i| live[i] && gen_of[i] == g)
                                .map(|i| age_of[i])
                                .max()
                                .unwrap_or(0);
                            prop_assert_eq!(
                                out.timer,
                                Some(TimerAction::Set(WATCHDOG_BASE_MS.saturating_sub(max_age * 1_000)))
                            );
                            fold(&out, &mut declared, &mut published)?;
                            scan_set = true;
                            for rid in retired_ids {
                                for s in SUFFIXES {
                                    prop_assert_eq!(
                                        published.get(&capability_id(rid, s.suffix)),
                                        Some(&CapValue::Null),
                                        "retired {} suffix {} must be null",
                                        rid,
                                        s.suffix
                                    );
                                }
                            }
                            for i in 0..4 {
                                if live[i] {
                                    prop_assert!(
                                        matches!(published.get(&capability_id(ids[i], "info")), Some(CapValue::Text(_))),
                                        "live {} info must remain Text",
                                        ids[i]
                                    );
                                }
                            }
                        }
                    }
                    Step::SummaryError { g } => {
                        let out = tracker.on_frame(&Frame::Summary(DrivesSummary {
                            v: 1,
                            g,
                            n: 0,
                            state: ScanState::Error,
                            reason: Some(Reason::Timeout),
                            more: None,
                        }));
                        if !host_live {
                            prop_assert!(out.observations.is_empty());
                        } else {
                            prop_assert_eq!(out.observations.len(), 1);
                            prop_assert_eq!(&out.observations[0].capability, DRIVE_SCAN_CAP);
                            prop_assert!(out.timer.is_none());
                            fold(&out, &mut declared, &mut published)?;
                            scan_set = true;
                        }
                    }
                    Step::SummaryDisabled => {
                        let out = tracker.on_frame(&Frame::Summary(DrivesSummary {
                            v: 1,
                            g: 0,
                            n: 0,
                            state: ScanState::Disabled,
                            reason: None,
                            more: None,
                        }));
                        if !host_live {
                            prop_assert!(out.observations.is_empty());
                        } else {
                            prop_assert_eq!(out.timer, Some(TimerAction::Cancel));
                            fold(&out, &mut declared, &mut published)?;
                            for (cap, val) in &published {
                                if cap == DRIVE_SCAN_CAP {
                                    prop_assert!(matches!(val, CapValue::Text(s) if s.contains("\"disabled\"")));
                                } else {
                                    prop_assert_eq!(val, &CapValue::Null, "disabled left {} non-null", cap);
                                }
                            }
                            live = [false; 4];
                            scan_set = true;
                        }
                    }
                }
            }
        }
    }
}
