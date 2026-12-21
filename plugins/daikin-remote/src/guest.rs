//! The WIT glue: turn host calls into [`Driver`] calls and the driver's
//! outputs into host imports and returned effects. No logic lives here.

#![allow(unsafe_code)] // the generated bindings

use std::cell::RefCell;

use crate::driver::{Driver, Out, POLL_TIMER, SetCommand, Settings, WATCHDOG_TIMER};
use crate::model::{self, Cap, Decl, Kind, Val};

wit_bindgen::generate!({ world: "device-plugin", path: "../../wit" });

use exports::penatia::plugin::plugin::Guest;
use penatia::plugin::types::{
    Access, Availability, CapabilityDecl, CapabilityId, Command, CommandKind, CommandResult,
    DeviceDecl, Effect, EndpointDecl, Error, ErrorCode, Event, Fidelity, InitResult, MatterId,
    Observation, Outcome, PluginConfig, Value, ValueType,
};
use penatia::plugin::{clock, log, serial, timer};

/// The one device this plugin instance supplies.
const DEVICE: &str = "remote";

const RECONNECT_TIMER: u32 = 3;

struct Running {
    driver: Driver,
    port: Option<u32>,
    /// Effects produced where the contract has no way to return them
    /// (`on-command`); handed over on the next event.
    deferred: Vec<Effect>,
}

impl Running {
    // Fail pending sets, even if the board may already have sent IR. Only
    // poll state on the new connection. Never replay a control command.
    fn disconnect(&mut self) -> Vec<Out> {
        if let Some(handle) = self.port.take() {
            serial::close(handle);
        }
        timer::cancel(POLL_TIMER);
        timer::set(
            RECONNECT_TIMER,
            if self.driver.settings().is_session() {
                100
            } else {
                5000
            },
            false,
        );
        self.driver.on_closed()
    }

    fn reconnect(&mut self, now: u64) -> Result<Vec<Out>, Error> {
        let settings = self.driver.settings();
        match serial::open(&settings.port, settings.baud) {
            Ok(handle) => {
                self.port = Some(handle);
                Ok(self.driver.start(now))
            }
            Err(error) if matches!(error.code, ErrorCode::Io | ErrorCode::Timeout) => {
                log::write(log::Level::Warn, &error.message);
                Ok(self.disconnect())
            }
            Err(error) => Err(error),
        }
    }
}

thread_local! {
    static RUNNING: RefCell<Option<Running>> = const { RefCell::new(None) };
}

fn capability_id(cap: Cap) -> CapabilityId {
    match cap {
        Cap::Matter { cluster, attribute } => CapabilityId::Matter(MatterId { cluster, attribute }),
        Cap::Extension(name) => CapabilityId::Extension(name.to_owned()),
    }
}

fn cap_of(id: &CapabilityId) -> Option<Cap> {
    let all = model::air_conditioner()
        .into_iter()
        .chain(model::room_sensor());
    all.map(|decl| decl.cap).find(|cap| match (cap, id) {
        (Cap::Matter { cluster, attribute }, CapabilityId::Matter(matter)) => {
            (*cluster, *attribute) == (matter.cluster, matter.attribute)
        }
        (Cap::Extension(name), CapabilityId::Extension(wanted)) => name == wanted,
        _ => false,
    })
}

fn value(val: Val) -> Value {
    match val {
        Val::Null => Value::Null,
        Val::Bool(b) => Value::Boolean(b),
        Val::Int(i) => Value::Integer(i),
        Val::Num(n) => Value::Number(n),
        Val::Text(s) => Value::Text(s),
    }
}

fn val_of(value: &Value) -> Option<Val> {
    match value {
        Value::Null => Some(Val::Null),
        Value::Boolean(b) => Some(Val::Bool(*b)),
        Value::Integer(i) => Some(Val::Int(*i)),
        Value::Number(n) => Some(Val::Num(*n)),
        Value::Text(_) => None,
    }
}

fn declare(decl: Decl) -> CapabilityDecl {
    let when = |flag: bool, access: Access| if flag { access } else { Access::empty() };
    let access = Access::READABLE
        | Access::REPORTABLE
        | when(decl.writable, Access::WRITABLE)
        | when(decl.nullable, Access::NULLABLE);
    CapabilityDecl {
        id: capability_id(decl.cap),
        value_type: match decl.kind {
            Kind::Bool => ValueType::Boolean,
            Kind::Int => ValueType::Integer,
            Kind::Num => ValueType::Number,
            Kind::Text => ValueType::Text,
        },
        access,
        unit: decl.unit.map(str::to_owned),
        min: decl.range.map(|(min, _)| min),
        max: decl.range.map(|(_, max)| max),
        fidelity: if decl.reported {
            Fidelity::Reported
        } else {
            Fidelity::Assumed
        },
    }
}

fn device(settings: &Settings) -> DeviceDecl {
    let endpoint = |number, device_type, label: &str, decls: Vec<Decl>| EndpointDecl {
        number,
        device_type: Some(device_type),
        label: label.to_owned(),
        capabilities: decls.into_iter().map(declare).collect(),
    };
    let mut endpoints = vec![endpoint(
        model::AC_ENDPOINT,
        model::ROOM_AIR_CONDITIONER,
        "Air conditioner",
        model::air_conditioner(),
    )];
    if settings.with_sensor {
        endpoints.push(endpoint(
            model::SENSOR_ENDPOINT,
            model::TEMPERATURE_SENSOR,
            "Room sensor",
            model::room_sensor(),
        ));
    }
    DeviceDecl {
        key: DEVICE.to_owned(),
        name: "Daikin remote".to_owned(),
        vendor: Some("Daikin".to_owned()),
        model: Some("ARC466A41 (daikin-remote)".to_owned()),
        endpoints,
    }
}

/// Carry out the driver's outputs; return the ones that are effects.
fn apply(port: Option<u32>, outputs: Vec<Out>) -> Vec<Effect> {
    let mut effects = Vec::new();
    for output in outputs {
        match output {
            Out::Write(line) => {
                // A lost write shows up as a missing reply: the watchdog fails
                // the command and marks the device unavailable.
                let Some(port) = port else { continue };
                if let Err(error) = serial::write(port, line.as_bytes()) {
                    log::write(
                        log::Level::Warn,
                        &format!("serial write: {}", error.message),
                    );
                }
            }
            Out::ArmTimer {
                id,
                after_ms,
                repeat,
            } => timer::set(id, after_ms, repeat),
            Out::CancelTimer(id) => timer::cancel(id),
            Out::Observe {
                endpoint,
                cap,
                value: observed,
            } => {
                effects.push(Effect::Observe(Observation {
                    device: DEVICE.to_owned(),
                    endpoint,
                    capability: capability_id(cap),
                    value: value(observed),
                    at_unix_ms: None,
                }));
            }
            Out::CommandResult { id, failure } => {
                effects.push(Effect::CommandResult(CommandResult { id, failure }));
            }
            Out::Availability(available) => {
                effects.push(Effect::Availability(Availability {
                    device: DEVICE.to_owned(),
                    available,
                }));
            }
        }
    }
    effects
}

fn not_running() -> Error {
    Error {
        code: ErrorCode::Invalid,
        message: "the plugin is not initialised".to_owned(),
    }
}

struct DaikinRemote;

impl Guest for DaikinRemote {
    fn init(config: PluginConfig) -> Result<InitResult, Error> {
        let settings = Settings::from_pairs(&config.settings).map_err(|message| Error {
            code: ErrorCode::Invalid,
            message,
        })?;
        let declared = device(&settings);
        let mut running = Running {
            driver: Driver::new(settings),
            port: None,
            deferred: Vec::new(),
        };
        let outputs = running.reconnect(clock::monotonic_ms())?;
        running.deferred = apply(running.port, outputs);
        RUNNING.with_borrow_mut(|state| *state = Some(running));
        Ok(InitResult {
            devices: vec![declared],
        })
    }

    fn on_event(event: Event) -> Result<Vec<Effect>, Error> {
        RUNNING.with_borrow_mut(|running| {
            let running = running.as_mut().ok_or_else(not_running)?;
            let now = clock::monotonic_ms();
            let outputs = match event {
                Event::Timer(RECONNECT_TIMER) if running.port.is_none() => {
                    running.reconnect(now)?
                }
                // A power loss can leave a half-open TCP socket with no EOF.
                Event::Timer(WATCHDOG_TIMER)
                    if running.port.is_some()
                        && (running.driver.settings().is_session()
                            || running.driver.settings().port.starts_with("tcp://")) =>
                {
                    running.disconnect()
                }
                Event::Timer(id) if running.port.is_some() => running.driver.on_timer(id, now),
                Event::SerialRx(rx) if Some(rx.handle) == running.port => {
                    running.driver.on_bytes(&rx.data, now)
                }
                Event::SerialClosed(handle) if Some(handle) == running.port => running.disconnect(),
                _ => Vec::new(),
            };
            let mut effects = std::mem::take(&mut running.deferred);
            effects.extend(apply(running.port, outputs));
            Ok(effects)
        })
    }

    fn on_command(command: Command) -> Result<Outcome, Error> {
        RUNNING.with_borrow_mut(|running| {
            let running = running.as_mut().ok_or_else(not_running)?;
            if running.port.is_none() {
                return Ok(Outcome::Rejected("board disconnected".to_owned()));
            }
            let CommandKind::Set(wanted) = &command.kind else {
                return Ok(Outcome::Rejected(
                    "this device has no invocable commands".to_owned(),
                ));
            };
            let (Some(cap), Some(wanted)) = (cap_of(&command.capability), val_of(wanted)) else {
                return Ok(Outcome::Rejected(
                    "unknown capability or value type".to_owned(),
                ));
            };
            let set = SetCommand {
                id: command.id,
                endpoint: command.endpoint,
                cap,
                value: wanted,
                ttl_ms: command.ttl_ms,
            };
            match running.driver.on_command(&set, clock::monotonic_ms()) {
                Ok(outputs) => {
                    let effects = apply(running.port, outputs);
                    running.deferred.extend(effects);
                    Ok(Outcome::Accepted)
                }
                Err(reason) => Ok(Outcome::Rejected(reason)),
            }
        })
    }

    fn teardown() -> Result<(), Error> {
        if let Some(running) = RUNNING.with_borrow_mut(Option::take) {
            timer::cancel(POLL_TIMER);
            timer::cancel(WATCHDOG_TIMER);
            timer::cancel(RECONNECT_TIMER);
            if let Some(port) = running.port {
                serial::close(port);
            }
        }
        Ok(())
    }
}

export!(DaikinRemote);
