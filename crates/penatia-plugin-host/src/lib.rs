//! The plugin host (RFC 0003, DR-0002, DR-0011).
//!
//! * [`manifest`] — what a plugin declares and is granted.
//! * [`artifact`] — install-time checks: a signed `.wasm` component, never
//!   precompiled code.
//! * [`runtime`] — Wasmtime: JIT on load, an epoch deadline on every call, a
//!   memory limit on every store.
//! * [`host`] — the host imports, each checked against the manifest at call
//!   time.
//! * [`io`] — the traits behind the imports (serial ports, key-value store).
//! * [`bridge`] — plugin declarations and effects into the core.
//!
//! * [`serial`] — real serial ports: a local device or a TCP serial bridge.
//! * [`runner`] — the actor around an instance: its own thread, an event
//!   queue, timers, restart with backoff, teardown on shutdown.

pub mod artifact;
pub mod bridge;
pub mod host;
pub mod io;
pub mod manifest;
pub mod runner;
pub mod runtime;
pub mod serial;
pub mod session;

pub use host::bindings::penatia::plugin::types;
pub use manifest::Manifest;
pub use runtime::{Applied, CallError, HostConfig, PluginInstance, PluginRuntime, TimerRequest};
