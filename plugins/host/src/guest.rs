#![allow(unsafe_code)] // generated WIT bindings

use super::agent::{self, AgentInfo};
use super::conol::{ConolReportV1, Counts, HARNESSES, SLOTS};
use super::drive::{
    self, CapType, CapValue, DRIVE_SCAN_CAP, STORAGE_ENDPOINT, SUFFIXES, TimerAction, Tracker,
    TrackerOutput,
};
use super::gpu::{
    ObsValue, SpecType, TimerAction as GpuTimerAction, Tracker as GpuTracker,
    TrackerOutput as GpuTrackerOutput,
};
use super::{IncomingLine, KINDS, Report, route_serial_line};
use std::cell::{Cell, RefCell};
use std::fmt::Write;

wit_bindgen::generate!({ world: "device-plugin", path: "../../wit" });
use exports::penatia::plugin::plugin::Guest;
use penatia::plugin::types::*;
use penatia::plugin::{clock, emit, serial, timer};

const DEVICE: &str = "host";
const WATCHDOG: u32 = 1;
const CONOL_WATCHDOG: u32 = 2;
const DRIVE_WATCHDOG: u32 = 3;
const GPU_WATCHDOG: u32 = 4;
/// Each record type is stale after this long without a valid one.
const EXPIRY_MS: u32 = 25_000;
const PROCESSOR_ENDPOINT: u16 = 1;
const STORAGE: u16 = 4;
const AGENTS_ENDPOINT: u16 = 5;

thread_local! {
    static MOUNTS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static PORT: Cell<Option<u32>> = const { Cell::new(None) };
    /// Conol values were reported since they were last cleared.
    static CONOL_SET: Cell<bool> = const { Cell::new(false) };
    static DRIVES: RefCell<Tracker> = RefCell::new(Tracker::new());
    static GPU: RefCell<GpuTracker> = const { RefCell::new(GpuTracker::new()) };
}

struct Metric {
    space: &'static str,
    name: String,
    unit: Option<&'static str>,
    value_type: ValueType,
    value: Value,
}

impl Metric {
    fn id(&self) -> CapabilityId {
        CapabilityId::Extension(format!("x.{}.{}", self.space, self.name))
    }

    fn declare(&self) -> CapabilityDecl {
        let mut access = Access::READABLE | Access::REPORTABLE;
        if matches!(self.value, Value::Null) {
            access = access | Access::NULLABLE;
        }
        CapabilityDecl {
            id: self.id(),
            value_type: self.value_type,
            access,
            unit: self.unit.map(str::to_owned),
            min: match self.value_type {
                ValueType::Text => None,
                _ if self.name == "cpu-count" => Some(1.0),
                _ => Some(0.0),
            },
            max: (self.unit == Some("%")).then_some(100.0),
            fidelity: Fidelity::Reported,
        }
    }
}

fn number(name: &str, unit: &'static str, value: f64) -> Metric {
    Metric {
        space: "host",
        name: name.into(),
        unit: (!unit.is_empty()).then_some(unit),
        value_type: ValueType::Number,
        value: Value::Number(value),
    }
}

fn count(name: String, value: i64) -> Metric {
    Metric {
        space: "host",
        name,
        unit: None,
        value_type: ValueType::Integer,
        value: Value::Integer(value),
    }
}

fn text(name: &str, value: Option<&str>) -> Metric {
    Metric {
        space: "host",
        name: name.into(),
        unit: None,
        value_type: ValueType::Text,
        value: value.map_or(Value::Null, |s| Value::Text(s.to_owned())),
    }
}

// One mapping for both init declarations and live readings. Endpoint numbers
// and names are persistent identifiers for the registry and telemetry.
fn groups(r: &Report) -> [(u16, &'static str, Vec<Metric>); 5] {
    let [used, total] = r.memory;
    let [free, capacity] = r.root;
    let mut agents = vec![count(
        "agents".into(),
        r.agents.iter().copied().map(i64::from).sum(),
    )];
    for (kind, n) in KINDS.into_iter().zip(r.agents) {
        agents.push(count(format!("agents-{kind}"), n.into()));
    }
    let disk_rate = |name: &str, i: usize| Metric {
        space: "host",
        name: name.into(),
        unit: Some("B/s"),
        value_type: ValueType::Number,
        value: r
            .disk
            .map_or(Value::Null, |rates| Value::Number(rates[i] as f64)),
    };
    [
        (
            1,
            "Processor",
            vec![
                number("cpu-percent", "%", r.cpu.into()),
                number("load-1", "", r.load[0]),
                number("load-5", "", r.load[1]),
                number("load-15", "", r.load[2]),
                Metric {
                    space: "host",
                    name: "cpu-count".into(),
                    unit: None,
                    value_type: ValueType::Integer,
                    value: r
                        .cpu_count
                        .map_or(Value::Null, |n| Value::Integer(n.get().into())),
                },
                text("cpu-model", r.cpu_model.as_deref()),
                text("os-version", r.os_version.as_deref()),
            ],
        ),
        (
            2,
            "Memory and swap",
            vec![
                number(
                    "memory-percent",
                    "%",
                    used as f64 * 100.0 / total.max(1) as f64,
                ),
                number("memory-used", "B", used as f64),
                number("memory-total", "B", total as f64),
                number("swap-used", "B", r.swap[0] as f64),
                number("swap-total", "B", r.swap[1] as f64),
            ],
        ),
        (
            3,
            "Network and disk I/O",
            vec![
                number("network-rx", "B/s", r.network[0] as f64),
                number("network-tx", "B/s", r.network[1] as f64),
                disk_rate("disk-read", 0),
                disk_rate("disk-write", 1),
            ],
        ),
        (
            STORAGE,
            "Root volume · /",
            vec![
                number("disk-free", "B", free as f64),
                number("disk-used", "B", (capacity - free) as f64),
                number("disk-total", "B", capacity as f64),
            ],
        ),
        (AGENTS_ENDPOINT, "Coding agent processes", agents),
    ]
}

// Retain simple names like disk-data. Escape every other UTF-8 byte,
// including the escape character, so similar paths never share history.
fn disk_prefix(path: &str) -> String {
    let mut name = String::from("disk-");
    for b in path.strip_prefix('/').unwrap_or(path).bytes() {
        if b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' {
            name.push(char::from(b));
        } else {
            write!(name, "_{b:02x}").unwrap();
        }
    }
    name
}

fn volume_metrics(path: &str, space: Option<[u64; 2]>) -> Vec<Metric> {
    let prefix = disk_prefix(path);
    let [free, total] = space.unwrap_or_default();
    let mut metrics = vec![
        text(&format!("{prefix}-mount"), space.map(|_| path)),
        number(&format!("{prefix}-free"), "B", free as f64),
        number(&format!("{prefix}-used"), "B", (total - free) as f64),
        number(&format!("{prefix}-total"), "B", total as f64),
    ];
    if space.is_none() {
        for m in &mut metrics {
            m.value = Value::Null;
        }
    }
    metrics
}

fn observe_volumes(report: &Report, effects: &mut Vec<Effect>) {
    MOUNTS.with_borrow_mut(|previous| {
        let mut declarations = Vec::new();
        let mut current = Vec::new();
        let mut push =
            |metrics: Vec<Metric>| effects.extend(metrics.into_iter().map(|m| observe(STORAGE, m)));
        for v in &report.volumes {
            if !previous.contains(&v.mount) {
                declarations.extend(volume_metrics(&v.mount, None).iter().map(Metric::declare));
            }
            current.push(v.mount.clone());
            push(volume_metrics(&v.mount, Some([v.free, v.total])));
        }
        for path in previous.iter().filter(|path| !current.contains(path)) {
            push(volume_metrics(path, None));
        }
        if !declarations.is_empty() {
            emit::extend(DEVICE, STORAGE, &declarations);
        }
        *previous = current;
    });
}

// Declared with, and cleared by, `None`: every value is then null. They extend
// the agents endpoint because a paired device never gains a new endpoint.
fn conol_metrics(report: Option<&ConolReportV1>) -> Vec<Metric> {
    let metric = |name: String, value_type, value: Option<Value>| Metric {
        space: "conol",
        name,
        unit: None,
        value_type,
        value: value.unwrap_or(Value::Null),
    };
    let number = |name: String, n: Option<u32>| {
        metric(
            name,
            ValueType::Integer,
            n.map(|n| Value::Integer(n.into())),
        )
    };
    let working = |c: Counts| c.working.iter().sum();

    let total = report.and_then(ConolReportV1::totals);
    let mut metrics = vec![
        number("working".into(), total.map(working)),
        number("waiting".into(), total.map(|c| c.waiting)),
        number("idle".into(), total.map(|c| c.idle)),
    ];
    for (i, harness) in HARNESSES.into_iter().enumerate() {
        let n = total.map(|c| c.working[i]);
        metrics.push(number(format!("working-{harness}"), n));
    }
    for i in 0..SLOTS {
        let slot = report.and_then(|r| r.slots[i]);
        let counts = slot.and_then(|s| s.counts);
        let by_agent = counts.map(|c| c.working.map(|n| n.to_string()).join(","));
        let text = |name: &str, value: Option<String>| {
            metric(
                format!("env{i}-{name}"),
                ValueType::Text,
                value.map(Value::Text),
            )
        };
        metrics.extend([
            number(format!("env{i}-working"), counts.map(working)),
            number(format!("env{i}-waiting"), counts.map(|c| c.waiting)),
            number(format!("env{i}-idle"), counts.map(|c| c.idle)),
            text("role", slot.map(|s| s.role.into())),
            text("state", slot.map(|s| s.state.into())),
            text("by-agent", by_agent),
        ]);
    }
    metrics
}

// Declared with `None` (all null). Extends endpoint 1 without altering series
// or triggering host/Conol watchdogs. Last-known values survive disconnects.
fn agent_metrics(info: Option<&AgentInfo>) -> Vec<Metric> {
    vec![
        text("agent-version", info.map(|i| i.version.as_str())),
        text("agent-platform", info.map(|i| i.platform.as_str())),
        text("agent-build", info.map(|i| i.build.as_str())),
        text("agent-update-mode", info.map(|i| i.mode)),
        text("agent-update", info.map(|i| i.state)),
        text("agent-update-version", info.and_then(|i| i.to.as_deref())),
        text("agent-update-code", info.and_then(|i| i.code)),
    ]
}

fn observe_agent(info: &AgentInfo) -> Vec<Effect> {
    agent_metrics(Some(info))
        .into_iter()
        .map(|m| observe(PROCESSOR_ENDPOINT, m))
        .collect()
}

fn observe(endpoint: u16, m: Metric) -> Effect {
    Effect::Observe(Observation {
        device: DEVICE.into(),
        endpoint,
        capability: m.id(),
        value: m.value,
        at_unix_ms: None,
    })
}

fn observe_conol(report: Option<&ConolReportV1>) -> Vec<Effect> {
    CONOL_SET.set(report.is_some());
    conol_metrics(report)
        .into_iter()
        .map(|m| observe(AGENTS_ENDPOINT, m))
        .collect()
}

fn drive_scan_decl() -> CapabilityDecl {
    CapabilityDecl {
        id: CapabilityId::Extension(DRIVE_SCAN_CAP.into()),
        value_type: ValueType::Text,
        access: Access::READABLE | Access::REPORTABLE | Access::NULLABLE,
        unit: None,
        min: None,
        max: None,
        fidelity: Fidelity::Reported,
    }
}

fn drive_decls(drive_id: &str) -> Vec<CapabilityDecl> {
    SUFFIXES
        .iter()
        .map(|spec| CapabilityDecl {
            id: CapabilityId::Extension(drive::capability_id(drive_id, spec.suffix)),
            value_type: match spec.value_type {
                CapType::Text => ValueType::Text,
                CapType::Bool => ValueType::Boolean,
                CapType::Int => ValueType::Integer,
                CapType::Float => ValueType::Number,
            },
            access: Access::READABLE | Access::REPORTABLE | Access::NULLABLE,
            unit: spec.unit.map(str::to_owned),
            min: spec.min,
            max: spec.max,
            fidelity: Fidelity::Reported,
        })
        .collect()
}

fn apply_drive(out: TrackerOutput) -> Vec<Effect> {
    for id in &out.extend_ids {
        emit::extend(DEVICE, STORAGE_ENDPOINT, &drive_decls(id));
    }
    match out.timer {
        Some(TimerAction::Set(ms)) => timer::set(DRIVE_WATCHDOG, ms, false),
        Some(TimerAction::Cancel) => timer::cancel(DRIVE_WATCHDOG),
        None => {}
    }
    out.observations
        .into_iter()
        .map(|obs| {
            let value = match obs.value {
                CapValue::Null => Value::Null,
                CapValue::Bool(b) => Value::Boolean(b),
                CapValue::Int(i) => Value::Integer(i),
                CapValue::Float(f) => Value::Number(f),
                CapValue::Text(s) => Value::Text(s),
            };
            Effect::Observe(Observation {
                device: DEVICE.into(),
                endpoint: STORAGE_ENDPOINT,
                capability: CapabilityId::Extension(obs.capability),
                value,
                at_unix_ms: None,
            })
        })
        .collect()
}

fn apply_gpu(out: GpuTrackerOutput) -> Vec<Effect> {
    if !out.extend.is_empty() {
        let access = Access::READABLE | Access::REPORTABLE | Access::NULLABLE;
        let decls: Vec<CapabilityDecl> = out
            .extend
            .into_iter()
            .map(|c| CapabilityDecl {
                id: CapabilityId::Extension(c.id),
                value_type: match c.value_type {
                    SpecType::Text => ValueType::Text,
                    SpecType::Number => ValueType::Number,
                },
                access,
                unit: c.unit.map(str::to_owned),
                min: c.min,
                max: c.max,
                fidelity: Fidelity::Reported,
            })
            .collect();
        emit::extend(DEVICE, PROCESSOR_ENDPOINT, &decls);
    }
    match out.timer {
        GpuTimerAction::Arm(after_ms) => timer::set(GPU_WATCHDOG, after_ms, false),
        GpuTimerAction::Cancel => timer::cancel(GPU_WATCHDOG),
        GpuTimerAction::None => {}
    }
    out.observations
        .into_iter()
        .map(|(id, value)| {
            Effect::Observe(Observation {
                device: DEVICE.into(),
                endpoint: PROCESSOR_ENDPOINT,
                capability: CapabilityId::Extension(id),
                value: match value {
                    ObsValue::Null => Value::Null,
                    ObsValue::Number(n) => Value::Number(n),
                    ObsValue::Text(s) => Value::Text(s),
                },
                at_unix_ms: None,
            })
        })
        .collect()
}

/// The computer is gone, and the session counts with it.
fn offline() -> Vec<Effect> {
    let mut effects = vec![availability(false)];
    if CONOL_SET.get() {
        effects.extend(observe_conol(None));
    }
    let drive_out = DRIVES.with(|t| t.borrow_mut().on_offline());
    effects.extend(apply_drive(drive_out));
    let gpu_out = GPU.with(|t| t.borrow_mut().on_offline());
    effects.extend(apply_gpu(gpu_out));
    effects
}

fn availability(available: bool) -> Effect {
    Effect::Availability(Availability {
        device: DEVICE.into(),
        available,
    })
}

fn open() -> Result<Vec<Effect>, Error> {
    PORT.set(Some(serial::open("session://device", 0)?));
    // Values left by an instance that failed are cleared even if this agent
    // never sends a Conol or GPU record.
    timer::set(CONOL_WATCHDOG, EXPIRY_MS, false);
    let gpu_out = GPU.with(|t| t.borrow_mut().on_open(clock::monotonic_ms()));
    Ok(apply_gpu(gpu_out))
}

struct Host;
impl Guest for Host {
    fn init(_: PluginConfig) -> Result<InitResult, Error> {
        let _ = open()?;
        let endpoints = groups(&Report::default())
            .into_iter()
            .map(|(number, label, mut metrics)| {
                if number == PROCESSOR_ENDPOINT {
                    metrics.push(text("gpu-scan", None));
                    metrics.extend(agent_metrics(None));
                }
                if number == AGENTS_ENDPOINT {
                    metrics.extend(conol_metrics(None));
                }
                let mut capabilities: Vec<CapabilityDecl> =
                    metrics.iter().map(Metric::declare).collect();
                if number == STORAGE_ENDPOINT {
                    capabilities.push(drive_scan_decl());
                }
                EndpointDecl {
                    number,
                    label: label.into(),
                    device_type: None,
                    capabilities,
                }
            })
            .collect();
        Ok(InitResult {
            devices: vec![DeviceDecl {
                key: DEVICE.into(),
                name: "Computer".into(),
                vendor: None,
                model: Some("Penatia Agent".into()),
                endpoints,
            }],
        })
    }

    fn on_event(event: Event) -> Result<Vec<Effect>, Error> {
        // The P1 backend delivers one authenticated, length-bounded line per event.
        match event {
            Event::SerialRx(rx) if Some(rx.handle) == PORT.get() => {
                if drive::is_envelope(&rx.data) {
                    let Some(frame) = drive::envelope(&rx.data) else {
                        return Ok(vec![]);
                    };
                    let out = DRIVES.with(|t| t.borrow_mut().on_frame(&frame));
                    return Ok(apply_drive(out));
                }
                if let Some(record) = agent::envelope(&rx.data) {
                    return Ok(AgentInfo::decode(&record)
                        .map(|info| observe_agent(&info))
                        .unwrap_or_default());
                }
                match route_serial_line(&rx.data) {
                    IncomingLine::Gpu(record) => {
                        let out = GPU.with(|t| t.borrow_mut().on_record(&record));
                        Ok(apply_gpu(out))
                    }
                    IncomingLine::GpuMalformed | IncomingLine::Unknown => Ok(vec![]),
                    IncomingLine::Conol(report) => {
                        if report.is_some() {
                            timer::set(CONOL_WATCHDOG, EXPIRY_MS, false);
                        } else {
                            timer::cancel(CONOL_WATCHDOG);
                        }
                        Ok(observe_conol(report.as_ref()))
                    }
                    IncomingLine::Host(report) => {
                        timer::set(WATCHDOG, EXPIRY_MS, false);
                        DRIVES.with(|t| t.borrow_mut().on_host_report());
                        GPU.with(|t| t.borrow_mut().on_host_report());
                        let mut effects = vec![availability(true)];
                        for (endpoint, _, metrics) in groups(&report) {
                            effects.extend(metrics.into_iter().map(|m| observe(endpoint, m)));
                        }
                        observe_volumes(&report, &mut effects);
                        Ok(effects)
                    }
                }
            }
            Event::SerialClosed(handle) if Some(handle) == PORT.get() => {
                Self::teardown()?;
                let mut effects = open()?;
                effects.extend(offline());
                Ok(effects)
            }
            Event::Timer(WATCHDOG) => Ok(offline()),
            Event::Timer(CONOL_WATCHDOG) => Ok(observe_conol(None)),
            Event::Timer(DRIVE_WATCHDOG) => {
                let out = DRIVES.with(|t| t.borrow_mut().on_watchdog());
                Ok(apply_drive(out))
            }
            Event::Timer(GPU_WATCHDOG) => {
                let out = GPU.with(|t| t.borrow_mut().on_watchdog());
                Ok(apply_gpu(out))
            }
            _ => Ok(vec![]),
        }
    }

    fn on_command(_: Command) -> Result<Outcome, Error> {
        Ok(Outcome::Rejected("Host metrics are read-only".into()))
    }

    fn teardown() -> Result<(), Error> {
        timer::cancel(WATCHDOG);
        timer::cancel(CONOL_WATCHDOG);
        timer::cancel(DRIVE_WATCHDOG);
        timer::cancel(GPU_WATCHDOG);
        if let Some(handle) = PORT.take() {
            serial::close(handle);
        }
        Ok(())
    }
}
export!(Host);
