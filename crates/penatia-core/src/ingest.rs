//! Ingest: validate observations against the capability schema, then queue
//! them for the telemetry writer.

use std::collections::VecDeque;

use crate::model::{CapabilitySchema, DeviceId, SeriesId, UnixMillis, Value, ValueType};

#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum Rejection {
    #[error("expected {expected:?}, got {got:?}")]
    WrongType { expected: ValueType, got: Value },
    #[error("null is not allowed here")]
    NullNotAllowed,
    #[error("{value} is not a finite number")]
    NotFinite { value: f64 },
    #[error("{value} is outside {min:?}..={max:?}")]
    OutOfRange {
        value: f64,
        min: Option<f64>,
        max: Option<f64>,
    },
}

/// Check a value against the schema: type, nullability, range. An integer is
/// accepted where a float is declared.
pub fn validate(schema: &CapabilitySchema, value: &Value) -> Result<(), Rejection> {
    let wrong = || Rejection::WrongType {
        expected: schema.value_type,
        got: value.clone(),
    };
    let number = match (schema.value_type, value) {
        (_, Value::Null) => {
            return if schema.access.nullable {
                Ok(())
            } else {
                Err(Rejection::NullNotAllowed)
            };
        }
        (ValueType::Bool, Value::Bool(_)) | (ValueType::Text, Value::Text(_)) => return Ok(()),
        (ValueType::Int | ValueType::Float, Value::Int(_))
        | (ValueType::Float, Value::Float(_)) => value.as_f64().ok_or_else(wrong)?,
        _ => return Err(wrong()),
    };
    if !number.is_finite() {
        return Err(Rejection::NotFinite { value: number });
    }
    let below = schema.min.is_some_and(|min| number < min);
    let above = schema.max.is_some_and(|max| number > max);
    if below || above {
        return Err(Rejection::OutOfRange {
            value: number,
            min: schema.min,
            max: schema.max,
        });
    }
    Ok(())
}

/// One row bound for `telemetry.telemetry (ts, device_id, metric_id, value)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    pub at: UnixMillis,
    pub device: DeviceId,
    pub series: SeriesId,
    pub value: f64,
}

/// The bounded buffer between ingest and the writer (RFC 0003 §4).
///
/// `push` never blocks and never grows past `capacity`. When full it coalesces
/// per series — the newest sample replaces the queued one for the same series —
/// and otherwise evicts the oldest sample. Either way the drop is counted. A
/// slow database costs history resolution, never liveness.
#[derive(Debug)]
pub struct CoalescingQueue {
    capacity: usize,
    samples: VecDeque<Sample>,
    dropped: u64,
}

impl CoalescingQueue {
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "a queue needs room for one sample");
        Self {
            capacity,
            samples: VecDeque::with_capacity(capacity),
            dropped: 0,
        }
    }

    pub fn push(&mut self, sample: Sample) {
        if self.samples.len() < self.capacity {
            self.samples.push_back(sample);
            return;
        }
        self.dropped += 1;
        if let Some(queued) = self
            .samples
            .iter_mut()
            .rev()
            .find(|s| s.series == sample.series)
        {
            *queued = sample;
        } else {
            self.samples.pop_front();
            self.samples.push_back(sample);
        }
    }

    /// Take up to `max` samples, oldest first: one `COPY` batch.
    pub fn drain(&mut self, max: usize) -> Vec<Sample> {
        let n = max.min(self.samples.len());
        self.samples.drain(..n).collect()
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// The age of the oldest queued sample.
    pub fn oldest_at(&self) -> Option<UnixMillis> {
        self.samples.front().map(|s| s.at)
    }
}

/// Write when the buffer reaches N rows or T ms, whichever comes first.
#[derive(Clone, Copy, Debug)]
pub struct BatchPolicy {
    pub max_rows: usize,
    pub max_age_ms: i64,
}

impl BatchPolicy {
    pub fn due(&self, queue: &CoalescingQueue, now: UnixMillis) -> bool {
        queue.len() >= self.max_rows
            || queue
                .oldest_at()
                .is_some_and(|oldest| now - oldest >= self.max_age_ms)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("telemetry write failed: {0}")]
pub struct SinkError(pub String);

/// Where batches go. (`penatia-store` writes batches to
/// `telemetry.telemetry` directly from the queue; nothing implements this
/// trait yet.)
pub trait TelemetrySink {
    fn write_batch(&mut self, rows: &[Sample]) -> Result<(), SinkError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Access, CapabilityId, Fidelity};

    fn setpoint() -> CapabilitySchema {
        CapabilitySchema {
            id: CapabilityId::matter(0x0201, 0x0011),
            value_type: ValueType::Float,
            access: Access::READ_WRITE,
            unit: Some("°C".into()),
            min: Some(18.0),
            max: Some(32.0),
            fidelity: Fidelity::Assumed,
        }
    }

    fn sample(series: i64, at: UnixMillis, value: f64) -> Sample {
        Sample {
            at,
            device: DeviceId(1),
            series: SeriesId(series),
            value,
        }
    }

    #[test]
    fn validates_type_range_and_null() {
        let schema = setpoint();
        assert_eq!(validate(&schema, &Value::Float(24.5)), Ok(()));
        assert_eq!(validate(&schema, &Value::Int(24)), Ok(()));
        assert!(matches!(
            validate(&schema, &Value::Float(17.5)),
            Err(Rejection::OutOfRange { .. })
        ));
        assert!(matches!(
            validate(&schema, &Value::Bool(true)),
            Err(Rejection::WrongType { .. })
        ));
        assert_eq!(
            validate(&schema, &Value::Null),
            Err(Rejection::NullNotAllowed)
        );
        assert!(matches!(
            validate(&schema, &Value::Float(f64::NAN)),
            Err(Rejection::NotFinite { .. })
        ));

        let nullable = CapabilitySchema {
            access: Access::READ.nullable(),
            ..schema
        };
        assert_eq!(validate(&nullable, &Value::Null), Ok(()));
    }

    #[test]
    fn a_full_queue_keeps_the_latest_sample_of_a_series() {
        let mut queue = CoalescingQueue::new(2);
        queue.push(sample(1, 10, 1.0));
        queue.push(sample(2, 11, 2.0));
        queue.push(sample(1, 12, 1.5));
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.dropped(), 1);
        assert_eq!(queue.drain(10), [sample(1, 12, 1.5), sample(2, 11, 2.0)]);
    }

    #[test]
    fn a_full_queue_evicts_the_oldest_when_the_series_is_new() {
        let mut queue = CoalescingQueue::new(2);
        queue.push(sample(1, 10, 1.0));
        queue.push(sample(2, 11, 2.0));
        queue.push(sample(3, 12, 3.0));
        assert_eq!(queue.dropped(), 1);
        assert_eq!(queue.drain(10), [sample(2, 11, 2.0), sample(3, 12, 3.0)]);
    }

    #[test]
    fn a_batch_is_due_by_size_or_by_age() {
        let policy = BatchPolicy {
            max_rows: 2,
            max_age_ms: 500,
        };
        let mut queue = CoalescingQueue::new(8);
        assert!(!policy.due(&queue, 0));
        queue.push(sample(1, 1_000, 1.0));
        assert!(!policy.due(&queue, 1_100));
        assert!(policy.due(&queue, 1_500));
        queue.push(sample(2, 1_050, 2.0));
        assert!(policy.due(&queue, 1_060));
        assert_eq!(queue.drain(1).len(), 1);
        assert_eq!(queue.len(), 1);
    }
}
