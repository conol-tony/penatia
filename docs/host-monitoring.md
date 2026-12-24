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
   listening on UDP 14627, omit the relay.
2. On the computer, from the repository root, build and optionally check
   a single local sample. This mode does no discovery and needs no pairing.

   ```sh
   cargo build --locked --release -p penatia-agent
   target/release/penatia-agent --sample
   ```

3. Start the agent using one of the methods below. For a foreground test,
   run `target/release/penatia-agent` instead.
4. On a trusted broadcast domain, match **Ready to adopt** in the log with
   the eight-character ID in **Overview → Discovered devices**. Name the
   computer and click **Adopt**. The next broadcast retrieves its offer.
   Open the new tile to inspect values and history. The host plugin is
   selected automatically. The gateway never executes commands on the host.

### macOS

Run as the logged-in user. The installer copies the release executable to
`~/.local/bin` and registers a login LaunchAgent. Rerun it after rebuilding
to upgrade in place.

```sh
deploy/install-agent-macos.sh
tail "$HOME/Library/Logs/penatia-agent.log"
launchctl print "gui/$(id -u)/ai.conol.penatia.agent"
```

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
systemctl --user enable --now penatia-agent.service
journalctl --user -u penatia-agent.service -n 20
```

Use `systemctl --user restart penatia-agent` after a binary update or
`systemctl --user disable --now penatia-agent` to stop and disable it.

## Data and interpretation

The agent samples at six-second intervals. The first report needs a
one-second baseline. CPU and memory come from sysinfo, including the OS's
own memory accounting. Load averages reflect runnable work and, on Linux,
uninterruptible tasks. Compare load with the number of logical CPUs.
Use the level of swap alongside memory and disk activity to investigate
pressure. Swap usage alone cannot show current paging.

The host guest declares five stable endpoints. The table omits the
`x.host.` prefix. The API stores bytes and bytes per second. The dashboard
uses decimal multiples (1 GB = 10⁹ bytes) and shows bucket averages with
min/max ranges. Hover over a trend for the time and average.

| Endpoint | Metrics | Meaning |
| --- | --- | --- |
| 1 Processor | `cpu-percent`, `load-1`, `load-5`, `load-15` | Aggregate 0–100% across CPUs and 1/5/15 minute load |
| 2 Memory | `memory-percent`, `memory-used`, `memory-total`, `swap-used`, `swap-total` | RAM and swap, with percentage derived from RAM used / total |
| 3 I/O | `network-rx`, `network-tx`, `disk-read`, `disk-write` | Bytes per second over actual elapsed time |
| 4 Root volume | `disk-free`, `disk-used`, `disk-total` | Space available to the user on /, total minus available, and capacity |
| 5 Coding agent processes | `agents`, `agents-<kind>` | Total and one count for each kind below |

The first version tracks only / and aggregate CPU. On APFS, free space
is shared across volumes. Used includes reserved space and space taken
by sibling volumes. Network totals exclude loopback and include virtual
interfaces, so traffic over tunnels or bridges can appear twice. Disk I/O
covers all visible block storage drivers on macOS (IORegistry) or whole
devices on Linux (/proc/diskstats with /sys/block device links). Unavailable
disk counters produce null readings. Counter resets and new devices
contribute zero for the first interval.

Counts cover live processes visible to the user, including idle CLIs and
servers. A session can have multiple processes, and a server can serve
multiple sessions. Match exact executable names and recognized interpreter
entry points, skipping zombies. The agent sends no process names, arguments,
usernames, mount paths or file contents. Restricted process visibility,
renamed binaries and wrappers can affect counts.

## Device contract and recovery

The agent broadcasts PD2 every five seconds until adopted. See
[provisioning](device-provisioning.md) for the trust model. Any reachable
controller can claim a new device. The offer is verified and saved atomically
to `~/.config/penatia-agent/gateway.json` (0600). Protect this file and
never copy it between computers. Only authenticated [P1](device-sessions.md)
sessions carry telemetry. The LAN can see the values in plaintext.

Each report is one JSON line under the 1024-byte P1 limit. The agent and
Wasm plugin share the Rust [report type](../plugins/host/src/lib.rs).
`load` is [1, 5, 15 minutes], `memory` and `swap` are [used, total],
`root` is [free, total], `network` is [rx, tx], and `disk` is [read, write]
or null. The fixed order of `agents` is claude, codex, cursor-agent, grok,
opencode, agy, gemini, aider. The guest derives totals and percentages.
At full cadence each host adds 360,000 numeric samples per day. Monitor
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
