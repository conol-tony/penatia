# Penatia

The private, AI-native layer of the home: one Rust binary plus one PostgreSQL
on a Raspberry Pi class machine. It connects devices through sandboxed plugins,
keeps the data in the house, and lets people and their agents act on it through
one permissioned contract.

**Status: v0.1 skeleton.** The structure, the plugin contract and the first
device plugin are real and tested. It is not a working gateway yet — see
[`docs/SKELETON.md`](docs/SKELETON.md) for exactly what runs and what is
stubbed.

## Layout

```
crates/
  penatia-core/         the kernel: registry, state machine, ingest, scheduler,
                        event bus, grants, audit. No transport, UI or protocol.
  penatia-plugin-host/  Wasmtime Component Model host: manifest, install checks,
                        host imports, epoch deadlines, store limits, core bridge.
  penatia-app-http/     first-party northbound app: the HTTP API (axum).
  penatia/              the `penatia` binary and CLI.
wit/plugin.wit          the plugin contract (RFC 0003).
plugins/
  daikin-remote/        first device plugin: Daikin ARC466A41 IR remote emulator
                        over host.serial.
  test-fixture/         a misbehaving plugin the host tests load.
migrations/             SQL for database `penatia`, schemas `app` and `telemetry`.
xtask/                  builds plugin crates into Wasm components.
deploy/Dockerfile       the single image.
.github/workflows/      CI and release.
```

## Build and test

Needs Rust (the channel, components and the `wasm32-unknown-unknown` target
come from `rust-toolchain.toml`). No other tool.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace      # also builds the plugins to Wasm and runs them
cargo build --workspace
cargo deny check licenses   # needs cargo-deny

cargo xtask plugins         # package the plugins into target/plugins/
```

The plugin-host tests compile `plugins/daikin-remote` and `plugins/test-fixture`
to real Wasm components and run them in Wasmtime, so the first `cargo test`
takes a few minutes.

## Try it

```sh
cargo xtask plugins
cargo run -p penatia -- plugin check target/plugins/daikin-remote/plugin.toml
cargo run -p penatia -- migrations

PENATIA_DEV_TOKEN=dev cargo run -p penatia -- serve
curl -H 'Authorization: Bearer dev' http://127.0.0.1:8080/api/v1/devices
```

`serve` runs the HTTP API on an in-memory core. It loads no plugins and talks to
no database yet, so the device list is empty.

## Database

One database `penatia`, two schemas, two roles (DR-0009). See
[`migrations/README.md`](migrations/README.md).

## The first device: daikin-remote

[`conol-tony/daikin-remote`](https://github.com/conol-tony/daikin-remote) is
firmware for a LilyGo T-Display that emulates the Daikin ARC466A41 infrared
remote. It has no network API, only a serial console, so the plugin reaches it
through `host.serial`. The capability map is in
[`plugins/daikin-remote/src/model.rs`](plugins/daikin-remote/src/model.rs) and
in `docs/SKELETON.md`.

## License

MIT. Every dependency must be MIT, Apache-2.0 or BSD compatible.
