# The v0.1 skeleton

What is in this repository, which design decisions it applies, and what is
deliberately not there yet. "Stubbed" below always means: the boundary exists
and is typed, the thing behind it does not.

## Decisions applied

| Decision | Where it shows |
|----------|----------------|
| DR-0010 minimal core | `penatia-core` has no transport, no async runtime, no database client and names no vendor or protocol. HTTP is a separate crate that only calls `Core`. The Daikin protocol lives in `plugins/daikin-remote`. The dashboard recognizes selected capability sets for specialized panels. |
| DR-0009 one database, two schemas | `migrations/`: database `penatia`, schemas `app` / `telemetry`, roles `penatia_app` / `penatia_telemetry` with role-level `statement_timeout` and `synchronous_commit = off` on telemetry. Raw telemetry is partitioned by day. |
| DR-0011 no Wasmtime pin, signed `.wasm`, JIT | `wasmtime = "51"` (a plain requirement; Dependabot moves it), Cranelift enabled. The host only compiles `.wasm` components (`PluginRuntime::compile`); nothing deserializes precompiled code, and the manifest refuses any file that is not `*.wasm`. Plugin Ed25519 signature + SHA-256 are checked by `artifact::verify` (`trusted_keys`); native `penatia-agent` release manifests (`PAR1`) use a separate Ed25519 trust set (`TRUSTED_KEYS` / `agent_release_keys`) verified independently by gateway and agent. |
| DR-0002 Wasmtime, Component Model | `penatia-plugin-host`: `bindgen!` from `wit/plugin.wit`, `default-features = false`, epoch interruption with a ticker thread, per-store `StoreLimits`, no pooling allocator. |
| RFC 0003 plugin contract | `wit/plugin.wit`: exports `init` / `on-event` / `on-command` / `teardown`; imports `net`, `serial`, `timer`, `kv`, `secrets`, `emit`, `stream`, `clock`, `log`. No WASI: plugins are built for `wasm32-unknown-unknown`, so they cannot import anything else. |
| RFC 0003 §4 failure rules | Deadline per call (manifest, capped at 1 s); a trapped instance is never reused; a trap means no effect; `emit` never blocks (`CoalescingQueue` coalesces per series and counts drops); the audit row is written before the command exists. |
| RFC 0001 / DR-0007 vocabulary | `CapabilityId` is a Matter cluster + attribute or `x.<vendor>.<name>`. The telemetry key is the capability *instance*, so one cluster on two endpoints is two series. |
| DR-0003 deployment | `deploy/Dockerfile` is Debian slim with the binary as PID 1; the gateway release bundle builds `penatia` for `aarch64-unknown-linux-gnu` (glibc), while standalone `penatia-agent` release binaries build as static musl on Linux (`x86_64`, `aarch64`) and native arm64 on macOS. |
| DR-0004 MIT | `LICENSE`; `deny.toml` allows MIT, Apache-2.0 and BSD only, checked by `cargo deny check licenses` and a CI job. |
| DR-0012 licence exceptions | Two per-crate exceptions in `deny.toml`, accepted by the owner: `unicode-ident` (Unicode-3.0) and `foldhash` (Zlib, via Wasmtime's hashbrown). The serial backend is written on `rustix` because the usual crate, `serialport`, is MPL-2.0. **Awaiting a ruling:** `tokio-postgres` brings `unicode-normalization` and `unicode-properties` (Unicode-3.0 data tables, the licence already accepted for `unicode-ident`); they are excepted per crate in `deny.toml` and marked as not yet ruled on. |

## What runs and is tested

* **Core** (44 tests): capability ids, lifecycle, registry, state machine
  (reported / desired / optimistic, assumed vs reported fidelity,
  availability), ingest validation, the coalescing queue, day-partition
  planning, the event bus, grant evaluation, audit ordering (including "no
  audit, no action"), and pure locations domain validation (`locations.rs`:
  sites, rooms, device placements, canonical name rules, limits of 32 sites and
  64 rooms per site, and pure `plan_change`).
* **Plugin host** (7 unit + 19 integration tests): manifest parsing, install
  checks, and — against real Wasm components in Wasmtime — an endless loop cut
  off at the deadline, unbounded allocation hitting the store limit, a port
  outside the manifest denied at call time, `kv` granted and denied, a trap
  discarding effects, one plugin failing without touching another.
* **Plugin runner** (`runner.rs`, in those 19): one thread per instance; a
  queue with commands ahead of events; timers; serial input delivered as
  events; a failed instance restarted with doubling backoff and disabled after
  N consecutive failures; `teardown` on shutdown. Tested with a plugin that
  panics after every start, one that never returns, and a clean stop.
* **Serial backend** (`serial.rs`): an endpoint is a device path or
  `tcp://host:port`. Devices are opened raw 8N1 with termios through `rustix`;
  rates termios cannot name (the SF32 console's 1,000,000) are set with
  `IOSSIOSPEED` on macOS and `BOTHER` on Linux. Tested against a
  pseudo-terminal and a TCP listener, so CI needs no hardware; the Linux
  custom-rate path has not met a real device.
* **`penatia run`**: the runner wired into the binary — see "On the real
  board" below.
* **daikin-remote plugin** (24 native tests + 4 end-to-end + 1 over the TCP
  endpoint under the runner): see below.
* **Storage** (`penatia-store`, PostgreSQL 17 integration suite, skipped
  without `PENATIA_TEST_DATABASE_URL`): migrations applied at start and
  recorded in `public.penatia_migrations`; the plugin list, device registry,
  principals, grants, audit log, plugin kv, sites/rooms/placements, singleton
  `location_revision`, and append-only `location_audit` in `app` as role
  `penatia_app`; samples in `telemetry` as role `penatia_telemetry`, in day
  partitions created ahead of time. The audit log is written through: the
  core's `append` returns only after the row is in `app.audit`, so "no audit,
  no action" holds across the database. Location writes serialize on
  `app.location_revision FOR UPDATE` and append one `app.location_audit` row
  in the same transaction.
* **HTTP app** (19 unit + 6 locations integration tests): token required;
  grants filter what a caller sees; `POST /api/v1/commands` — grant, audit,
  dispatch to the plugin runner, bounded wait for the outcome; denials audited;
  `GET /api/v1/audit` for principals holding `manage`; `GET /api/v1/locations`,
  tagged `POST /api/v1/locations`, and admin-only `GET /api/v1/locations/audit`
  (global user `Admin` writes/audit; global user `View`/`Operate`/`Manage` reads
  visible placements and referenced sites/rooms only; `Cache-Control: no-store`).
  On location mutations, target/parent existence (`404 not_found`) is checked
  before name validation (`422 invalid_name`) for `rename_site`, `create_room`
  and `rename_room`, while `create_site` validates the name before checking the
  site limit. Pre-existing `/api/v1/devices`, `/api/v1/commands`,
  `/api/v1/audit` and `/api/v1/devices/{id}/telemetry` handlers remain unchanged
  from `482db9a`.
  See the dashboard contract below.
* **Web dashboard** (`web/`): registry overview, device pages, endpoint
  controls, telemetry and recent commands. See the [Chrome fixture and
  live check](../README.md#check-the-dashboard).
* **Locations** (penatia#18, #21): placement history, readings of a place over
  time or at a moment, bulk moves and a paged audit
  ([API](locations-api.md)), and the pages under `#/locations`
  ([UI](locations-ui.md)). Migration `0008_placement_history.sql`.
* **Insights** (penatia#17, #20), off by default and for one owner: the domain
  crate `crates/penatia-insights`, storage in `crates/penatia-store/src/insights.rs`,
  the gated routes in `crates/penatia-app-http/src/insights.rs`
  ([backend](insights.md)), and the pages in `web/src/insights/`, built as a
  private module that the shell loads (`web/src/shell/`, [pages](insights-ui.md)).
  Migration `0007_insights.sql`.
* **Insights collector** (penatia#19): `crates/penatia-insights-collector`, a
  separate process with a database login of its own
  ([guide](insights-collector.md)). Its adapters are tested against recorded
  answers; no run against a live provider has been made.
* **`penatia serve --config`**: the service — database, configured plugins
  under the runner, HTTP API. **`penatia serial-bridge`**: a host serial port
  over TCP for a gateway in a container.
* **Compose stack** (`compose.yaml`): `postgres:17` plus the image from
  `deploy/Dockerfile`, and the collector in the profile `insights`. See "In Docker" below.
* **Migrations**: applied to PostgreSQL 17 with `migrations/smoke_test.sql`
  (CI does the same).

## Dashboard contract

`GET /api/v1/devices` and `GET /api/v1/devices/{id}` expose capabilities
with a `view` grant. The same fields appear in command response state.

| Field | Meaning |
|-------|---------|
| `writable` | The schema accepts writes. |
| `can_set` | The schema is writable and this caller currently has `operate` on the target. The core still checks the command. |
| `nullable` | The schema accepts a null value. |
| `label` | Plugin display name for the capability, or null. The UI falls back to the capability ID. |
| `choices` | Typed values with labels and a warning flag. Defaults to an empty list. |

The optional [manifest vocabulary](../plugins/daikin-remote/plugin.toml)
is keyed by canonical capability ID and scoped to the plugin instance.
It describes values for clients. The schema, grants and plugin still
determine which commands succeed.

While visible, the dashboard polls the registry every four seconds. Only
the open device page requests history and activity, every ten seconds.
`GET /api/v1/devices/{id}/telemetry` returns bucketed series visible to
the caller. Match both endpoint number and capability ID within the device.
`GET /api/v1/audit?device=1&limit=40` filters the recent window by device
and `manage` grant before applying the limit. Omit `device` to include all
managed targets.

The UI selects dedicated AC and climate panels by endpoint type and
capabilities. Remaining capabilities use endpoint panels with choice,
boolean, number or text controls and a clear action for nullable values.
Controls require a connected gateway, an available, ready device and
permission to set the capability. Pending commands block further edits
on that endpoint.

## The daikin-remote plugin

The board is the remote, not the air conditioner. Infrared is one-way, so
everything about the air conditioner is **assumed** state: what the remote last
sent. Someone picking up the original remote makes it wrong, and nothing can
detect that. Only the BME280 readings are **reported**.

One device, two endpoints:

| Endpoint | Capability | Matter id | Console command (set) | State from `ac json` | Fidelity |
|----------|------------|-----------|-----------------------|----------------------|----------|
| 1 Air conditioner (`0x0072`) | power | `0x0006/0x0000` On/Off · OnOff | `ac on` / `ac off` | `power` | assumed |
| 1 | cooling set-point °C, 18.0–32.0 step 0.5 | `0x0201/0x0011` Thermostat · OccupiedCoolingSetpoint | `ac temp 24.5` | `temp` | assumed |
| 1 | mode: 3 Cool, 7 FanOnly, 8 Dry | `0x0201/0x001C` Thermostat · SystemMode | `ac mode cool\|fan\|dry` | `mode` | assumed |
| 1 | fan mode: 1 Low, 2 Medium, 3 High, 5 Auto | `0x0202/0x0000` Fan Control · FanMode | `ac fan 1\|3\|5\|auto` | `fan` | assumed |
| 1 | fan speed 1–5, null on auto/quiet | `0x0202/0x0006` Fan Control · SpeedSetting | `ac fan <1–5>` | `fan` | assumed |
| 1 | swing bits: 1 left-right, 2 up-down | `0x0202/0x0008` Fan Control · RockSetting | `ac swing h on\|off` then `ac swing v on\|off` | `swingH`, `swingV` | assumed |
| 1 | quiet fan | `x.daikin.fan-quiet` | `ac fan quiet` / `ac fan auto` | `fan` | assumed |
| 1 | Powerful | `x.daikin.powerful` | `ac powerful on\|off` | `powerful` | assumed |
| 1 | Econo | `x.daikin.econo` | `ac econo on\|off` | `econo` | assumed |
| 1 | outdoor-unit quiet | `x.daikin.outdoor-quiet` | `ac quiet on\|off` | `quiet` | assumed |
| 1 | Intelligent Eye | `x.daikin.intelligent-eye` | `ac sensor on\|off` | `sensor` | assumed |
| 1 | Comfort airflow | `x.daikin.comfort-airflow` | `ac comfort on\|off` | `comfort` | assumed |
| 2 Room sensor (`0x0302`) | temperature °C | `0x0402/0x0000` Temperature Measurement | — | `tempC` | reported |
| 2 | humidity % | `0x0405/0x0000` Relative Humidity Measurement | — | `rh` | reported |
| 2 | pressure hPa | `0x0403/0x0000` Pressure Measurement | — | `hPa` | reported |

How it talks to the board:

* **Port** — `init` opens the port named in the `port` setting, which must be
  listed in the manifest. `board = sf32` (default) is 1 000 000 baud with the
  room sensor; `board = esp32` is 115 200 baud and declares endpoint 1 only.
* **WiFi** — the default SF32 deployment uses [authenticated device sessions](device-sessions.md).
  The board connects to the gateway and reports on its own schedule. Each
  set returns a correlated snapshot and the IR counter before transmission.
  The following console behavior applies to legacy serial connections.
* **Console state** — `ac json` on a repeating timer (10 s by default) and right after
  every command. The shell's echo, prompt and log lines are skipped.
* **Set** — Each write waits for its own reply. SF32 first reads a fresh
  `sends` counter with `ac json`. Each change requires `OK`, then `ac send`
  requires `OK sent`. The driver reads back `ac json` before reporting
  success. On SF32 the counter must have advanced by exactly one. A missing
  counter, `ERR …` or `WARN sent, IR LED power not ok` fails the command.
  ESP32 does not require a counter. The AC itself cannot acknowledge IR.
* **Failure** — a watchdog timer (3 s) fails the command in flight and marks
  the device unavailable; the next answer brings it back. A command that waits
  in the queue past its TTL is never sent.

Judgement calls in the mapping, open to change:

* SystemMode reports the mode regardless of power; power is On/Off only.
  SystemMode `0` (Off) is refused rather than mapped to `ac off`.
* FanMode is lossy by nature (Low/Medium/High for five speeds, quiet reported
  as Low); SpeedSetting carries the exact speed.
* The BME280 is on endpoint 2 as its own sensor, not as the thermostat's
  LocalTemperature: it measures the remote's board, not the air conditioner.

Not mapped: timers, clock, `ac raw` / `ac sendraw`, `ac env offset`, auto-send,
IR power state, and the heat-pump build's `auto` / `heat`
modes (a mode the map does not know is left out, not guessed).

Endpoint 2 also exposes battery voltage, estimated percentage and charge state.

### Original serial deployment

Run on macOS against a T-Display-SF32 + T-SF32-Keyboard (CH343, 1,000,000
baud) with `penatia run`:

* **Read-only**: `ac json` answered on the first poll and every 10 s after;
  the assumed AC state and the BME280 (temperature, humidity, pressure) reached
  the core, and only changed values produced events.
* **One set** of the cooling set-point to the value it already held: the core
  audited the request, the plugin sent `ac temp 25.0`, got `OK | …`, sent
  `ac send`, skipped the firmware's log lines (`FRAME …`, `ir_tx: …`, `TX ok:
  …`), got `OK sent | …` 0.8 s later, and the read-back `ac json` showed
  `sends` up by exactly one.

### In Docker

Run on a MacBook (Docker Desktop, aarch64): `docker compose up -d` plus
`penatia serial-bridge` on the host, the plugin granted
`tcp://host.docker.internal:7777`.

* The gateway applied the three migrations, created today's and tomorrow's
  telemetry partitions, loaded the plugin and the bridge logged its connection.
* `GET /api/v1/devices` returned the device `ready` / `available` with the
  assumed AC state and the BME280 readings.
* `POST /api/v1/commands` set the cooling set-point from 25 to 25.5: HTTP 200
  `succeeded` in 0.8 s; on the wire `ac temp 25.5` → `OK | …`, `ac send` →
  `TX ok: …` / `OK sent | …`; the read-back showed 25.5 and `sends` 5 → 6.
* PostgreSQL held the plugin (`running`), the device with 2 endpoints and 15
  capabilities, the owner and its grant, the two audit rows
  (`action_requested`, then `action_succeeded` naming it), and telemetry rows
  in `telemetry.telemetry_20261220`.
* After recreating the gateway container the registry came back from the
  database with the same ids, and the plugin reported state again.

Not verified: an ESP32 board (115200 baud, `OK <what> | …` replies), what the
air conditioner itself did, behaviour when the board is unplugged mid-run, a
serial device on Linux hardware, and the image on a Raspberry Pi.

## Deliberately stubbed

* **Plugins come from a file.** `serve` runs the plugins listed in its
  configuration; there is no install, enable, disable or remove at run time. A
  plugin disabled after repeated failures stays down until the process
  restarts, and nothing expires a command a plugin accepted and never answered
  (the API answers `pending`).
* **Serial**: no hot-plug handling beyond failing and restarting the instance,
  no port discovery, no exclusive lock on the device, no TLS or authentication
  on the `tcp://` endpoint or on `serial-bridge` (both are meant for one host).
* **`host.net` and `host.stream`** check permissions and then return
  `unsupported`. **`host.kv`** is in memory; **`host.secrets`** is a map.
* **`host.kv` is durable only under `serve --config`** (`app.plugin_kv`); the
  daikin plugin does not use it, so that path has only met the storage test.
* **State is not stored.** The core's capability state is in memory: after a
  restart every value is unknown until the plugin reports again (seconds, for
  a polling plugin). Commands in flight at a restart are lost; their
  `action_requested` rows stay without an outcome.
* **Storage is write-through, not a transaction with the core.** The audit row
  is written while the core lock is held, so a slow database stalls the core
  (4 s timeout). A device row that fails to write is logged, not retried.
  Grants and principals are read once at start; there is no API to change
  them, and the configuration file can only add an all-scope grant. Grant
  scopes `capability_type` and `capability` are stored but not loaded.
* **Database credentials**: the gateway connects as the database owner once
  per start to migrate and to set the two role passwords from its environment,
  so it holds an owner credential it otherwise does not need. No TLS to the
  database.
* **Telemetry is minimal**: a one-second batch `INSERT` (not `COPY`), day
  partitions for today and tomorrow, a failed batch dropped. No rollup job, no
  retention job. Text values are not recorded.
* **HTTP**: `set` only (no `invoke`), no TLS, no sessions or local auth
  (bearer tokens from the environment), no SSE/WebSocket,
  and the audit route reads the core's window of the last ~1000 records.
* **Not started**: MCP server, MQTT, media relay (RFC 0002), relay,
  the out-of-process plugin tier, multi-user management / room-scoped grants,
  events table, `invoke` commands and high-risk confirmation in the core, backup.
* **Install flow**: `artifact::verify` exists and is tested; `penatia plugin
  check` and `serve` (with `signature` / `trusted_keys`) use it, but the
  compose stack runs its plugin with `allow_unsigned`, and there is no
  `plugin install`, no trusted-key store and no signing tool. CI and the release workflow produce unsigned components.
* **Workflows are unrun.** `ci.yml` mirrors commands that pass locally;
  `release.yml` has never executed. `deploy/Dockerfile` has been built and run
  locally, on aarch64 Docker Desktop only.

## Where the skeleton had to choose

These are not settled by the design notes; each is marked provisional in code.

* **The core contract** (`penatia_core::Core`). DR-0010 defers it to a later
  RFC. This is the smallest surface the skeleton needs.
* **State fidelity** (`reported` / `assumed`). RFC 0003 names the need and
  leaves it open; an IR remote cannot be described honestly without it.
* **Effects and `host.emit`** both carry observations (the RFC lists both). The
  host treats them alike: applied only if the call returns.
* **`on-command` returns `accepted`** and the result follows as a
  `command-result` effect, because a serial exchange cannot finish inside one
  200 ms call without blocking.
* **Handles are plain `u32`**, not WIT resources.
* **Manifest is TOML**; the RFC sketches YAML.
* **The signature covers the component only**, not the manifest.
* **Desired vs a differing report**: the state machine keeps `desired` and does
  nothing else. Whether the system re-sends or yields to the person who changed
  the device is not decided.
* **Telemetry `value` is `double precision`**: booleans and enum codes fit,
  text does not.
* **Grants** have no room scope (Room is not a concept yet) and treat every
  principal alike (how user roles relate to grants is open).
