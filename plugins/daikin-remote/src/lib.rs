//! Penatia device plugin for [daikin-remote]: a LilyGo T-Display board that
//! emulates the Daikin ARC466A41 infrared remote and, on the SF32 variant,
//! carries a BME280 room sensor.
//!
//! The board has no network API. It exposes a line-oriented serial console
//! (`ac on`, `ac temp 24.5`, `ac json`, …), so this plugin comes in over
//! `host.serial` (RFC 0003).
//!
//! Layout:
//!
//! * [`protocol`] — the console's lines: what to write, how to read replies.
//! * [`model`] — Device → Endpoint → Capability, and the capability ↔ command map.
//! * [`driver`] — the actor: a pure state machine from events to outputs.
//! * `guest` — the WIT glue; only compiled for `wasm32`.
//!
//! Everything but `guest` is plain Rust with no host imports, so it is tested
//! natively with `cargo test`.
//!
//! [daikin-remote]: https://github.com/conol-tony/daikin-remote

pub mod driver;
pub mod model;
pub mod protocol;

#[cfg(target_arch = "wasm32")]
mod guest;
