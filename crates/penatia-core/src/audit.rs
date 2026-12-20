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

/// In-memory log. The durable one is `app.audit`, where a trigger refuses
/// UPDATE and DELETE; its writer is not written yet.
#[derive(Debug, Default)]
pub struct MemoryAudit {
    records: Vec<AuditRecord>,
}

impl MemoryAudit {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn records(&self) -> &[AuditRecord] {
        &self.records
    }
}

impl AuditLog for MemoryAudit {
    fn append(&mut self, entry: AuditEntry) -> Result<u64, AuditError> {
        let seq = self.records.len() as u64 + 1;
        self.records.push(AuditRecord { seq, entry });
        Ok(seq)
    }
}
