//! The core contract: what an application or the plugin host calls.
//!
//! PROVISIONAL. DR-0010 says this contract "has to be specified" in the RFC
//! after RFC 0003. Until then this is the smallest surface the skeleton needs:
//! declare devices, ingest observations, read state, request a `set`, and
//! complete a command. `invoke` (one-shot actions), streams and high-risk
//! confirmation are not here.

use std::collections::HashMap;

use crate::audit::{AuditEntry, AuditKind, AuditLog, MemoryAudit};
use crate::events::{Event, EventBus};
use crate::grants::Grants;
use crate::ingest::{self, CoalescingQueue, Rejection, Sample};
use crate::model::{
    CapabilityId, CapabilityRef, DeviceId, Lifecycle, Principal, Privilege, SeriesId, UnixMillis,
    Value,
};
use crate::registry::{Device, DeviceSpec, Registry, RegistryError};
use crate::state::{Availability, CapabilityState, StateMachine};

/// Why the core said no.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum Refusal {
    /// No grant covers this. Also returned for a capability the principal may
    /// not see, so a caller cannot probe for what exists.
    #[error("denied")]
    Denied,
    #[error("the capability is not writable")]
    NotWritable,
    #[error("the device is {0:?} and takes no commands")]
    NotAccepting(Lifecycle),
    #[error("invalid value: {0}")]
    Invalid(Rejection),
    #[error("the command expired before it could be delivered")]
    Expired,
    /// The action could not be recorded, so it does not happen.
    #[error("the audit log is unavailable")]
    AuditUnavailable,
    #[error("no such command in flight")]
    UnknownCommand,
}

#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum IngestError {
    #[error("plugin `{plugin}` owns no device `{device}`")]
    UnknownDevice { plugin: String, device: String },
    #[error("device `{device}` endpoint {endpoint} has no capability {capability}")]
    UnknownCapability {
        device: String,
        endpoint: u16,
        capability: CapabilityId,
    },
    #[error("the device was removed")]
    Removed,
    #[error("rejected: {0}")]
    Rejected(Rejection),
}

/// An audited command, ready to hand to the plugin that owns the device.
#[derive(Clone, Debug, PartialEq)]
pub struct Ticket {
    /// The sequence number of the `ActionRequested` audit record.
    pub command: u64,
    pub principal: Principal,
    pub target: CapabilityRef,
    pub series: SeriesId,
    /// Where to deliver it.
    pub plugin: String,
    pub device_key: String,
    pub value: Value,
    pub expires_at: UnixMillis,
}

pub struct Core<A: AuditLog = MemoryAudit> {
    registry: Registry,
    state: StateMachine,
    grants: Grants,
    audit: A,
    bus: EventBus,
    telemetry: CoalescingQueue,
    in_flight: HashMap<u64, Ticket>,
}

impl Core<MemoryAudit> {
    /// Everything in memory: what the skeleton runs on until the database layer
    /// exists.
    pub fn in_memory() -> Self {
        Self::new(MemoryAudit::new(), 4096)
    }
}

impl<A: AuditLog> Core<A> {
    pub fn new(audit: A, telemetry_capacity: usize) -> Self {
        Self {
            registry: Registry::new(),
            state: StateMachine::new(),
            grants: Grants::new(),
            audit,
            bus: EventBus::new(),
            telemetry: CoalescingQueue::new(telemetry_capacity),
            in_flight: HashMap::new(),
        }
    }

    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    pub fn grants(&self) -> &Grants {
        &self.grants
    }

    pub fn grants_mut(&mut self) -> &mut Grants {
        &mut self.grants
    }

    pub fn audit(&self) -> &A {
        &self.audit
    }

    pub fn bus_mut(&mut self) -> &mut EventBus {
        &mut self.bus
    }

    /// The buffer the telemetry writer drains.
    pub fn telemetry_mut(&mut self) -> &mut CoalescingQueue {
        &mut self.telemetry
    }

    // ---- southbound: the plugin host ------------------------------------

    /// A plugin declared a device.
    pub fn declare(&mut self, spec: DeviceSpec) -> Result<DeviceId, RegistryError> {
        let known = self.registry.find(&spec.plugin, &spec.key).is_some();
        let id = self.registry.discover(spec)?;
        // track() preserves state for existing series on redeclaration.
        let capabilities = self
            .registry
            .device(id)
            .into_iter()
            .flat_map(|device| &device.endpoints)
            .flat_map(|endpoint| &endpoint.capabilities);
        for capability in capabilities {
            self.state
                .track(capability.series, capability.schema.fidelity);
        }
        if !known {
            self.bus.publish(&Event::DeviceDiscovered { device: id });
        }
        Ok(id)
    }

    /// Put back a device loaded from storage. Its state starts unknown: the
    /// plugin reports it again.
    pub fn restore_device(&mut self, device: Device) -> Result<(), RegistryError> {
        for capability in device.endpoints.iter().flat_map(|e| &e.capabilities) {
            self.state
                .track(capability.series, capability.schema.fidelity);
        }
        self.registry.restore(device)
    }

    pub fn availability(&self, device: DeviceId) -> Availability {
        self.state.availability(device)
    }

    pub fn adopt(&mut self, device: DeviceId) -> Result<(), RegistryError> {
        self.registry.adopt(device)
    }

    /// Retire a device without recycling its identity or telemetry series.
    pub fn retire(&mut self, device: DeviceId) -> Result<(), RegistryError> {
        self.registry.transition(device, Lifecycle::Removed)
    }

    /// A plugin observed a value. It can only speak for devices it declared.
    pub fn ingest(
        &mut self,
        plugin: &str,
        device_key: &str,
        endpoint: u16,
        capability: &CapabilityId,
        value: Value,
        at: UnixMillis,
    ) -> Result<(), IngestError> {
        let device = self.owned_device(plugin, device_key)?;
        if self
            .registry
            .device(device)
            .is_some_and(|d| d.lifecycle == Lifecycle::Removed)
        {
            return Err(IngestError::Removed);
        }
        let target = CapabilityRef {
            device,
            endpoint,
            capability: capability.clone(),
        };
        let found =
            self.registry
                .capability(&target)
                .ok_or_else(|| IngestError::UnknownCapability {
                    device: device_key.to_owned(),
                    endpoint,
                    capability: capability.clone(),
                })?;
        ingest::validate(&found.schema, &value).map_err(IngestError::Rejected)?;
        let series = found.series;

        if let Some(number) = value.as_f64() {
            self.telemetry.push(Sample {
                at,
                device,
                series,
                value: number,
            });
        }
        let events = self.state.observe(series, value, at);
        self.bus.publish_all(&events);
        Ok(())
    }

    pub fn set_availability(
        &mut self,
        plugin: &str,
        device_key: &str,
        available: bool,
        at: UnixMillis,
    ) -> Result<(), IngestError> {
        let device = self.owned_device(plugin, device_key)?;
        let events = self.state.set_availability(device, available, at);
        self.bus.publish_all(&events);
        Ok(())
    }

    fn owned_device(&self, plugin: &str, device_key: &str) -> Result<DeviceId, IngestError> {
        self.registry
            .find(plugin, device_key)
            .ok_or_else(|| IngestError::UnknownDevice {
                plugin: plugin.to_owned(),
                device: device_key.to_owned(),
            })
    }

    // ---- northbound: applications ---------------------------------------

    /// The devices on which `principal` may view at least one capability.
    pub fn visible_devices(&self, principal: &Principal, now: UnixMillis) -> Vec<&Device> {
        self.registry
            .devices()
            .filter(|device| device.lifecycle != Lifecycle::Removed)
            .filter(|device| {
                device.endpoints.iter().any(|endpoint| {
                    endpoint.capabilities.iter().any(|capability| {
                        let target = CapabilityRef {
                            device: device.id,
                            endpoint: endpoint.number,
                            capability: capability.schema.id.clone(),
                        };
                        self.grants.allows(principal, &target, Privilege::View, now)
                    })
                })
            })
            .collect()
    }

    /// Read one capability's state. Needs `view`.
    pub fn read(
        &self,
        principal: &Principal,
        target: &CapabilityRef,
        now: UnixMillis,
    ) -> Result<&CapabilityState, Refusal> {
        if !self.grants.allows(principal, target, Privilege::View, now) {
            return Err(Refusal::Denied);
        }
        self.registry
            .capability(target)
            .and_then(|capability| self.state.get(capability.series))
            .ok_or(Refusal::Denied)
    }

    /// Ask for a capability to hold `value`. Needs `operate`.
    ///
    /// Order matters: grant, then validation, then the audit record, and only
    /// then any effect. A denial is audited too. If the audit record cannot be
    /// written the action does not happen.
    pub fn request_set(
        &mut self,
        principal: &Principal,
        target: &CapabilityRef,
        value: Value,
        now: UnixMillis,
        ttl_ms: u32,
    ) -> Result<Ticket, Refusal> {
        let entry = |kind, detail: String| AuditEntry {
            at: now,
            principal: principal.clone(),
            kind,
            target: target.clone(),
            command: None,
            detail,
        };

        if !self
            .grants
            .allows(principal, target, Privilege::Operate, now)
        {
            // Best effort: a denial stays a denial even if it cannot be logged.
            let _ = self
                .audit
                .append(entry(AuditKind::ActionDenied, format!("set {value:?}")));
            return Err(Refusal::Denied);
        }
        let (Some(device), Some(capability)) = (
            self.registry.device(target.device),
            self.registry.capability(target),
        ) else {
            return Err(Refusal::Denied);
        };
        let refusal = if !device.lifecycle.accepts_commands() {
            Some(Refusal::NotAccepting(device.lifecycle))
        } else if !capability.schema.access.writable {
            Some(Refusal::NotWritable)
        } else {
            ingest::validate(&capability.schema, &value)
                .err()
                .map(Refusal::Invalid)
        };
        if let Some(refusal) = refusal {
            let _ = self
                .audit
                .append(entry(AuditKind::ActionRejected, refusal.to_string()));
            return Err(refusal);
        }

        let ticket_base = (capability.series, device.plugin.clone(), device.key.clone());
        let command = self
            .audit
            .append(entry(AuditKind::ActionRequested, format!("set {value:?}")))
            .map_err(|_| Refusal::AuditUnavailable)?;

        let (series, plugin, device_key) = ticket_base;
        let events = self.state.set_desired(series, value.clone(), now);
        self.bus.publish_all(&events);
        let ticket = Ticket {
            command,
            principal: principal.clone(),
            target: target.clone(),
            series,
            plugin,
            device_key,
            value,
            expires_at: now.saturating_add(i64::from(ttl_ms)),
        };
        self.in_flight.insert(command, ticket.clone());
        Ok(ticket)
    }

    /// Call right before handing the command to the plugin. An expired command
    /// is never delivered late.
    pub fn begin_delivery(&mut self, command: u64, now: UnixMillis) -> Result<(), Refusal> {
        let ticket = self
            .in_flight
            .get(&command)
            .ok_or(Refusal::UnknownCommand)?;
        if now < ticket.expires_at {
            return Ok(());
        }
        self.finish(
            command,
            AuditKind::ActionExpired,
            Some("expired".to_owned()),
            now,
        )?;
        Err(Refusal::Expired)
    }

    /// The plugin reported how the command ended. `failure: None` is success.
    pub fn complete(
        &mut self,
        command: u64,
        failure: Option<String>,
        now: UnixMillis,
    ) -> Result<(), Refusal> {
        let kind = if failure.is_some() {
            AuditKind::ActionFailed
        } else {
            AuditKind::ActionSucceeded
        };
        self.finish(command, kind, failure, now)
    }

    fn finish(
        &mut self,
        command: u64,
        kind: AuditKind,
        failure: Option<String>,
        now: UnixMillis,
    ) -> Result<(), Refusal> {
        let ticket = self
            .in_flight
            .remove(&command)
            .ok_or(Refusal::UnknownCommand)?;
        let mut events = if failure.is_some() {
            self.state.command_failed(ticket.series, now)
        } else {
            self.state.command_succeeded(ticket.series, now)
        };
        // The effect already happened or failed; the record is best effort here.
        let _ = self.audit.append(AuditEntry {
            at: now,
            principal: ticket.principal,
            kind,
            target: ticket.target,
            command: Some(command),
            detail: failure.clone().unwrap_or_default(),
        });
        events.push(Event::CommandFinished {
            command,
            series: ticket.series,
            failure,
            at: now,
        });
        self.bus.publish_all(&events);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::AuditError;
    use crate::grants::Scope;
    use crate::registry::tests::{ON_OFF, two_gang_switch};

    const OWNER: Principal = Principal::User(1);
    const AGENT: Principal = Principal::Agent(1);

    fn core_with_switch() -> (Core, CapabilityRef) {
        let mut core = Core::in_memory();
        let device = core.declare(two_gang_switch()).unwrap();
        core.adopt(device).unwrap();
        core.grants_mut()
            .grant(OWNER, Scope::All, Privilege::Admin, None);
        (
            core,
            CapabilityRef {
                device,
                endpoint: 1,
                capability: ON_OFF,
            },
        )
    }

    fn kinds(core: &Core) -> Vec<AuditKind> {
        core.audit()
            .records()
            .iter()
            .map(|r| r.entry.kind)
            .collect()
    }

    #[test]
    fn plugin_upgrade_adds_readings_and_preserves_state_and_permissions() {
        let (mut core, target) = core_with_switch();
        core.ingest("test", "switch-1", 1, &ON_OFF, Value::Bool(true), 100)
            .unwrap();
        let original = core.registry().capability(&target).unwrap().series;
        let mut spec = two_gang_switch();
        let mut sensor = crate::registry::tests::on_off();
        sensor.id = CapabilityId::Extension("x.test.charging".into());
        sensor.access = crate::model::Access::READ;
        let mut control = crate::registry::tests::on_off();
        control.id = CapabilityId::Extension("x.test.new-control".into());
        spec.endpoints[0]
            .capabilities
            .extend([sensor.clone(), control]);
        for _ in 0..2 {
            assert_eq!(core.declare(spec.clone()).unwrap(), target.device);
        }
        assert_eq!(
            core.registry().capability(&target).unwrap().series,
            original
        );
        assert_eq!(
            core.read(&OWNER, &target, 101).unwrap().effective(),
            Some(&Value::Bool(true))
        );
        let device = core.registry().device(target.device).unwrap();
        assert_eq!(device.endpoints[0].capabilities.len(), 2);
        assert_eq!(device.lifecycle, Lifecycle::Ready);
        core.ingest("test", "switch-1", 1, &sensor.id, Value::Bool(false), 102)
            .unwrap();
        let reading = CapabilityRef {
            capability: sensor.id,
            ..target
        };
        assert_eq!(
            core.read(&OWNER, &reading, 102).unwrap().effective(),
            Some(&Value::Bool(false))
        );
    }

    #[test]
    fn an_observation_updates_state_events_and_telemetry() {
        let (mut core, target) = core_with_switch();
        let events = core.bus_mut().subscribe(8);

        core.ingest("test", "switch-1", 1, &ON_OFF, Value::Bool(true), 100)
            .unwrap();

        let state = core.read(&OWNER, &target, 100).unwrap();
        assert_eq!(state.effective(), Some(&Value::Bool(true)));
        assert!(matches!(
            events.try_recv(),
            Ok(Event::StateChanged { at: 100, .. })
        ));
        let rows = core.telemetry_mut().drain(10);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].value, 1.0);
    }

    #[test]
    fn a_plugin_cannot_speak_for_a_device_it_does_not_own() {
        let (mut core, _) = core_with_switch();
        let result = core.ingest("other", "switch-1", 1, &ON_OFF, Value::Bool(true), 1);
        assert!(matches!(result, Err(IngestError::UnknownDevice { .. })));
        let result = core.ingest("test", "switch-1", 1, &ON_OFF, Value::Float(2.0), 1);
        assert!(matches!(result, Err(IngestError::Rejected(_))));
    }

    #[test]
    fn a_denied_action_is_audited_and_changes_nothing() {
        let (mut core, target) = core_with_switch();
        let result = core.request_set(&AGENT, &target, Value::Bool(true), 10, 1_000);
        assert_eq!(result, Err(Refusal::Denied));
        assert_eq!(kinds(&core), [AuditKind::ActionDenied]);
        assert_eq!(core.read(&OWNER, &target, 10).unwrap().desired, None);
        assert_eq!(core.read(&AGENT, &target, 10), Err(Refusal::Denied));
    }

    #[test]
    fn the_audit_record_exists_before_the_command_can_be_delivered() {
        let (mut core, target) = core_with_switch();
        let ticket = core
            .request_set(&OWNER, &target, Value::Bool(true), 10, 1_000)
            .unwrap();

        // Nothing has been sent anywhere yet, and the record is already there.
        let records = core.audit().records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].seq, ticket.command);
        assert_eq!(records[0].entry.kind, AuditKind::ActionRequested);
        assert_eq!(
            (ticket.plugin.as_str(), ticket.device_key.as_str()),
            ("test", "switch-1")
        );

        let state = core.read(&OWNER, &target, 10).unwrap();
        assert_eq!(state.optimistic, Some(Value::Bool(true)));

        core.begin_delivery(ticket.command, 20).unwrap();
        core.complete(ticket.command, None, 30).unwrap();
        assert_eq!(
            kinds(&core),
            [AuditKind::ActionRequested, AuditKind::ActionSucceeded]
        );
        assert_eq!(
            core.complete(ticket.command, None, 31),
            Err(Refusal::UnknownCommand)
        );
    }

    #[test]
    fn an_expired_command_is_not_delivered_and_state_reverts() {
        let (mut core, target) = core_with_switch();
        core.ingest("test", "switch-1", 1, &ON_OFF, Value::Bool(false), 1)
            .unwrap();
        let ticket = core
            .request_set(&OWNER, &target, Value::Bool(true), 10, 500)
            .unwrap();

        assert_eq!(
            core.begin_delivery(ticket.command, 510),
            Err(Refusal::Expired)
        );
        assert_eq!(
            kinds(&core),
            [AuditKind::ActionRequested, AuditKind::ActionExpired]
        );
        let state = core.read(&OWNER, &target, 510).unwrap();
        assert_eq!(state.effective(), Some(&Value::Bool(false)));
        assert_eq!(state.desired, None);
    }

    #[test]
    fn a_failed_command_is_audited_and_announced() {
        let (mut core, target) = core_with_switch();
        let ticket = core
            .request_set(&OWNER, &target, Value::Bool(true), 10, 500)
            .unwrap();
        let events = core.bus_mut().subscribe(8);
        core.complete(
            ticket.command,
            Some("ERR IR transmitter not ready".into()),
            20,
        )
        .unwrap();
        assert_eq!(
            kinds(&core),
            [AuditKind::ActionRequested, AuditKind::ActionFailed]
        );
        assert!(events.try_iter().any(|e| matches!(
            e,
            Event::CommandFinished {
                failure: Some(_),
                ..
            }
        )));
    }

    #[test]
    fn invalid_and_unwanted_commands_are_refused() {
        let (mut core, target) = core_with_switch();
        let wrong_type = core.request_set(&OWNER, &target, Value::Float(1.0), 1, 100);
        assert!(matches!(wrong_type, Err(Refusal::Invalid(_))));

        core.registry
            .transition(target.device, Lifecycle::Disabled)
            .unwrap();
        let disabled = core.request_set(&OWNER, &target, Value::Bool(true), 1, 100);
        assert_eq!(disabled, Err(Refusal::NotAccepting(Lifecycle::Disabled)));
        assert_eq!(
            kinds(&core),
            [AuditKind::ActionRejected, AuditKind::ActionRejected]
        );
    }

    struct BrokenAudit;

    impl AuditLog for BrokenAudit {
        fn append(&mut self, _: AuditEntry) -> Result<u64, AuditError> {
            Err(AuditError("disk full".into()))
        }
    }

    #[test]
    fn no_audit_no_action() {
        let mut core = Core::new(BrokenAudit, 16);
        let device = core.declare(two_gang_switch()).unwrap();
        core.adopt(device).unwrap();
        core.grants_mut()
            .grant(OWNER, Scope::All, Privilege::Admin, None);
        let target = CapabilityRef {
            device,
            endpoint: 1,
            capability: ON_OFF,
        };

        let result = core.request_set(&OWNER, &target, Value::Bool(true), 1, 100);
        assert_eq!(result, Err(Refusal::AuditUnavailable));
        assert_eq!(core.read(&OWNER, &target, 1).unwrap().desired, None);
    }

    #[test]
    fn a_principal_sees_only_devices_it_has_a_grant_on() {
        let (mut core, target) = core_with_switch();
        assert!(core.visible_devices(&AGENT, 0).is_empty());
        core.grants_mut()
            .grant(AGENT, Scope::Capability(target), Privilege::View, None);
        assert_eq!(core.visible_devices(&AGENT, 0).len(), 1);
    }
}
