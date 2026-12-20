//! The audit log: an append-only record of every action, granted or denied.

use serde::Serialize;

use crate::model::{CapabilityRef, Principal, UnixMillis};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditKind {
    /// Written before the plugin is called (RFC 0003: audit before effect).
    ActionRequested,
    ActionDenied,
    ActionRejected,
    ActionExpired,
    ActionSucceeded,
    ActionFailed,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AuditEntry {
    pub at: UnixMillis,
    pub principal: Principal,
    pub kind: AuditKind,
    pub target: CapabilityRef,
    /// The command this entry belongs to: the sequence number of its
    /// `ActionRequested` entry.
    pub command: Option<u64>,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AuditRecord {
    pub seq: u64,
    #[serde(flatten)]
    pub entry: AuditEntry,
}

#[derive(Debug, thiserror::Error)]
#[error("audit log unavailable: {0}")]
pub struct AuditError(pub String);

/// Append-only by construction: there is no update and no delete.
pub trait AuditLog {
    /// Returns the sequence number of the new record.
    fn append(&mut self, entry: AuditEntry) -> Result<u64, AuditError>;
}

/// Writes one entry to durable storage and returns its sequence number.
pub type DurableWriter = Box<dyn FnMut(&AuditEntry) -> Result<u64, AuditError> + Send>;

/// How many records [`MemoryAudit`] keeps for reading once it has a durable
/// writer. The durable log has all of them.
const WINDOW: usize = 1024;

/// The log the core holds. On its own it is in memory only. With a durable
/// writer ([`MemoryAudit::durable`]) every entry is written through *before*
/// it counts as recorded — if the write fails, `append` fails and the action
/// does not happen — and memory is only a window of recent records to read.
#[derive(Default)]
pub struct MemoryAudit {
    records: Vec<AuditRecord>,
    writer: Option<DurableWriter>,
}

impl std::fmt::Debug for MemoryAudit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryAudit")
            .field("records", &self.records.len())
            .field("durable", &self.writer.is_some())
            .finish()
    }
}

impl MemoryAudit {
    pub fn new() -> Self {
        Self::default()
    }

    /// A log backed by `writer` (`app.audit`), starting with the `recent`
    /// records already stored there, oldest first.
    pub fn durable(writer: DurableWriter, recent: Vec<AuditRecord>) -> Self {
        Self {
            records: recent,
            writer: Some(writer),
        }
    }

    /// Oldest first. Everything when in memory only; the recent window when
    /// durable.
    pub fn records(&self) -> &[AuditRecord] {
        &self.records
    }
}

impl AuditLog for MemoryAudit {
    fn append(&mut self, entry: AuditEntry) -> Result<u64, AuditError> {
        let seq = match &mut self.writer {
            Some(writer) => {
                let seq = writer(&entry)?;
                if self.records.len() >= WINDOW {
                    self.records.drain(..WINDOW / 2);
                }
                seq
            }
            None => self.records.len() as u64 + 1,
        };
        self.records.push(AuditRecord { seq, entry });
        Ok(seq)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CapabilityId, DeviceId, Principal};

    fn entry() -> AuditEntry {
        AuditEntry {
            at: 1,
            principal: Principal::User(1),
            kind: AuditKind::ActionRequested,
            target: CapabilityRef {
                device: DeviceId(1),
                endpoint: 1,
                capability: CapabilityId::matter(6, 0),
            },
            command: None,
            detail: String::new(),
        }
    }

    #[test]
    fn a_durable_log_takes_its_sequence_from_the_writer() {
        let mut next = 40;
        let mut log = MemoryAudit::durable(
            Box::new(move |_| {
                next += 1;
                Ok(next)
            }),
            Vec::new(),
        );
        assert_eq!(log.append(entry()).unwrap(), 41);
        assert_eq!(log.records()[0].seq, 41);
    }

    #[test]
    fn an_entry_that_cannot_be_stored_is_not_recorded() {
        let mut log = MemoryAudit::durable(
            Box::new(|_| Err(AuditError("database down".into()))),
            Vec::new(),
        );
        assert!(log.append(entry()).is_err());
        assert!(log.records().is_empty());
    }

    #[test]
    fn a_durable_log_keeps_only_a_window_in_memory() {
        let mut next = 0;
        let mut log = MemoryAudit::durable(
            Box::new(move |_| {
                next += 1;
                Ok(next)
            }),
            Vec::new(),
        );
        for _ in 0..(WINDOW * 3) {
            log.append(entry()).unwrap();
        }
        assert!(log.records().len() <= WINDOW);
        assert_eq!(log.records().last().unwrap().seq, (WINDOW * 3) as u64);
    }
}
