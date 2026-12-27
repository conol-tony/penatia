# Automatic updates for `penatia-agent`

`penatia-agent` supports signed, in-band automatic updates over the existing
authenticated P1 TCP session (normally port `14626`). No separate listener,
push channel, or HTTP client on the monitored host is required.

## Scope and non-goals

* **Supported targets:** `linux-x86_64` (static musl), `linux-aarch64` (static
  musl), and `macos-aarch64` (native Apple Silicon).
* **Not included:** gateway binary updates, Wasm plugin updates, ESP/SF32
  firmware updates, binary delta patches, arbitrary download URLs, percentage
  rollouts, maintenance windows, or Windows automatic self-update (Windows
  manual bootstrap and future launcher-owned swap are documented below).
* macOS notarization and Windows Authenticode signing are separate operational
  concerns.

## Format, trust model, and key lifecycle

1. **Canonical manifest (`PAR1`):**
   `PAR1 <major.minor.patch> <os> <arch> <size> <sha256>` (ASCII, single
   spaces, size `1..=33554432` bytes, 64 lowercase hex SHA-256).
2. **Ed25519 signature:** signs `b"penatia-agent-release-v1\n" || manifest_bytes`
   and is verified with strict Ed25519 verification (`verify_strict`).
3. **Sidecar (`.release`):** exactly `<manifest>\n<128-hex-signature>\n`
   (≤ 512 bytes). Contains no URLs, paths, or commands.
4. **Trust anchors:**
   * Generate the signing seed offline on the publisher host only (outside
     checkouts and container build contexts):
     ```sh
     umask 077
     keydir=/data/services/penatia/release-key
     install -d -m 0700 "$keydir"
     penatia agent-release keygen --out "$keydir/agent-v1.seed"
     ```
   * Commit **only the 32-byte public key** to
     `crates/penatia-wire/src/release/keys.rs::TRUSTED_KEYS` (up to 4 keys).
     Optionally override gateway acceptance via top-level `agent_release_keys`
     in `deploy/penatia.toml` (absent inherits built-in keys; explicit `[]`
     disables uploads and offers). Agents never accept a runtime key override.
   * **Key rotation:** configure gateway with `[A, B]`, ship an A-signed bridge
     release embedding `[A, B]`, leave it `active` so offline A-only agents
     select it via their advertised `key_ids`, ship higher B-signed releases,
     then retire key A once the Computers table confirms migration.
   * **Compromise recovery:** set affected hosts to `hold`, withdraw suspect
     releases, replace `TRUSTED_KEYS`, and manually reinstall verified clean
     binaries over a trusted channel.

## Wire protocol, limits, and latency

* `au1 check <version> <os> <arch> <key_ids> <mode> <state> <subject> <code>`
  runs after the first accepted report and every 5 minutes (±10% jitter).
* `au1 get <sha256> <offset>` pulls sequential 690-byte chunks (RFC 4648
  canonical base64, ≤ 938-byte body, framed line ≤ 1024 bytes).
* Host and Conol 6-second reports stay prioritized: chunking stops at a 4 s
  cutoff per report cycle, and hashing/copying/20 s `--self-test` run off the
  report thread.
* **Latency note:** a 3 MiB binary requires ~4,560 sequential round trips
  (~137 s of RTT alone on a 30 ms Tailscale link). Partial downloads survive
  disconnects and resume from disk after a fresh identical offer.
* **Backward compatibility:** older gateways reply `.` to `au1` frames; the
  agent logs once per session, stops control polling for that session, and
  continues normal host/Conol monitoring. Older `0.1.0` agents never send `au1`
  or `{"agent":...}` records and show "No check received · may need manual
  bootstrap" in the UI.
* **Privacy:** P1 authenticates and prevents replay, but payloads are
  plaintext on the wire. Deploy on a trusted LAN or VPN (e.g. Tailscale).

## Local agent modes and CLI

Precedence: `PENATIA_UPDATE=auto|notify|off` > `~/.config/penatia-agent/update.json`
(`{"v":1,"mode":"auto"}`, mode `0600`) > default `auto`.

* `auto`: default for the standard user-owned `~/.local/bin/penatia-agent` on
  supported targets; custom user-owned paths named `penatia-agent` require an
  explicit local `auto` setting. Cargo `target/`, system paths, symlinks, root
  UID, group/world-writable paths, or low disk space fall back to `manual`
  while keeping monitoring active.
* `notify`: checks and advertises available updates without downloading.
* `off`: reports status only; never downloads or installs (stays `off` even on
  unwritable paths).
* Recovery of an already-swapped pending update stays active in all modes.

Inspection and offline recovery commands:

```sh
penatia-agent --version        # penatia-agent <version> <os>-<arch> <build>
penatia-agent --self-test      # 1 s warmup + local sample validation
penatia-agent --update-status  # read-only snapshot (no writes, no lock)
penatia-agent --rollback       # offline restore of verified .prev (service must be stopped)
```

## Signing, uploading, and staged promotion

On the publisher host:

```sh
penatia agent-release sign --key "$keydir/agent-v1.seed" \
  --version 0.2.1 --os linux --arch x86_64 penatia-agent-0.2.1-linux-x86_64
penatia agent-release verify --key "$PUBHEX" \
  penatia-agent-0.2.1-linux-x86_64 penatia-agent-0.2.1-linux-x86_64.release
```

Or use `deploy/release-agent.sh v0.2.1 [--upload]` to download, verify, sign,
and optionally upload drafts via a `0600` curl config file (keeping bearer
tokens out of argv and logs):

```sh
file=penatia-agent-0.2.1-linux-x86_64
manifest=$(sed -n '1p' "$file.release")
signature=$(sed -n '2p' "$file.release")
curl --fail-with-body --config "$PRIVATE_CURL_CONFIG" \
  -H 'Content-Type: application/octet-stream' \
  -H "X-Penatia-Manifest: $manifest" -H "X-Penatia-Signature: $signature" \
  --data-binary "@$file" "http://127.0.0.1:${PENATIA_HTTP_PORT:-18080}/api/v1/agent-releases"
```

If administering remotely behind an HTTPS reverse proxy, ensure the proxy
allows at least 32 MiB request bodies and ≥ 120 s upload timeouts on
`/api/v1/agent-releases`.

**Rollout stages** (global user admin in **Updates**):

1. Upload lands as **`draft`** (offered to nobody).
2. Promote per target to **`canary`** (offered only to hosts with policy `canary`).
3. Verify the canary completes probation (`applied`), keeps its device ID and
   telemetry series, and sustains fresh reports.
4. Promote per target to **`active`** (offered to `auto` and `canary` hosts).
5. **`withdrawn`** is terminal and stops new offers immediately; it cannot
   remotely downgrade an already-committed host. Deleting a `draft` or
   `withdrawn` artifact frees storage bytes while keeping its metadata row so
   that `(os, arch, version)` can never be reassigned different bytes.

## Reason codes and remedies

| Code | Meaning | Remedy |
|---|---|---|
| `sig` | Signature invalid or untrusted | Verify release was signed with a trusted key embedded in the agent |
| `digest` | Downloaded bytes failed SHA-256 | Re-upload clean artifact or inspect storage/network integrity |
| `size` | Length mismatch or out of bounds | Re-sign and re-upload intact binary |
| `target` | Offer target does not match host | Check platform matrix and upload matching target |
| `downgrade` | Offered version ≤ running version | Publish a strictly higher semantic version |
| `format` | Executable header invalid for target | Rebuild native static musl / Mach-O binary via `deploy/build-agent.sh` |
| `offset` | Chunk offset mismatch | Transient transfer error; agent retries after backoff |
| `io` | Filesystem permission or I/O error | Check `~/.local/bin` and `~/.config/penatia-agent` ownership and modes |
| `space` | Insufficient free space on install or config FS | Free disk space (`≥ 2× binary + 4 MiB` on install FS) |
| `selftest` | Staged `--self-test` exited nonzero or mismatched identity | Inspect release build; withdraw bad release |
| `swap` | Atomic rename or running-image check failed | Check filesystem permissions and restart service |
| `exec` | `exec` into new binary failed | Agent restores `.prev`; verify binary ABI/codesign for target |
| `probation` | Failed 3 starts or 10 min deadline before first accepted report | Agent auto-rolled back to `.prev`; check gateway connectivity and release health |
| `gone` | Release withdrawn, held, or budget exhausted mid-transfer | Re-check rollout policy/stage in Updates UI |
| `timeout` | Self-test or exchange timed out | Check host load and network latency |
| `config` | Malformed `update.json`, invalid `PENATIA_UPDATE`, or foreign journal | Fix or remove invalid config and restart |
| `history` | Corrupt `update-state.json`, missing/mismatched `.prev`, or full suppression list | Inspect `~/.config/penatia-agent/update-state.json` and follow offline rescue |
| `unsupported` | Unsupported OS/arch or ineligible install path (e.g. `target/`, system dir, symlink) | Install to `~/.local/bin/penatia-agent` or set `PENATIA_UPDATE=auto` for custom user path |

## Bootstrap from 0.1.0 and rollback runbook

Existing `0.1.0` agents cannot request updates. Deploy the updated gateway,
plugins, web UI, and `0006_agent_updates.sql` migration first (keep higher
releases in `draft` or hosts on `hold` during bootstrap). Verify `0.2.0`
assets offline on the publisher, transfer via authenticated SSH, and check
`EXPECTED_SHA256` before execution.

### Linux (`systemd --user`)

```sh
set -eu
case "$(uname -m)" in
  x86_64) arch=x86_64 ;;
  aarch64|arm64) arch=aarch64 ;;
  *) echo "Unsupported CPU" >&2; exit 1 ;;
esac
src="$HOME/Downloads/penatia-agent-0.2.0-linux-$arch"
bin="$HOME/.local/bin/penatia-agent"
test "$(sha256sum "$src" | cut -d' ' -f1)" = "${EXPECTED_SHA256:?use verified publisher hash}"
test -f "$bin" && test ! -L "$bin"
test ! -e "$bin.pre-0.2.0"
install -m 0755 "$src" "$bin.bootstrap"
"$bin.bootstrap" --version
"$bin.bootstrap" --self-test
"$bin.bootstrap" --sample
systemctl --user stop penatia-agent.service
cp -p "$bin" "$bin.pre-0.2.0"
mv -f "$bin.bootstrap" "$bin"
systemctl --user start penatia-agent.service
systemctl --user is-active penatia-agent.service
"$bin" --update-status
```

### Apple Silicon (`launchd`)

```sh
set -eu
test "$(uname -m)" = arm64
src="$HOME/Downloads/penatia-agent-0.2.0-macos-aarch64"
bin="$HOME/.local/bin/penatia-agent"
domain="gui/$(id -u)"
label=ai.conol.penatia.agent
plist="$HOME/Library/LaunchAgents/$label.plist"
test "$(shasum -a 256 "$src" | cut -d' ' -f1)" = "${EXPECTED_SHA256:?use verified publisher hash}"
plutil -lint "$plist"
test -f "$bin" && test ! -L "$bin"
test ! -e "$bin.pre-0.2.0"
install -m 0755 "$src" "$bin.bootstrap"
codesign --verify --strict "$bin.bootstrap"
"$bin.bootstrap" --version
"$bin.bootstrap" --self-test
"$bin.bootstrap" --sample
launchctl bootout "$domain/$label"
cp -p "$bin" "$bin.pre-0.2.0"
mv -f "$bin.bootstrap" "$bin"
launchctl bootstrap "$domain" "$plist"
"$bin" --update-status
```

### Manual rollback and offline rescue

Set the host policy to **`hold`** in Updates first, stop the service, run
`"$HOME/.local/bin/penatia-agent" --rollback`, verify `--version`, and start
the service again.

If the installed binary cannot start at all (for example a broken loader,
unsupervised exit, or corrupt install), restore the verified `.prev` (or
`.pre-0.2.0`) manually while the service is stopped:

```sh
set -eu
bin="$HOME/.local/bin/penatia-agent"
backup="$bin.prev"
test -f "$backup" && test ! -L "$backup"
case "$(uname -s)" in
  Linux) sum=$(sha256sum "$backup" | cut -d' ' -f1) ;;
  Darwin) sum=$(shasum -a 256 "$backup" | cut -d' ' -f1) ;;
  *) exit 1 ;;
esac
test "$sum" = "${EXPECTED_OLD_SHA256:?trusted previous digest required}"
install -m 0755 "$backup" "$bin.restore"
mv -f "$bin.restore" "$bin"
```

Never delete `gateway.json` or `conol.json` as an update repair step.

### Backups and retention

* `app.agent_releases` and `app.agent_release_artifacts` store up to 32 MiB
  uncompressed (`EXTERNAL`) per target release. Delete artifacts of superseded
  `withdrawn` or `draft` releases from the Updates page to reclaim database
  storage while preserving audit and version reservation.
* `app.agent_update_audit` is append-only and preserved across normal
  operations and host retirements.

### Windows follow-up

Automatic updates are not yet enabled on Windows (`main` does not include the
Windows agent branch). Updating a Windows agent remains a manual stop →
hash-verify → backup → reinstall workflow until a launcher-owned swap/recovery
mechanism and PE validation are implemented.

### Live rollout evidence checklist

Before declaring a live rollout verified, record (without credentials or seeds):

1. Exact release commit, versions (`0.2.0` → `0.2.1`), target triples, signed
   SHA-256 digests, and trusted `key_id`.
2. Baseline device IDs, placement, service paths, gateway routes, and metric
   series before bootstrap.
3. Canary promotion, observed `downloading` → `staged` → `applied` progression,
   `.prev` digest match, preserved device ID/series, and audit entries.
4. Verified offline `--rollback` (and isolated probation rollback test using
   disposable keys, never a crashing production build).
