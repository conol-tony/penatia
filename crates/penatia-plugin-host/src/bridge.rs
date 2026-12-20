//! Between the plugin contract and the core: declarations become registry
//! entries, effects become observations, availability and command results.
//!
//! The core never sees a WIT type and a plugin never sees the core.

use penatia_core::core::IngestError;
use penatia_core::model::{
    Access, CapabilityId, CapabilitySchema, Fidelity, ModelError, UnixMillis, Value, ValueType,
};
use penatia_core::registry::{DeviceSpec, EndpointSpec};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use penatia_core::{Core, Ticket};

use crate::runner::{Sink, Status};
use crate::types;

pub fn capability_id(id: &types::CapabilityId) -> Result<CapabilityId, ModelError> {
    match id {
        types::CapabilityId::Matter(matter) => {
            Ok(CapabilityId::matter(matter.cluster, matter.attribute))
        }
        types::CapabilityId::Extension(name) => CapabilityId::extension(name),
    }
}

pub fn wit_capability_id(id: &CapabilityId) -> types::CapabilityId {
    match id {
        CapabilityId::Matter { cluster, attribute } => {
            types::CapabilityId::Matter(types::MatterId {
                cluster: *cluster,
                attribute: *attribute,
            })
        }
        CapabilityId::Extension(name) => types::CapabilityId::Extension(name.clone()),
    }
}

pub fn value(value: &types::Value) -> Value {
    match value {
        types::Value::Null => Value::Null,
        types::Value::Boolean(b) => Value::Bool(*b),
        types::Value::Integer(i) => Value::Int(*i),
        types::Value::Number(n) => Value::Float(*n),
        types::Value::Text(s) => Value::Text(s.clone()),
    }
}

pub fn wit_value(value: &Value) -> types::Value {
    match value {
        Value::Null => types::Value::Null,
        Value::Bool(b) => types::Value::Boolean(*b),
        Value::Int(i) => types::Value::Integer(*i),
        Value::Float(f) => types::Value::Number(*f),
        Value::Text(s) => types::Value::Text(s.clone()),
    }
}

/// A plugin's device declaration as a registry spec owned by `plugin`.
pub fn device_spec(plugin: &str, decl: &types::DeviceDecl) -> Result<DeviceSpec, ModelError> {
    let endpoints = decl
        .endpoints
        .iter()
        .map(|endpoint| {
            let capabilities = endpoint
                .capabilities
                .iter()
                .map(|capability| {
                    Ok(CapabilitySchema {
                        id: capability_id(&capability.id)?,
                        value_type: match capability.value_type {
                            types::ValueType::Boolean => ValueType::Bool,
                            types::ValueType::Integer => ValueType::Int,
                            types::ValueType::Number => ValueType::Float,
                            types::ValueType::Text => ValueType::Text,
                        },
                        access: Access {
                            readable: capability.access.contains(types::Access::READABLE),
                            writable: capability.access.contains(types::Access::WRITABLE),
                            reportable: capability.access.contains(types::Access::REPORTABLE),
                            nullable: capability.access.contains(types::Access::NULLABLE),
                        },
                        unit: capability.unit.clone(),
                        min: capability.min,
                        max: capability.max,
                        fidelity: match capability.fidelity {
                            types::Fidelity::Reported => Fidelity::Reported,
                            types::Fidelity::Assumed => Fidelity::Assumed,
                        },
                    })
                })
                .collect::<Result<_, ModelError>>()?;
            Ok(EndpointSpec {
                number: endpoint.number,
                device_type: endpoint.device_type,
                label: endpoint.label.clone(),
                capabilities,
            })
        })
        .collect::<Result<_, ModelError>>()?;
    Ok(DeviceSpec {
        plugin: plugin.to_owned(),
        key: decl.key.clone(),
        name: decl.name.clone(),
        vendor: decl.vendor.clone(),
        model: decl.model.clone(),
        endpoints,
    })
}

/// The command a ticket stands for, as the plugin receives it.
pub fn command(ticket: &Ticket, now: UnixMillis) -> types::Command {
    types::Command {
        id: ticket.command,
        device: ticket.device_key.clone(),
        endpoint: ticket.target.endpoint,
        capability: wit_capability_id(&ticket.target.capability),
        kind: types::CommandKind::Set(wit_value(&ticket.value)),
        ttl_ms: u32::try_from((ticket.expires_at - now).max(0)).unwrap_or(u32::MAX),
    }
}

/// Feed one observation from `plugin` into the core.
pub fn ingest(
    core: &mut Core,
    plugin: &str,
    observation: &types::Observation,
    now: UnixMillis,
) -> Result<(), IngestError> {
    let capability =
        capability_id(&observation.capability).map_err(|_| IngestError::UnknownDevice {
            plugin: plugin.to_owned(),
            device: observation.device.clone(),
        })?;
    let at = observation
        .at_unix_ms
        .and_then(|at| i64::try_from(at).ok())
        .unwrap_or(now);
    core.ingest(
        plugin,
        &observation.device,
        observation.endpoint,
        &capability,
        value(&observation.value),
        at,
    )
}

/// Apply the effects of one call. A rejected effect is logged and skipped: one
/// bad value must not discard the rest. Returns how many were rejected.
pub fn apply_effects(
    core: &mut Core,
    plugin: &str,
    effects: &[types::Effect],
    now: UnixMillis,
) -> usize {
    let mut rejected = 0;
    for effect in effects {
        let result = match effect {
            types::Effect::Observe(observation) => {
                ingest(core, plugin, observation, now).map_err(|err| err.to_string())
            }
            types::Effect::Availability(availability) => core
                .set_availability(plugin, &availability.device, availability.available, now)
                .map_err(|err| err.to_string()),
            types::Effect::CommandResult(result) => core
                .complete(result.id, result.failure.clone(), now)
                .map_err(|err| err.to_string()),
        };
        if let Err(reason) = result {
            rejected += 1;
            tracing::warn!(plugin, %reason, "effect rejected");
        }
    }
    rejected
}

/// Milliseconds since the Unix epoch, by the system clock.
pub fn unix_now() -> UnixMillis {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(since_epoch.as_millis()).unwrap_or(i64::MAX)
}

/// A runner sink that feeds one plugin into a shared core.
pub struct CoreSink {
    core: Arc<Mutex<Core>>,
    plugin: String,
    /// Adopt declared devices at once. Adoption is the owner's decision; this
    /// is for running a plugin by hand, where starting it is that decision.
    auto_adopt: bool,
}

impl CoreSink {
    pub fn new(core: Arc<Mutex<Core>>, plugin: impl Into<String>, auto_adopt: bool) -> Self {
        Self {
            core,
            plugin: plugin.into(),
            auto_adopt,
        }
    }

    fn with_core(&self, apply: impl FnOnce(&mut Core, &str)) {
        match self.core.lock() {
            Ok(mut core) => apply(&mut core, &self.plugin),
            Err(_) => tracing::error!(plugin = %self.plugin, "the core is poisoned"),
        }
    }
}

impl Sink for CoreSink {
    fn declared(&mut self, devices: &[types::DeviceDecl]) {
        let auto_adopt = self.auto_adopt;
        self.with_core(|core, plugin| {
            for decl in devices {
                let known = core.registry().find(plugin, &decl.key).is_some();
                let declared = device_spec(plugin, decl)
                    .map_err(|err| err.to_string())
                    .and_then(|spec| core.declare(spec).map_err(|err| err.to_string()));
                match declared {
                    Ok(device) if auto_adopt && !known => {
                        if let Err(err) = core.adopt(device) {
                            tracing::warn!(plugin, %err, "adopting the declared device");
                        }
                    }
                    Ok(_) => {}
                    Err(reason) => tracing::warn!(plugin, %reason, "device declaration rejected"),
                }
            }
        });
    }

    fn applied(&mut self, effects: &[types::Effect], observations: &[types::Observation]) {
        self.with_core(|core, plugin| {
            let now = unix_now();
            for observation in observations {
                if let Err(reason) = ingest(core, plugin, observation, now) {
                    tracing::warn!(plugin, %reason, "observation rejected");
                }
            }
            apply_effects(core, plugin, effects, now);
        });
    }

    fn command_finished(&mut self, id: u64, failure: Option<String>) {
        self.with_core(|core, plugin| {
            if let Err(err) = core.complete(id, failure, unix_now()) {
                tracing::warn!(plugin, command = id, %err, "completing a command");
            }
        });
    }

    fn status(&mut self, status: &Status) {
        // A plugin that is down speaks for none of its devices.
        if matches!(status, Status::Running) {
            return;
        }
        self.with_core(|core, plugin| {
            let keys: Vec<String> = core
                .registry()
                .devices()
                .filter(|device| device.plugin == plugin)
                .map(|device| device.key.clone())
                .collect();
            for key in keys {
                let _ = core.set_availability(plugin, &key, false, unix_now());
            }
        });
    }
}
