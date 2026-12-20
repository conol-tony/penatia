//! Between the plugin contract and the core: declarations become registry
//! entries, effects become observations, availability and command results.
//!
//! The core never sees a WIT type and a plugin never sees the core.

use penatia_core::core::IngestError;
use penatia_core::model::{
    Access, CapabilityId, CapabilitySchema, Fidelity, ModelError, UnixMillis, Value, ValueType,
};
use penatia_core::registry::{DeviceSpec, EndpointSpec};
use penatia_core::{Core, Ticket};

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
