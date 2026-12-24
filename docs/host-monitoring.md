# Monitoring a computer

Run one native `penatia-agent` on each Mac or Linux machine. It needs no
owner token, root access, inbound TCP port or local database. Run it on the
host so it can see the machine's processes, network interfaces and volumes.

## Install and adopt

1. On the gateway, use the current Compose image **and** the matching
   `deploy/penatia.toml`. Set `PENATIA_DEVICE_BIND` to the stable LAN IPv4
   address. Upgrade a running stack with
   `docker compose up -d --build --no-deps penatia`. Restart the host's
   `deploy/discovery.py` relay after updating it. With a native gateway
   listening on UDP 14627, omit the relay. TCP-only agents also work
   without a relay.
2. On the computer, from the repository root, build and optionally check
   a single local sample. This mode does no discovery and needs no pairing.

   ```sh
   cargo build --locked --release -p penatia-agent
   target/release/penatia-agent --sample
   ```

3. Start the agent using one of the methods below. For a foreground test,
   run `target/release/penatia-agent` instead.
4. On the LAN or over a trusted remote connection, match **Ready to adopt** in the log with
   the eight-character ID in **Overview → Discovered devices**. Name the
   computer and click **Adopt**. A LAN agent retrieves its offer on the
   next broadcast. A TCP agent receives it on its open connection.
   Open the new tile to inspect values and history. The host plugin is
   selected automatically. The gateway never executes commands on the host.

### Remote gateway

Use a DNS name or IPv4 address and the TCP port reachable **from the agent**.
For example, a tunnel might forward local TCP 24626 to the device listener
on 14626. Choose one of these forms.

```sh
target/release/penatia-agent --gateway penatia.example.com:14626
PENATIA_GATEWAY=127.0.0.1:24626 target/release/penatia-agent
```

The flag takes precedence over the environment. With an explicit address
the agent never broadcasts, even if the server is unreachable. Only outbound
TCP is required. Use **Overview → Discovered devices → Remote TCP** and
check the ID against the agent log. The suggested hostname is unverified.
A pending connection expires after 150 seconds and the agent retries with
backoff. The server returns a signed offer on the same socket. The agent
checks the supplied destination matches its configured address, saves it
with the new key, then opens a fresh P1 connection.

A paired agent reuses its saved credential. A configured address overrides
the route for that run. To switch to a different controller, remove the
old pairing and restart with the new address. Use a VPN or authenticated,
encrypted tunnel if the network is untrusted. Both claims and metric values
are plaintext. See [TCP claims](device-provisioning.md#remote-tcp-claims).

### macOS

Run as the logged-in user. The installer copies the release executable to
`~/.local/bin` and registers a login LaunchAgent. Rerun it after rebuilding
to upgrade in place.

```sh
deploy/install-agent-macos.sh
tail "$HOME/Library/Logs/penatia-agent.log"
launchctl print "gui/$(id -u)/ai.conol.penatia.agent"
```

To set the address for future logins, run
`PENATIA_GATEWAY=penatia.example.com:14626 deploy/install-agent-macos.sh`.
Repeat the setting when reinstalling to keep the override.

To stop the job use `launchctl bootout "gui/$(id -u)/ai.conol.penatia.agent"`.
Remove `~/Library/LaunchAgents/ai.conol.penatia.agent.plist` to disable
future logins.

### Linux

Install as the account that runs the coding tools. A user service normally
starts at login. On a headless machine, enable lingering for that account
if the service should run between logins.

```sh
install -Dm755 target/release/penatia-agent "$HOME/.local/bin/penatia-agent"
install -Dm644 deploy/penatia-agent.service "$HOME/.config/systemd/user/penatia-agent.service"
systemctl --user daemon-reload
```

For a remote machine, before starting the service, use
`systemctl --user edit penatia-agent.service` to add a drop-in.

```ini
[Service]
Environment=PENATIA_GATEWAY=penatia.example.com:14626
```

Start the service and find the ID in its log.

```sh
systemctl --user enable --now penatia-agent.service
journalctl --user -u penatia-agent.service -n 20
```

Use `systemctl --user restart penatia-agent` after a binary update or
`systemctl --user disable --now penatia-agent` to stop and disable it.

## Data and interpretation

The agent samples at six-second intervals. The first report needs a
one-second baseline. CPU and memory come from sysinfo, including the OS's
own memory accounting. Load averages reflect runnable work and, on Linux,
uninterruptible tasks. The agent reports the length of sysinfo's logical
CPU list every cycle. This includes hardware threads on CPUs that support
them. The CPU tile divides five-minute load by this count. For example,
a load of 12 on 8 logical CPUs reads 1.5×. The chart draws a horizontal
line at 8 against the raw one-, five- and fifteen-minute load averages.
The line uses the current count across the displayed time range.

The identity line shows the CPU model and OS version when available.
They come from the first logical CPU's brand and the OS description at
agent startup. Empty strings, strings with control characters and values
over 80 bytes are omitted from the display. These text values appear in
the current readings and travel with each report in plaintext.

Use the level of swap alongside memory and disk activity to investigate
pressure. Swap usage alone cannot show current paging.

The host guest declares five stable endpoints. The table omits the
`x.host.` prefix. The API stores bytes and bytes per second. The dashboard
shows memory and swap in binary multiples (1 GiB = 2³⁰ bytes), as the OS
does, and disk sizes and rates in decimal ones (1 GB = 10⁹ bytes). Charts
show interval averages with a min/max band. Inspect a moment to see the
interval, its range and how many readings it holds.

The computer page marks readings High or Critical at these thresholds,
defined in `web/src/host.ts`: disk used 85% / 95%, memory used 80% / 90%,
swap in use 25% / 75% of swap total, CPU 80% / 95% averaged over five
minutes, and five-minute load 1× / 2× the logical CPU count. Load is only
judged when the agent reports that count; the dashboard never guesses it.

| Endpoint | Metrics | Meaning |
| --- | --- | --- |
| 1 Processor | `cpu-percent`, `load-1`, `load-5`, `load-15`, `cpu-count`, `cpu-model`, `os-version` | Aggregate CPU usage, raw load averages, logical CPU count and optional CPU and OS descriptions |
| 2 Memory | `memory-percent`, `memory-used`, `memory-total`, `swap-used`, `swap-total` | RAM and swap, with percentage derived from RAM used / total |
| 3 I/O | `network-rx`, `network-tx`, `disk-read`, `disk-write` | Bytes per second over actual elapsed time |
| 4 Root volume | `disk-free`, `disk-used`, `disk-total` | Space available to the user on /, total minus available, and capacity |
| 5 Coding agent processes | `agents`, `agents-<kind>` | Top-level coding CLI processes, total and by kind |

Endpoint 5 also declares the `x.conol.*` readings described under
[Conol sessions](#conol-sessions).

The first version tracks only / and aggregate CPU. On APFS, free space
is shared across volumes. Used includes reserved space and space taken
by sibling volumes. Network totals exclude loopback and include virtual
interfaces, so traffic over tunnels or bridges can appear twice. Disk I/O
covers all visible block storage drivers on macOS (IORegistry) or whole
devices on Linux (/proc/diskstats with /sys/block device links). Unavailable
disk counters produce null readings. Counter resets and new devices
contribute zero for the first interval.

### What Agent CLIs counts

The unit is one live top-level coding CLI process, even if it is idle.
A PID can serve several conversations. This metric cannot tell how many
conversations are active or how many agents are generating tokens.

The collector reads the process table once per sample with thread enumeration
disabled. It recognizes executable names and interpreter entry points, skips
zombies and known helper modes, then follows parent PIDs through shells and
other wrappers. A matched ancestor takes precedence over any descendant,
even of another kind. Independent siblings count separately. For example,
`cursor-agent → sh → node …/xai-grok-agent-host.cjs` counts once under
Cursor Agent. A standalone `grok` CLI counts under Grok.

Conol runs agents through CLI backends. Direct children of `conol-engine`
running `codex app-server` or `opencode serve` count once each, alongside
Claude stream-JSON runs, Cursor stdio agents and Antigravity ACP processes.
Other app servers, OpenCode services, desktop launchers such as Claude's
`disclaimer → claude --args-from-env`, Chrome bridges and known MCP,
language-server and worker modes are excluded.

Only aggregate counts leave the host. Restricted process visibility, renamed
binaries, new CLI options and reparented processes can affect this estimate.
Older agents included some helpers. Upgrading preserves the metric IDs and
historical readings, so a step down in a chart can reflect the upgrade.

### Conol sessions

A computer can also share how many Conol sessions are **working** (a turn in
progress), **waiting** on a person or **idle**. The counts come from Conol's
own engines, for up to three environments, and are separate from the CLI
process counts. Sharing is opt-in on the agent. Without it, all `x.conol.*`
readings stay null and the dashboard shows Agent CLIs as before.

The agent sends a second record after the host report is acknowledged:

```json
{"conol":{"v":1,"e":[["prod","ok",[1,2,0,0,0,0],1,4],["staging","offline"],null]}}
```

`e` always has three slots. Each is `null` (not configured), `[role, state]` or
`[role, "ok", [working by agent], waiting, idle]`. The agent order is claude,
codex, cursor (Grok Build), opencode, agy, other. Counts are 0–9,999. Roles are
`default`, `prod`, `staging`, `dev`, `test` and `other`, each used once at most.
States other than `ok` are `offline`, `missing`, `unknown`, `stale` and
`invalid`. No session names, prompts, models or paths are sent. Like all
telemetry, the counts are plaintext on the LAN.

| Capability (`x.conol.`) | Meaning |
| --- | --- |
| `working`, `waiting`, `idle` | Totals over every configured environment |
| `working-<agent>` | Working total for each of the six agents |
| `env<N>-working`, `-waiting`, `-idle` | Counts for slot 0, 1 or 2 |
| `env<N>-role`, `-state`, `-by-agent` | Text: role, state and the six working counts |

A stopped (`offline`) environment adds zero to the totals. If any configured
environment is `missing`, `unknown`, `stale` or `invalid`, every total is null
and the dashboard shows each environment on its own. Text and nulls have no
history. Two running environments add 216,000 samples per day, three 259,200.

Conol and host records update only their own readings, and each expires after
25 seconds without a valid one. An invalid Conol record clears the Conol
readings alone. A host timeout or disconnect clears them too. Paired computers
gain the readings without re-adoption and keep their IDs and history. Older
gateways acknowledge and ignore the record.

## Device contract and recovery

Without an explicit gateway, the agent broadcasts PD2 every five seconds until adopted. See
[provisioning](device-provisioning.md) for the trust model. Any reachable
controller can claim a new device. The offer is verified and saved atomically
to `~/.config/penatia-agent/gateway.json` (0600). Protect this file and
never copy it between computers. Only authenticated [P1](device-sessions.md)
sessions carry telemetry. The LAN can see the values in plaintext.

Each report is one JSON line under the 1024-byte P1 limit. The agent and
Wasm plugin share the Rust [report type](../plugins/host/src/lib.rs).
The positive integer `cpu_count` maps to the unitless `x.host.cpu-count`
(Logical CPUs) on endpoint 1. The optional strings `cpu_model` and
`os_version` map to `x.host.cpu-model` and `x.host.os-version`.
Older agents may omit all three. Missing fields yield null readings,
so the dashboard hides the ratio and reference line without a CPU count.
Existing computers pick up the new capabilities without re-adoption.

`load` is [1, 5, 15 minutes], `memory` and `swap` are [used, total],
`root` is [free, total], `network` is [rx, tx], and `disk` is [read, write]
or null. The fixed order of `agents` is claude, codex, cursor-agent, grok,
opencode, agy, gemini, aider. The guest derives totals and percentages.
With all 26 numeric readings available, each host adds 374,400 samples per
day at full cadence. The two text fields have no numeric history. Monitor
database space when enrolling multiple computers.

The guest marks the computer offline on disconnect or after 25 seconds
without a valid report. The agent expects signed acknowledgements and
retries failed sessions with exponential backoff from 1 to 60 seconds.
There is no offline spool. Remove access from the device page to clear
the local credential via signed leave or a verified release token on
reconnect. Stop the service as well if the computer should stay undiscoverable.
If the gateway is permanently lost, stop the agent, remove the local gateway
file and restart to enroll with a fresh ID. Retire the prior entry on the
old gateway if available. Ordinary re-adoption starts new history.
