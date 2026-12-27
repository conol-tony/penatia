# Device-initiated sessions

A battery remote connects to one gateway TCP listener. A persistent session
traverses NAT and lets the existing audited HTTP command wait for an immediate
result. HTTP reports with command fetching would need a queue, expiration
and another request cycle. The gateway never dials or polls the remote.

Following DR-0010 and RFC 0003, the host owns sockets and credentials. An
explicit per-instance grant exposes a session as a duplex line stream through
the existing serial WIT events. A Wasm guest cannot bind arbitrary ports or
read the key. The guest owns the reports and command semantics. Keeping the
plugin instance and device key `remote` preserves device IDs and series.

For new devices see [device provisioning](device-provisioning.md). The shared listener routes the authenticated `hello <id>` to a dedicated plugin instance. For the legacy slot provision a unique 32-byte random key via the gateway environment
and USB. The remote stores the key and gateway host/port on its flash filesystem.
Use a stable gateway LAN address or resolvable DNS name. No device address,
Bonjour, port forwarding or serial bridge is needed.

## Wire format, version 1

An unpaired computer may answer the initial gateway nonce with a
[PC2 claim](device-provisioning.md#remote-tcp-claims) on this port. That
connection carries only adoption, and a new connection runs P1 afterward.

All records are LF-terminated ASCII. Gateway and device each send a fresh
16-byte random nonce as 32 lowercase hex characters, gateway first. All
subsequent lines are lowercase hex HMAC-SHA256, space and payload. The MAC
covers `P1`, direction (`D` or `G`), both hex nonces in wire order, an implicit
eight-digit lowercase hex counter per direction starting at zero, and the
payload excluding LF. The key is the 64 ASCII hex characters as provisioned.
The adopted device proves possession with `hello <id>` (legacy uses `hello`).
The gateway responds with `ready`. A signed `leave` ends the pairing.
The one exception to normal record framing is a revoked enrollment's
`removed <token>` response in place of ready. The remote verifies the
[release token](device-provisioning.md#removal-and-migration)
before clearing its gateway file. Reject
bad tags and disconnect on timeout. This authenticates both directions and
detects replay. Contents remain visible. Deploy on a trusted LAN or VPN.

The SF32 sends a JSON snapshot immediately and every ten seconds on USB or 25 seconds on battery. The host
acknowledges receipt with `.` so the remote can detect a silent link. Only an
explicit command sends `set ID ac ...[;ac ...]`. The board applies the edits,
transmits once, then returns `done ID PREVIOUS_SEND_COUNT JSON` or `fail ID`.
Unsolicited snapshots never complete commands. Drop pending work on loss
and never replay it on reconnect. The session driver waits up to seven
seconds for the result to allow for the ESP-AT receive poll and IR send.
A timeout can mean the reply was lost after transmission. Check the send
counter before considering a new command.

### Host drive health lines

In addition to its 6-second host report (and optional `{"conol":…}` line),
`penatia-agent` paces at most one drive health line per tick after the host
report is acknowledged:

* `{"drive":{…}}` — one self-contained drive snapshot (identity hash, metadata,
  mount mapping, state, source, age, and optional SMART metrics), bounded to
  the 958-byte unsigned P1 payload budget.
* `{"drives":{"v":1,"g":…,"n":…,"state":"ok"|"error"|"disabled",…}}` — sweep
  summary used by the guest to retire missing drives and arm the drive
  watchdog.

Older host guests ignore unknown envelopes while the session still acknowledges
them with `.`. Older agents never send drive lines, so no per-drive
capabilities are declared. See [hard drive health monitoring](disk-health.md).

### Host GPU lines

Host agents may also send signed extra JSON lines after the host report is
acknowledged, such as `{"conol":{"v":1,…}}` and `{"gpu":{"v":1,…}}` (see
[GPU monitoring](gpu-monitoring.md)). Each line is bounded by the same
1024-byte P1 limit (958 payload bytes after the 64-byte MAC, space, and LF).
Older guests that do not recognize an envelope ignore the payload while the
session still acknowledges it with `.`, so newer agents remain compatible with
older gateways.

## Signed agent update controls (`au1`)

Enrolled `dev.conol.host@<id>` routes register a per-connection in-band control
handler on the host side of the P1 session. Authenticated lines beginning with
`au1 ` share the same P1 sequence counters and HMAC authentication, refresh the
35-second idle timer, and bypass the Wasm guest entirely:

* `au1 check <version> <os> <arch> <key_ids> <mode> <state> <subject> <code>` →
  `au1 none`, `au1 offer PAR1 … <signature>`, or `au1 busy`.
* `au1 get <sha256> <offset>` → `au1 data <offset> <base64>`, `au1 gone`, or
  `au1 busy`.

Revocation is checked before and after control work, so `leave` always wins.
Routes without a control handler (SF32 remotes, legacy slots, or older
gateways) forward frames normally and acknowledge with `.`, allowing newer
agents to fall back cleanly while keeping telemetry active. See
[agent updates](agent-updates.md).
