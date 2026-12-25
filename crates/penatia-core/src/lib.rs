//! The Penatia kernel (DR-0010).
//!
//! Registry, state machine, ingest, scheduler, event bus, grant evaluation and
//! audit — and nothing that faces a user or a protocol. This crate has no
//! transport, no UI, no database client and no async runtime; it names no
//! vendor and no protocol. Applications and plugins sit outside it and reach it
//! through [`Core`].
//!
//! Time is always passed in (`now`), never read from the environment, so every
//! rule in here is testable without a clock.

pub mod audit;
pub mod core;
pub mod events;
pub mod grants;
pub mod ingest;
pub mod locations;
pub mod model;
pub mod registry;
pub mod scheduler;
pub mod state;

pub use crate::core::{Core, Refusal, Ticket};
pub use crate::model::{
    Access, CapabilityId, CapabilityRef, CapabilitySchema, DeviceId, Fidelity, Lifecycle,
    Principal, Privilege, SeriesId, UnixMillis, Value, ValueType,
};
