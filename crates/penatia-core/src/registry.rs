//! The device registry: what exists in the Home and who supplies it.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::Serialize;

use crate::model::{
    CapabilityId, CapabilityRef, CapabilitySchema, DeviceId, Lifecycle, ModelError, SeriesId,
};

/// What a plugin declares for one endpoint.
#[derive(Clone, Debug, PartialEq)]
pub struct EndpointSpec {
    pub number: u16,
    /// Matter Device Type id — the UI profile, not a type in the model.
    pub device_type: Option<u32>,
    pub label: String,
    pub capabilities: Vec<CapabilitySchema>,
}

/// What a plugin declares for one device.
#[derive(Clone, Debug, PartialEq)]
pub struct DeviceSpec {
    /// The plugin instance that supplies the device.
    pub plugin: String,
    /// Stable within the plugin instance.
    pub key: String,
    pub name: String,
    pub vendor: Option<String>,
    pub model: Option<String>,
    pub endpoints: Vec<EndpointSpec>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Capability {
    pub series: SeriesId,
    #[serde(flatten)]
    pub schema: CapabilitySchema,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Endpoint {
    pub number: u16,
    pub device_type: Option<u32>,
    pub label: String,
    pub capabilities: Vec<Capability>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Device {
    pub id: DeviceId,
    pub plugin: String,
    pub key: String,
    pub name: String,
    pub vendor: Option<String>,
    pub model: Option<String>,
    pub lifecycle: Lifecycle,
    pub endpoints: Vec<Endpoint>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RegistryError {
    #[error("device `{0}` declares no endpoint")]
    NoEndpoints(String),
    #[error("device `{device}` declares endpoint {endpoint} twice")]
    DuplicateEndpoint { device: String, endpoint: u16 },
    #[error("device `{device}` endpoint {endpoint} declares {capability} twice")]
    DuplicateCapability {
        device: String,
        endpoint: u16,
        capability: CapabilityId,
    },
    #[error("no device {0:?}")]
    UnknownDevice(DeviceId),
    #[error("device {0:?} is already in the registry")]
    AlreadyKnown(DeviceId),
    #[error(transparent)]
    Lifecycle(#[from] ModelError),
}

/// In-memory registry. `penatia-store` writes devices through to
/// `app.devices`, `app.endpoints` and `app.capabilities`, and [`restore`]
/// puts them back at start.
///
/// [`restore`]: Registry::restore
#[derive(Debug, Default)]
pub struct Registry {
    devices: BTreeMap<DeviceId, Device>,
    by_key: HashMap<(String, String), DeviceId>,
    series: HashMap<SeriesId, CapabilityRef>,
    next_device: i64,
    next_series: i64,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a device a plugin declared. New devices start `Discovered`.
    /// Declaring the same `(plugin, key)` again returns the existing device, so
    /// a plugin restart does not duplicate it. A plugin upgrade can add
    /// read-only measurements on existing endpoints. Preserve existing
    /// schemas, series, lifecycle and control permissions.
    pub fn discover(&mut self, spec: DeviceSpec) -> Result<DeviceId, RegistryError> {
        if spec.endpoints.is_empty() {
            return Err(RegistryError::NoEndpoints(spec.key));
        }
        let mut endpoints_seen = HashSet::new();
        for endpoint in &spec.endpoints {
            if !endpoints_seen.insert(endpoint.number) {
                return Err(RegistryError::DuplicateEndpoint {
                    device: spec.key,
                    endpoint: endpoint.number,
                });
            }
            let mut capabilities_seen = HashSet::new();
            for capability in &endpoint.capabilities {
                if !capabilities_seen.insert(&capability.id) {
                    return Err(RegistryError::DuplicateCapability {
                        device: spec.key.clone(),
                        endpoint: endpoint.number,
                        capability: capability.id.clone(),
                    });
                }
            }
        }

        let known = self.find(&spec.plugin, &spec.key);
        let id = known.unwrap_or_else(|| {
            self.next_device += 1;
            let id = DeviceId(self.next_device);
            self.by_key
                .insert((spec.plugin.clone(), spec.key.clone()), id);
            id
        });
        let device = self.devices.entry(id).or_insert_with(|| Device {
            id,
            plugin: spec.plugin,
            key: spec.key,
            name: spec.name,
            vendor: spec.vendor,
            model: spec.model,
            lifecycle: Lifecycle::Discovered,
            endpoints: Vec::with_capacity(spec.endpoints.len()),
        });
        if device.lifecycle == Lifecycle::Removed {
            return Ok(id);
        }
        for endpoint in spec.endpoints {
            let target = if known.is_some() {
                let Some(found) = device
                    .endpoints
                    .iter_mut()
                    .find(|e| e.number == endpoint.number)
                else {
                    continue;
                };
                found
            } else {
                device.endpoints.push(Endpoint {
                    number: endpoint.number,
                    device_type: endpoint.device_type,
                    label: endpoint.label,
                    capabilities: Vec::with_capacity(endpoint.capabilities.len()),
                });
                device.endpoints.last_mut().expect("just inserted")
            };
            for schema in endpoint.capabilities {
                if known.is_some()
                    && (schema.access.writable
                        || target.capabilities.iter().any(|c| c.schema.id == schema.id))
                {
                    continue;
                }
                self.next_series += 1;
                let series = SeriesId(self.next_series);
                self.series.insert(
                    series,
                    CapabilityRef {
                        device: id,
                        endpoint: endpoint.number,
                        capability: schema.id.clone(),
                    },
                );
                target.capabilities.push(Capability { series, schema });
            }
        }
        Ok(id)
    }

    /// Put back a device loaded from storage, with the ids it had. New devices
    /// are numbered after the highest id restored.
    pub fn restore(&mut self, device: Device) -> Result<(), RegistryError> {
        let id = device.id;
        if self.devices.contains_key(&id) || self.find(&device.plugin, &device.key).is_some() {
            return Err(RegistryError::AlreadyKnown(id));
        }
        for endpoint in &device.endpoints {
            for capability in &endpoint.capabilities {
                self.next_series = self.next_series.max(capability.series.0);
                self.series.insert(
                    capability.series,
                    CapabilityRef {
                        device: id,
                        endpoint: endpoint.number,
                        capability: capability.schema.id.clone(),
                    },
                );
            }
        }
        self.next_device = self.next_device.max(id.0);
        self.by_key
            .insert((device.plugin.clone(), device.key.clone()), id);
        self.devices.insert(id, device);
        Ok(())
    }

    pub fn transition(&mut self, id: DeviceId, to: Lifecycle) -> Result<(), RegistryError> {
        let device = self
            .devices
            .get_mut(&id)
            .ok_or(RegistryError::UnknownDevice(id))?;
        if !device.lifecycle.can_become(to) {
            return Err(ModelError::BadTransition {
                from: device.lifecycle,
                to,
            }
            .into());
        }
        device.lifecycle = to;
        Ok(())
    }

    /// Discovered → Adopted → Ready in one step: what "adopt" means to an owner
    /// once the device needs no further configuration.
    pub fn adopt(&mut self, id: DeviceId) -> Result<(), RegistryError> {
        self.transition(id, Lifecycle::Adopted)?;
        self.transition(id, Lifecycle::Ready)
    }

    pub fn find(&self, plugin: &str, key: &str) -> Option<DeviceId> {
        self.by_key
            .get(&(plugin.to_owned(), key.to_owned()))
            .copied()
    }

    pub fn device(&self, id: DeviceId) -> Option<&Device> {
        self.devices.get(&id)
    }

    pub fn devices(&self) -> impl Iterator<Item = &Device> {
        self.devices.values()
    }

    pub fn capability(&self, target: &CapabilityRef) -> Option<&Capability> {
        self.devices
            .get(&target.device)?
            .endpoints
            .iter()
            .find(|e| e.number == target.endpoint)?
            .capabilities
            .iter()
            .find(|c| c.schema.id == target.capability)
    }

    pub fn series(&self, series: SeriesId) -> Option<&CapabilityRef> {
        self.series.get(&series)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::model::{Access, Fidelity, ValueType};

    pub(crate) const ON_OFF: CapabilityId = CapabilityId::matter(0x0006, 0x0000);

    pub(crate) fn on_off() -> CapabilitySchema {
        CapabilitySchema {
            id: ON_OFF,
            value_type: ValueType::Bool,
            access: Access::READ_WRITE,
            unit: None,
            min: None,
            max: None,
            fidelity: Fidelity::Reported,
        }
    }

    pub(crate) fn two_gang_switch() -> DeviceSpec {
        let gang = |number| EndpointSpec {
            number,
            device_type: Some(0x0103),
            label: format!("gang {number}"),
            capabilities: vec![on_off()],
        };
        DeviceSpec {
            plugin: "test".into(),
            key: "switch-1".into(),
            name: "Hall switch".into(),
            vendor: None,
            model: None,
            endpoints: vec![gang(1), gang(2)],
        }
    }

    #[test]
    fn the_same_cluster_on_two_endpoints_gets_two_series() {
        let mut registry = Registry::new();
        let id = registry.discover(two_gang_switch()).unwrap();
        let at = |endpoint| CapabilityRef {
            device: id,
            endpoint,
            capability: ON_OFF,
        };
        let first = registry.capability(&at(1)).unwrap().series;
        let second = registry.capability(&at(2)).unwrap().series;
        assert_ne!(first, second);
        assert_eq!(registry.series(second), Some(&at(2)));
        assert!(registry.capability(&at(3)).is_none());
    }

    #[test]
    fn redeclaring_a_device_is_idempotent() {
        let mut registry = Registry::new();
        let first = registry.discover(two_gang_switch()).unwrap();
        let again = registry.discover(two_gang_switch()).unwrap();
        assert_eq!(first, again);
        assert_eq!(registry.devices().count(), 1);
    }

    #[test]
    fn duplicate_declarations_are_rejected() {
        let mut spec = two_gang_switch();
        spec.endpoints[1].number = 1;
        assert!(matches!(
            Registry::new().discover(spec),
            Err(RegistryError::DuplicateEndpoint { endpoint: 1, .. })
        ));

        let mut spec = two_gang_switch();
        spec.endpoints[0].capabilities.push(on_off());
        assert!(matches!(
            Registry::new().discover(spec),
            Err(RegistryError::DuplicateCapability { .. })
        ));
    }

    #[test]
    fn a_device_starts_discovered_and_must_be_adopted() {
        let mut registry = Registry::new();
        let id = registry.discover(two_gang_switch()).unwrap();
        assert_eq!(
            registry.device(id).unwrap().lifecycle,
            Lifecycle::Discovered
        );
        assert!(registry.transition(id, Lifecycle::Ready).is_err());
        registry.adopt(id).unwrap();
        assert_eq!(registry.device(id).unwrap().lifecycle, Lifecycle::Ready);
    }
}
