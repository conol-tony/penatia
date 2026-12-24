#![allow(unsafe_code)] // generated WIT bindings

use super::{KINDS, Report};
use std::cell::Cell;

wit_bindgen::generate!({ world: "device-plugin", path: "../../wit" });
use exports::penatia::plugin::plugin::Guest;
use penatia::plugin::types::*;
use penatia::plugin::{serial, timer};

const DEVICE: &str = "host";
const WATCHDOG: u32 = 1;

thread_local! {
    static PORT: Cell<Option<u32>> = const { Cell::new(None) };
}

struct Metric {
    name: String,
    unit: Option<&'static str>,
    value_type: ValueType,
    value: Value,
}

impl Metric {
    fn id(&self) -> CapabilityId {
        CapabilityId::Extension(format!("x.host.{}", self.name))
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
        name: name.into(),
        unit: (!unit.is_empty()).then_some(unit),
        value_type: ValueType::Number,
        value: Value::Number(value),
    }
}

fn count(name: String, value: i64) -> Metric {
    Metric {
        name,
        unit: None,
        value_type: ValueType::Integer,
        value: Value::Integer(value),
    }
}

fn text(name: &str, value: Option<&str>) -> Metric {
    Metric {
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
            4,
            "Root volume · /",
            vec![
                number("disk-free", "B", free as f64),
                number("disk-used", "B", (capacity - free) as f64),
                number("disk-total", "B", capacity as f64),
            ],
        ),
        (5, "Coding agent processes", agents),
    ]
}

fn availability(available: bool) -> Effect {
    Effect::Availability(Availability {
        device: DEVICE.into(),
        available,
    })
}

fn open() -> Result<(), Error> {
    PORT.set(Some(serial::open("session://device", 0)?));
    Ok(())
}

struct Host;
impl Guest for Host {
    fn init(_: PluginConfig) -> Result<InitResult, Error> {
        open()?;
        let endpoints = groups(&Report::default())
            .into_iter()
            .map(|(number, label, metrics)| EndpointDecl {
                number,
                label: label.into(),
                device_type: None,
                capabilities: metrics.iter().map(Metric::declare).collect(),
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
                let Some(report) = Report::parse(&rx.data) else {
                    return Ok(vec![]);
                };
                timer::set(WATCHDOG, 25_000, false);
                let mut effects = vec![availability(true)];
                for (endpoint, _, metrics) in groups(&report) {
                    for m in metrics {
                        effects.push(Effect::Observe(Observation {
                            device: DEVICE.into(),
                            endpoint,
                            capability: m.id(),
                            value: m.value,
                            at_unix_ms: None,
                        }));
                    }
                }
                Ok(effects)
            }
            Event::SerialClosed(handle) if Some(handle) == PORT.get() => {
                Self::teardown()?;
                open()?;
                Ok(vec![availability(false)])
            }
            Event::Timer(WATCHDOG) => Ok(vec![availability(false)]),
            _ => Ok(vec![]),
        }
    }

    fn on_command(_: Command) -> Result<Outcome, Error> {
        Ok(Outcome::Rejected("Host metrics are read-only".into()))
    }

    fn teardown() -> Result<(), Error> {
        timer::cancel(WATCHDOG);
        if let Some(handle) = PORT.take() {
            serial::close(handle);
        }
        Ok(())
    }
}
export!(Host);
