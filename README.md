# Penatia

The private, AI-native layer of the home: one Rust binary plus one PostgreSQL
on a Raspberry Pi class machine. It connects devices through sandboxed plugins,
keeps the data in the house, and lets people and their agents act on it through
one permissioned contract.

**Status: v0.1 skeleton.** The whole path runs end to end — PostgreSQL, the
plugin runner, the first device plugin on the physical board, and an HTTP API
that reads state and sends commands — as a compose stack on one machine. Much
of what a gateway needs around that path is still missing: see
[`docs/SKELETON.md`](docs/SKELETON.md) for exactly what runs and what is
stubbed.

## The name

**Penatia** is pronounced *puh-NAY-shuh* (/pəˈneɪʃə/), with the stress on the middle syllable.

The name is a Latium-style variant of **Penates**, the Roman household gods who lived with the family and answered only to it (DR-0005). That is the brand story: the household gods of your home — every device, every agent, entirely yours.

## Layout

```
crates/
  penatia-agent/        macOS and Linux computer monitor.
  penatia-wire/         shared provisioning and session authentication.
  penatia-core/         the kernel: registry, state machine, ingest, scheduler,
                        event bus, grants, audit. No transport, UI or protocol.
  penatia-plugin-host/  Wasmtime Component Model host: manifest, install checks,
                        host imports, epoch deadlines, store limits, the plugin
                        runner (actor loop), the serial backend, core bridge.
  penatia-store/        PostgreSQL storage: migrations, registry, grants, audit,
                        plugin kv, telemetry. An adapter, not core code.
  penatia-app-http/     first-party northbound app: the HTTP API (axum).
  penatia-insights/     Insights: types, rules and reports. No database, no HTTP.
  penatia-insights-collector/
                        optional process that fetches activity, spending and
                        prices from providers.
  penatia/              the `penatia` binary and CLI: serve, serial-bridge, run.
web/                    React dashboard, the private Insights pages and browser tests.
docs/                   guides; start at docs/README.md.
wit/plugin.wit          the plugin contract (RFC 0003).
plugins/
  daikin-remote/        first device plugin: Daikin ARC466A41 IR remote emulator
                        over host.serial.
  host/                 read-only computer metrics over device sessions.
  test-fixture/         a misbehaving plugin the host tests load.
migrations/             SQL for database `penatia`: `app`, `telemetry` and Insights.
xtask/                  builds plugin crates into Wasm components.
deploy/Dockerfile       the single image (binary + first-party plugin packages).
deploy/penatia.toml     configuration for the compose stack.
compose.yaml            PostgreSQL + the gateway + the optional collector.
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

# The storage tests need an empty PostgreSQL; without the variable they skip.
PENATIA_TEST_DATABASE_URL=postgres://postgres:test@127.0.0.1:15433/penatia \
    cargo test -p penatia-store

cargo xtask plugins         # package the plugins into target/plugins/

# Web UI build and unit tests:
cd web && npm ci && npm run build && node --test test/*.test.mjs
```

The plugin-host tests compile `plugins/host`, `plugins/daikin-remote` and `plugins/test-fixture`
to real Wasm components and run them in Wasmtime, so the first `cargo test`
takes a few minutes.

## Run with Docker

The whole service — PostgreSQL and the gateway, with the daikin-remote and host
plugins installed — on one machine:

```sh
cp .env.example .env               # generate passwords and token with openssl rand -hex 24
docker compose up -d --build       # API on http://127.0.0.1:18080
```

At start the gateway applies the migrations, seeds the `owner` principal and
its grant from `deploy/penatia.toml`, restores the device registry from the
database and starts the plugins. PostgreSQL publishes no host port.

### Monitor a Mac or Linux computer

Use the gateway and UDP discovery relay described below. On the machine
to monitor run `cargo build --release --locked -p penatia-agent`, then
`target/release/penatia-agent`. Match the log ID in **Overview → Discovered
devices**, enter a name and click **Adopt** on a trusted LAN. No setup code or
owner token is needed on the computer.

For a remote gateway, use `target/release/penatia-agent --gateway penatia.example.com:14626`
or set `PENATIA_GATEWAY=penatia.example.com:14626`. This skips broadcast
discovery and uses outbound TCP only. Look for **Remote TCP** and click
**Adopt** after checking the ID. Use a trusted VPN or encrypted tunnel.
Claims and telemetry are visible on the wire.

The tile shows CPU, memory, free disk space and top-level coding CLI processes.
The count includes idle CLIs and Conol agent backends. It excludes nested
workers and known helpers. See [counting rules](docs/host-monitoring.md#what-agent-clis-counts).
Open it for six-second readings and history including load averages, swap,
root volume capacity, network and disk rates, per-drive [SMART disk health](docs/disk-health.md)
(inspect locally with `penatia-agent --sample-drives`), counts by agent kind, and
optional [GPU load, memory, temperature, power and clock monitoring](docs/gpu-monitoring.md)
(`penatia-agent --sample-gpu` to inspect locally).
To report working, waiting and idle **Conol sessions**, run
`target/release/penatia-agent --setup-conol` to list local profiles, then
[choose up to three slots](docs/host-monitoring.md#optional-conol-session-counts).
Sending session counts and public role codes is opt-in. P1 carries them in plaintext.

For startup at login, see [macOS LaunchAgent and Linux systemd user
installation](docs/host-monitoring.md). For signed in-band automatic updates
(`penatia agent-release`, staged canary/active rollout in the **Updates** UI,
and offline `--rollback`), see [agent updates](docs/agent-updates.md).

### Adopt a WiFi remote

Set `PENATIA_DEVICE_BIND` to the gateway's stable LAN IPv4 address.
New installations can leave `PENATIA_DAIKIN_KEY` blank. Compose publishes
the device listener on TCP 14626 and keeps the owner API on loopback.
Run `python3 deploy/discovery.py` on the host alongside Compose to forward
LAN broadcasts on UDP 14627 to the container through loopback UDP 14628.
The remote and host must share a broadcast domain.

Join WiFi on the SF32. In [Overview](http://127.0.0.1:18080/#/) under
**Discovered devices**, press **Adopt**. The name is editable and Penatia
selects the Daikin plugin automatically. Use ESC → ENTER → 5 to check the
**Ready to adopt** ID if needed. The dashboard shows **Adopting** and
then **Online** when telemetry arrives.

Use a trusted LAN. Any reachable controller can claim an unprovisioned
remote. Ephemeral key agreement protects the per-device key from passive
observers. The board ignores other offers once provisioned. To revoke
access choose **Gateway access → Remove device → Confirm removal**.
An offline board clears its pairing on reconnect. Adopt again to start
a new enrollment.

**Existing device 1.** Keep the existing environment key and flash settings
to preserve its identity and history. For a manual legacy installation,
generate a separate key with `openssl rand -hex 32` and use the same value
in `PENATIA_DAIKIN_KEY` and the firmware repository's
`sf32/provision-gateway.py <usb-port> <gateway-host>`. USB `wifi status`
shows the session state. See [device provisioning](docs/device-provisioning.md)
for migration and recovery. The [session protocol](docs/device-sessions.md)
authenticates messages without encrypting them. Use a trusted LAN or VPN.

**USB fallback on Docker Desktop.** Remove the `[plugin.session]` block, change both endpoints to
`tcp://host.docker.internal:7777` and run the bridge on the host.

```sh
cargo build -p penatia
nohup target/debug/penatia serial-bridge \
    --device /dev/cu.usbmodemXXXX --baud 1000000 --listen 127.0.0.1:7777 \
    > ~/Library/Logs/penatia/serial-bridge.log 2>&1 &
```

The bridge is a plain byte pipe with no authentication: keep it on loopback.
It reopens the device if it goes away, and the plugin reconnects on its own.
On a Linux host, pass the device into the container and grant its path
instead; no bridge is needed.

**Use it.** Every `/api` route needs the owner token from `.env`:

```sh
. ./.env; AUTH="Authorization: Bearer $PENATIA_OWNER_TOKEN"

curl -H "$AUTH" http://127.0.0.1:18080/api/v1/devices        # state + BME280
curl -H "$AUTH" http://127.0.0.1:18080/api/v1/devices/1

# Set the cooling set-point. This transmits infrared: the air conditioner acts.
curl -H "$AUTH" -H 'Content-Type: application/json' \
     -d '{"device":1,"endpoint":1,"capability":"0x0201/0x0011","value":25.5}' \
     http://127.0.0.1:18080/api/v1/commands

curl -H "$AUTH" 'http://127.0.0.1:18080/api/v1/audit?limit=10'
curl -H "$AUTH" http://127.0.0.1:18080/api/v1/locations
curl -H "$AUTH" 'http://127.0.0.1:18080/api/v1/locations/audit?limit=10'

docker compose exec postgres psql -U penatia -d penatia \
    -c 'SELECT * FROM app.audit ORDER BY seq DESC LIMIT 5'
```

A command goes: grant check → audit record in PostgreSQL → the plugin's
`on-command` → device session → infrared → reported state. The call waits up to `wait_ms`
(default 5000) and answers `succeeded`, `failed` (502) or `pending` (202).
`PENATIA_WIRE=1 docker compose up -d` logs every byte on the serial line.

## Dashboard

Open [Overview](http://127.0.0.1:18080/#/) in the Compose stack and paste
`PENATIA_OWNER_TOKEN` from `.env`. The browser saves it in local storage.
Use **Gateway → Sign out** to remove it.

* **Overview** (`#/`) counts devices and those that need attention, with
  the reasons, then a tile for each device: its status, a one-line verdict
  and key readings with one-hour trends. Filter by site, room or unassigned
  devices, or choose **Group by location** to compare rooms.
* **Locations** (`#/locations`) shows sites, their rooms and device placements,
  the trends and peaks of a place, and every device's last reading at any
  moment. Move one or several devices with **Undo**, and open Overview for one
  place (`#/devices?at=<place>`). See the [pages](docs/locations-ui.md) and
  the [API](docs/locations-api.md).
  Administrators can create, rename and delete empty locations, and use
  **View audit** to review recent changes. **Set location** here or on a
  device page can assign a site alone, a room within that site, or
  **Unassigned**. When another editor changes the catalog, review the
  refreshed list before resubmitting. Readers see only their visible locations.
* **Device** (`#/devices/<id>`) opens from a tile or the device list.
  In the sidebar a dot is the only status in that list: green for a computer
  without a warning, orange for a warning, red for critical, grey when it is
  offline or unknown and for devices without a health verdict. The device page
  has the words.
  The Daikin page separates measured room climate from the AC settings
  the remote last sent. Infrared is one-way. A successful command confirms
  transmission only. A computer opens with a verdict that lists any
  reading past its threshold, worst first, then CPU, memory, disk, I/O and
  agent CLI summaries and six aligned history charts. A computer that shares
  [Conol session counts](docs/host-monitoring.md#conol-sessions) leads with
  them instead, here and on the Overview. Other capabilities
  appear under their endpoint, with numeric trends and controls where
  permitted.
* Select **15 min**, **1 hour**, **6 hours** or **24 hours** in the sticky
  toolbar; each device remembers its own range. Hover, tap or use the arrow
  keys on a chart to read one moment across every chart; **Back to live**
  or Escape returns. **Recent commands** pairs commands with outcomes and
  appears only for devices that accept them. If the gateway or device goes
  offline, values dim, the status shows the last update, and controls are
  disabled. Identifiers and **Remove device** are under **Device settings**.

The Docker build includes the UI. For local development with Node 22,
run `npm ci` and `npm run dev` in `web/` to proxy API calls to Compose.
Use `npm run build` there to type-check and build `web/dist/` and
`web/dist-private/`.

### Insights (optional)

Insights adds the pages **Today**, **Activity**, **Spending** and **Wealth** for
one owner. It is off by default, and nobody else can see that it exists.

* [Turn it on in the gateway](docs/insights.md#4-deployment--operational-guides): `[insights]` in
  `deploy/penatia.toml` and `PENATIA_INSIGHTS_WEB_DB_PASSWORD` in `.env`.
  The same guide describes the API, and how to withdraw the owner.
* [Install the collector](docs/insights-collector.md#installation), which fetches
  activity, spending and prices. The gateway must have been started once with
  Insights enabled. `docker compose up -d` neither starts the collector nor
  needs any of its variables.
* [The pages](docs/insights-ui.md). `npm run build` writes them to
  `web/dist-private/`, apart from the public `web/dist/`. The gateway reads them
  from the directory beside the web root with `-private` added to its name; the
  image contains both. Manual prices and balances are entered in the browser.

Before you update an installation, read the [release notes](docs/release-notes.md).

### Check the dashboard

From the repository root with Chrome installed and the built UI running
on port 18080, run the fixture alone or include the online Daikin remote.
Playwright is an optional test dependency.

```sh
# Location model and state-machine unit tests (no Playwright required)
node --test web/test/locations.test.mjs
# Isolated location CRUD, permission and revision browser tests against web/dist
npm --prefix web run build
npm install --prefix web --no-save --package-lock=false playwright@1.63.0
node web/test/locations.cjs
# The Locations pages and the Insights pages, from the build and without a server
node web/test/places.cjs
node web/test/insights.cjs
# Both together in one session
node web/test/combined.cjs
env -u PENATIA_OWNER_TOKEN node web/test/dashboard.cjs
node --env-file=.env web/test/dashboard.cjs /tmp/penatia-dashboard-live
```

`PENATIA_FIXTURE_URL` points the fixture at another server, such as
`npm run preview` in `web/`. `PENATIA_FIXTURE_SUITE=conol` checks only the Conol
session views and `=dashboard` everything else. Both run by default.

The live check reads the gateway alongside a simulated computer and dual outlet. Both
runs intercept all API writes. They check separate histories for identical
capability IDs on two endpoints, command targets and value types, offline
and recovery states, a removed device, 36 devices and an empty registry.
Screenshots go to the supplied directory (default `/tmp/penatia-dashboard`).

### Check Insights and Locations together

`web/test/journey.cjs` drives the real gateway, collector and PostgreSQL in
Chrome: Insights off and on, other logins, provider stubs, an import, duplicates
and rules, a restart, moving devices, access withdrawn while a page is open, the
keyboard alone and touch. It then replays all nine sources at fixed instants in
two more databases. It takes about a minute. It needs a **disposable PostgreSQL cluster** and `psql`,
makes databases of its own there and drops them at the end. Do not run it
together with the two suites below; they share device ports.

```sh
cargo build -p penatia -p penatia-insights-collector
cargo build -p penatia-insights-collector --example testbed
cargo xtask plugins
npm --prefix web run build
PENATIA_TEST_DATABASE_URL=postgres://… node web/test/journey.cjs
```

### Check provisioning without a board

Use a fresh **disposable PostgreSQL cluster**. The test changes the two
database role passwords and writes synthetic enrollments, telemetry and
commands. It starts its own loopback gateway, UDP relay and Chrome, then
prints the screenshot directory. Run from the repository root with Python 3
and Playwright installed as above.

```sh
cargo build -p penatia
cargo xtask plugins
(cd web && npm run build)
docker run --rm -d --name penatia-pair-test -p 127.0.0.1:15438:5432 \
    -e POSTGRES_DB=penatia -e POSTGRES_PASSWORD=test postgres:17
PENATIA_TEST_DATABASE_URL=postgres://postgres:test@127.0.0.1:15438/penatia \
    node web/test/provisioning.cjs
docker stop penatia-pair-test
```

## Try it without Docker

```sh
cargo xtask plugins
cargo run -p penatia -- plugin check target/plugins/daikin-remote/plugin.toml
cargo run -p penatia -- migrations

PENATIA_DEV_TOKEN=dev cargo run -p penatia -- serve
curl -H 'Authorization: Bearer dev' http://127.0.0.1:8080/api/v1/devices
```

Without `--config`, `serve` runs the HTTP API on an empty in-memory core: no
database, no plugins, so the device list is empty. With `--config` (and the
`PENATIA_DATABASE_URL`, `PENATIA_APP_DB_PASSWORD`,
`PENATIA_TELEMETRY_DB_PASSWORD` environment) it is the full service the compose
stack runs.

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

A serial endpoint can be a device path or a `tcp://host:port` connection
to a host running `penatia serial-bridge` (see "Run with Docker").

With the board plugged in, `PENATIA_TEST_SERIAL=$PORT cargo test -p
penatia-plugin-host --test runner real_board` runs the read-only hardware test;
without the variable it is skipped.

## Database

One database `penatia`, two schemas, two roles (DR-0009). See
[`migrations/README.md`](migrations/README.md).

## The first device: daikin-remote

[`conol-tony/daikin-remote`](https://github.com/conol-tony/daikin-remote) is
firmware for a LilyGo T-Display that emulates the Daikin ARC466A41 infrared
remote. The SF32 reports over an outbound WiFi session. The USB fallback
polls the serial console. Endpoint 2 reports the BME280
readings and three read-only battery capabilities. The numeric
`x.daikin.battery-percent` (estimated from voltage) and `x.daikin.battery-mv`
also have telemetry history. The text attribute `x.daikin.charge-state`
drives the dashboard charging indicator independently of the estimate.
Older firmware can omit these readings. The capability map is in
[`plugins/daikin-remote/src/model.rs`](plugins/daikin-remote/src/model.rs) and
in `docs/SKELETON.md`.

## License

MIT. Every dependency must be MIT, Apache-2.0 or BSD compatible; the two
accepted exceptions (DR-0012) are listed in `deny.toml`.
