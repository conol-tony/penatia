# Penatia

The private, AI-native layer of the home: one Rust binary plus one PostgreSQL
on a Raspberry Pi class machine. It connects devices through sandboxed plugins,
keeps the data in the house, and lets people and their agents act on it through
one permissioned contract.

**Status: v0.1 skeleton.** The structure, the plugin contract, the plugin
runner, the serial backend and the first device plugin are real and tested, and
the plugin has been run against the physical board. It is not a working gateway
yet — see [`docs/SKELETON.md`](docs/SKELETON.md) for exactly what runs and what
is stubbed.

## Layout

```
crates/
  penatia-core/         the kernel: registry, state machine, ingest, scheduler,
                        event bus, grants, audit. No transport, UI or protocol.
  penatia-plugin-host/  Wasmtime Component Model host: manifest, install checks,
                        host imports, epoch deadlines, store limits, the plugin
                        runner (actor loop), the serial backend, core bridge.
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

### Run a plugin against a real device

`penatia run` starts one packaged plugin under the plugin runner, on an
in-memory core, and prints what it reports:

```sh
PORT=/dev/cu.usbmodemXXXX          # Linux: /dev/ttyACM0
cargo run -p penatia -- run target/plugins/daikin-remote/plugin.toml \
    --grant-serial $PORT --set port=$PORT --set board=sf32 --for 30
```

`--grant-serial` is the owner's grant: the plugin can open that endpoint and no
other. Add `--command '1:0x0201/0x0011=current'` to send one `set` through the
core (grant, audit, ticket) once the capability has a value; `current` re-sends
the value it holds — on this device that still transmits one infrared frame.
`PENATIA_WIRE=1` logs every byte exchanged over `host.serial`. `--listen
127.0.0.1:8080` also serves the HTTP API on the same core.

A serial endpoint is either a device path or `tcp://host:port`. The second form
is for a serial port the process cannot see — a container on Docker Desktop
cannot open the Mac's `/dev/cu.*` — reached through a TCP bridge on the host:

```sh
socat tcp-listen:7777,reuseaddr,fork $PORT,raw,echo=0,b1000000
#   then, in the container:  --grant-serial tcp://host.docker.internal:7777
```

With the board plugged in, `PENATIA_TEST_SERIAL=$PORT cargo test -p
penatia-plugin-host --test runner real_board` runs the read-only hardware test;
without the variable it is skipped.

## Database

One database `penatia`, two schemas, two roles (DR-0009). See
[`migrations/README.md`](migrations/README.md).

## The first device: daikin-remote

[`conol-tony/daikin-remote`](https://github.com/conol-tony/daikin-remote) is
firmware for a LilyGo T-Display that emulates the Daikin ARC466A41 infrared
remote. It has no network API, only a serial console, so the plugin reaches it
through `host.serial`. (The board has WiFi hardware, but the firmware
implements no network interface; a network transport is a future direction,
not part of this skeleton.) The capability map is in
[`plugins/daikin-remote/src/model.rs`](plugins/daikin-remote/src/model.rs) and
in `docs/SKELETON.md`.

## License

MIT. Every dependency must be MIT, Apache-2.0 or BSD compatible; the two
accepted exceptions (DR-0012) are listed in `deny.toml`.
