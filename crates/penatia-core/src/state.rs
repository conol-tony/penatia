//! The state machine: reported, desired and optimistic state, and availability.
//!
//! This is the single writer of state. It is a plain struct with `&mut`
//! methods; whoever embeds the core runs it as one actor.

use std::collections::HashMap;

use serde::Serialize;

use crate::events::Event;
use crate::model::{DeviceId, Fidelity, SeriesId, UnixMillis, Value};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Availability {
    /// Never seen yet.
    #[default]
    Unknown,
    Available,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Stamped {
    pub value: Value,
    pub at: UnixMillis,
}

/// The three views of one capability.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CapabilityState {
    /// The last value the device reported — or, for [`Fidelity::Assumed`], the
    /// last value a command was acknowledged for.
    pub reported: Option<Stamped>,
    /// What the system wants, until the device agrees or the command fails.
    pub desired: Option<Stamped>,
    /// Shown while a command is in flight.
    pub optimistic: Option<Value>,
    pub fidelity: Fidelity,
}

impl CapabilityState {
    /// What a reader should see: optimistic while a command is in flight,
    /// otherwise reported. `None` is "unknown".
    pub fn effective(&self) -> Option<&Value> {
        self.optimistic
            .as_ref()
            .or(self.reported.as_ref().map(|s| &s.value))
    }
}

#[derive(Debug, Default)]
pub struct StateMachine {
    capabilities: HashMap<SeriesId, CapabilityState>,
    availability: HashMap<DeviceId, Availability>,
}

impl StateMachine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start tracking a capability. Its state is unknown until something is
    /// observed.
    pub fn track(&mut self, series: SeriesId, fidelity: Fidelity) {
        self.capabilities.entry(series).or_insert(CapabilityState {
            reported: None,
            desired: None,
            optimistic: None,
            fidelity,
        });
    }

    pub fn get(&self, series: SeriesId) -> Option<&CapabilityState> {
        self.capabilities.get(&series)
    }

    pub fn availability(&self, device: DeviceId) -> Availability {
        self.availability.get(&device).copied().unwrap_or_default()
    }

    /// The device reported a value. A report equal to desired completes the
    /// reconciliation. A report that differs from desired leaves desired in
    /// place: whether the system then re-sends or yields to whoever changed
    /// the device is not settled in the design.
    pub fn observe(&mut self, series: SeriesId, value: Value, at: UnixMillis) -> Vec<Event> {
        let Some(state) = self.capabilities.get_mut(&series) else {
            return Vec::new();
        };
        let before = state.effective().cloned();
        if state.desired.as_ref().is_some_and(|d| d.value == value) {
            state.desired = None;
            state.optimistic = None;
        }
        state.reported = Some(Stamped { value, at });
        Self::change_event(series, before.as_ref(), state, at)
    }

    /// A command was accepted for delivery: remember what is wanted and show it
    /// optimistically.
    pub fn set_desired(&mut self, series: SeriesId, value: Value, at: UnixMillis) -> Vec<Event> {
        let Some(state) = self.capabilities.get_mut(&series) else {
            return Vec::new();
        };
        let before = state.effective().cloned();
        state.desired = Some(Stamped {
            value: value.clone(),
            at,
        });
        state.optimistic = Some(value);
        Self::change_event(series, before.as_ref(), state, at)
    }

    /// The plugin said the command went out. A reporting device still has to
    /// confirm; an assumed one never will, so the command itself becomes the
    /// state.
    pub fn command_succeeded(&mut self, series: SeriesId, at: UnixMillis) -> Vec<Event> {
        let Some(state) = self.capabilities.get_mut(&series) else {
            return Vec::new();
        };
        if state.fidelity == Fidelity::Reported {
            return Vec::new();
        }
        let before = state.effective().cloned();
        if let Some(desired) = state.desired.take() {
            state.reported = Some(Stamped {
                value: desired.value,
                at,
            });
        }
        state.optimistic = None;
        Self::change_event(series, before.as_ref(), state, at)
    }

    /// A failed or expired command reverts optimistic to reported.
    pub fn command_failed(&mut self, series: SeriesId, at: UnixMillis) -> Vec<Event> {
        let Some(state) = self.capabilities.get_mut(&series) else {
            return Vec::new();
        };
        let before = state.effective().cloned();
        state.desired = None;
        state.optimistic = None;
        Self::change_event(series, before.as_ref(), state, at)
    }

    pub fn set_availability(
        &mut self,
        device: DeviceId,
        available: bool,
        at: UnixMillis,
    ) -> Vec<Event> {
        let availability = if available {
            Availability::Available
        } else {
            Availability::Unavailable
        };
        if self.availability.insert(device, availability) == Some(availability) {
            return Vec::new();
        }
        vec![Event::AvailabilityChanged {
            device,
            availability,
            at,
        }]
    }

    fn change_event(
        series: SeriesId,
        before: Option<&Value>,
        state: &CapabilityState,
        at: UnixMillis,
    ) -> Vec<Event> {
        match state.effective() {
            Some(now) if before != Some(now) => {
                vec![Event::StateChanged {
                    series,
                    value: now.clone(),
                    at,
                }]
            }
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: SeriesId = SeriesId(1);

    fn machine(fidelity: Fidelity) -> StateMachine {
        let mut machine = StateMachine::new();
        machine.track(S, fidelity);
        machine
    }

    fn effective(machine: &StateMachine) -> Option<Value> {
        machine.get(S).unwrap().effective().cloned()
    }

    #[test]
    fn state_is_unknown_until_observed() {
        let machine = machine(Fidelity::Reported);
        assert_eq!(effective(&machine), None);
        assert_eq!(machine.availability(DeviceId(1)), Availability::Unknown);
    }

    #[test]
    fn only_a_change_emits_an_event() {
        let mut machine = machine(Fidelity::Reported);
        assert_eq!(machine.observe(S, Value::Float(22.0), 1).len(), 1);
        assert!(machine.observe(S, Value::Float(22.0), 2).is_empty());
        assert_eq!(machine.get(S).unwrap().reported.as_ref().unwrap().at, 2);
        assert_eq!(machine.observe(S, Value::Float(22.5), 3).len(), 1);
    }

    #[test]
    fn a_reporting_device_stays_optimistic_until_it_confirms() {
        let mut machine = machine(Fidelity::Reported);
        machine.observe(S, Value::Bool(false), 1);
        machine.set_desired(S, Value::Bool(true), 2);
        assert_eq!(effective(&machine), Some(Value::Bool(true)));

        assert!(machine.command_succeeded(S, 3).is_empty());
        assert!(
            machine.get(S).unwrap().desired.is_some(),
            "still waiting for the device"
        );

        machine.observe(S, Value::Bool(true), 4);
        let state = machine.get(S).unwrap();
        assert_eq!(state.desired, None);
        assert_eq!(state.optimistic, None);
        assert_eq!(state.reported.as_ref().unwrap().value, Value::Bool(true));
    }

    #[test]
    fn a_failed_command_reverts_to_reported() {
        let mut machine = machine(Fidelity::Reported);
        machine.observe(S, Value::Bool(false), 1);
        machine.set_desired(S, Value::Bool(true), 2);
        let events = machine.command_failed(S, 3);
        assert_eq!(effective(&machine), Some(Value::Bool(false)));
        assert_eq!(
            events,
            [Event::StateChanged {
                series: S,
                value: Value::Bool(false),
                at: 3
            }]
        );
    }

    #[test]
    fn an_assumed_capability_takes_the_acknowledged_command_as_state() {
        let mut machine = machine(Fidelity::Assumed);
        machine.set_desired(S, Value::Float(24.5), 1);
        machine.command_succeeded(S, 2);
        let state = machine.get(S).unwrap();
        assert_eq!(
            state.reported,
            Some(Stamped {
                value: Value::Float(24.5),
                at: 2
            })
        );
        assert_eq!(state.desired, None);
        assert_eq!(state.optimistic, None);
    }

    #[test]
    fn availability_fires_once_per_transition() {
        let mut machine = machine(Fidelity::Reported);
        let device = DeviceId(7);
        assert_eq!(machine.set_availability(device, true, 1).len(), 1);
        assert!(machine.set_availability(device, true, 2).is_empty());
        assert_eq!(machine.set_availability(device, false, 3).len(), 1);
        assert_eq!(machine.availability(device), Availability::Unavailable);
    }
}
