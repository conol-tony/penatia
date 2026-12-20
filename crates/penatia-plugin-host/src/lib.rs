//! The plugin host (RFC 0003, DR-0002, DR-0011).
//!
//! * [`manifest`] — what a plugin declares and is granted.
//! * [`artifact`] — install-time checks: a signed `.wasm` component, never
//!   precompiled code.
//! * [`runtime`] — Wasmtime: JIT on load, an epoch deadline on every call, a
//!   memory limit on every store.
//! * [`host`] — the host imports, each checked against the manifest at call
//!   time.
//! * [`io`] — the backends behind the imports (serial ports, key-value store).
//! * [`bridge`] — plugin declarations and effects into the core.
//!
//! What is here is the synchronous heart: load, instantiate, call. The actor
//! around it — a thread per instance, the event queue, timers, restart with
//! backoff — is not written yet.

pub mod artifact;
pub mod bridge;
pub mod host;
pub mod io;
pub mod manifest;
pub mod runtime;

pub use host::bindings::penatia::plugin::types;
pub use manifest::Manifest;
pub use runtime::{Applied, CallError, HostConfig, PluginInstance, PluginRuntime, TimerRequest};
