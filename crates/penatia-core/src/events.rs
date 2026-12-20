//! The in-process event bus.

use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};

use serde::Serialize;

use crate::model::{DeviceId, SeriesId, UnixMillis, Value};
use crate::state::Availability;

/// A fact that happened.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    DeviceDiscovered {
        device: DeviceId,
    },
    /// The effective value of a capability changed.
    StateChanged {
        series: SeriesId,
        value: Value,
        at: UnixMillis,
    },
    /// Fires once per transition, not once per poll.
    AvailabilityChanged {
        device: DeviceId,
        availability: Availability,
        at: UnixMillis,
    },
    CommandFinished {
        command: u64,
        series: SeriesId,
        failure: Option<String>,
        at: UnixMillis,
    },
}

struct Subscriber {
    sender: SyncSender<Event>,
    lagged: u64,
}

/// Bounded broadcast. A subscriber that does not keep up loses events and the
/// loss is counted; the publisher never blocks. This is a live feed, not a
/// durable log: resumable delivery needs the `app` event table, which is not
/// written yet.
#[derive(Default)]
pub struct EventBus {
    subscribers: Vec<Subscriber>,
    lagged_total: u64,
}

impl EventBus {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn subscribe(&mut self, capacity: usize) -> Receiver<Event> {
        let (sender, receiver) = sync_channel(capacity);
        self.subscribers.push(Subscriber { sender, lagged: 0 });
        receiver
    }

    pub fn publish(&mut self, event: &Event) {
        let mut lagged = 0;
        self.subscribers.retain_mut(
            |subscriber| match subscriber.sender.try_send(event.clone()) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => {
                    subscriber.lagged += 1;
                    lagged += 1;
                    true
                }
                Err(TrySendError::Disconnected(_)) => false,
            },
        );
        self.lagged_total += lagged;
    }

    pub fn publish_all(&mut self, events: &[Event]) {
        for event in events {
            self.publish(event);
        }
    }

    pub fn subscriber_count(&self) -> usize {
        self.subscribers.len()
    }

    /// Events dropped because a subscriber's queue was full.
    pub fn lagged(&self) -> u64 {
        self.lagged_total
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn discovered(n: i64) -> Event {
        Event::DeviceDiscovered {
            device: DeviceId(n),
        }
    }

    #[test]
    fn every_subscriber_sees_every_event() {
        let mut bus = EventBus::new();
        let a = bus.subscribe(4);
        let b = bus.subscribe(4);
        bus.publish_all(&[discovered(1), discovered(2)]);
        assert_eq!(
            a.try_iter().collect::<Vec<_>>(),
            [discovered(1), discovered(2)]
        );
        assert_eq!(b.try_iter().count(), 2);
    }

    #[test]
    fn a_slow_subscriber_loses_events_without_blocking_the_publisher() {
        let mut bus = EventBus::new();
        let slow = bus.subscribe(1);
        let fast = bus.subscribe(8);
        bus.publish_all(&[discovered(1), discovered(2), discovered(3)]);
        assert_eq!(slow.try_iter().collect::<Vec<_>>(), [discovered(1)]);
        assert_eq!(fast.try_iter().count(), 3);
        assert_eq!(bus.lagged(), 2);
    }

    #[test]
    fn a_dropped_subscriber_is_forgotten() {
        let mut bus = EventBus::new();
        drop(bus.subscribe(1));
        bus.publish(&discovered(1));
        assert_eq!(bus.subscriber_count(), 0);
        assert_eq!(bus.lagged(), 0);
    }
}
