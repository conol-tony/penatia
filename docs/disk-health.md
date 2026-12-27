# Hard drive health monitoring

`penatia-agent` collects per-drive SMART and OS-level storage health on a
10-minute sweep cadence and sends it over the existing authenticated P1 session.
Existing paired hosts pick up the new capabilities automatically with no
re-adoption and no database migration.

## What is collected per platform

| Platform | Inventory & mount mapping | Health source (first that works) |
| --- | --- | --- |
| **Linux** | `/sys/block/*` (physical non-removable disks; excludes `loop`, `ram`, `zram`, `sr`, `dm-`, `md`), `/proc/self/mountinfo` resolved through partitions, `dm-*`/`md*` `slaves/`, and `/sys/fs/btrfs/*/devices/` | 1. Root-exported `smartctl` JSON under `/run/penatia-smart/<node>.json`<br>2. Direct `smartctl --json=c` (`-n standby` for non-NVMe)<br>3. sysfs fallback (inventory, mapping, and `hwmon` temperature for non-rotational drives only) |
| **macOS** | `/usr/sbin/system_profiler -json SPNVMeDataType SPSerialATADataType` and `diskutil info -plist` (`APFSPhysicalStores` / `ParentWholeDisk`) | 1. `smartctl --json=c -x <bsd_name>` (if installed and accessible)<br>2. OS SMART verdict (`Verified` / `Failing`) from `system_profiler` |
| **Windows** | `Get-PhysicalDisk`, `Get-Partition`, `Get-Disk` via PowerShell (`-NoProfile -NonInteractive`, `CREATE_NO_WINDOW`; live execution awaits the Windows agent merge) | OS `HealthStatus` (`Healthy` / `Warning` / `Unhealthy`) plus `Get-StorageReliabilityCounter` (`Temperature`, `Wear`, `PowerOnHours`) when accessible |

### Agent controls and inspection

Run a one-shot local sweep without pairing or network traffic:

```sh
penatia-agent --sample-drives
```

Environment switches:

* `PENATIA_DISK_HEALTH=off` — disables drive collection and clears live drive readings on the gateway.
* `PENATIA_SMARTCTL=/absolute/path` — overrides `smartctl` discovery.
* `PENATIA_SMART_DIR=/path` — overrides the Linux export directory (default `/run/penatia-smart`).

## Capabilities

All drive capabilities are read-only, reportable, nullable extensions on
endpoint 4 (`Root volume · /`):

| Capability | Type | Unit / range | Meaning |
| --- | --- | --- | --- |
| `x.host.drive-scan` | Text | — | Static capability declared at init: compact JSON `{"v":1,"state","n","more","reason"?}` |
| `x.host.drive-<id>-info` | Text | ≤ 700 B | Compact JSON metadata (`node`, `model`, `sn`, `bus`, `kind`, `cap`, `state`, `reason`, `src`, `os`, `flags`, `weak`, `age`, `root`, `mounts`, `more`) |
| `x.host.drive-<id>-health` | Bool | — | SMART overall self-assessment (`smart_status.passed`; forced `false` if exit bit 3 is set) |
| `x.host.drive-<id>-temperature` | Float | °C (−40 … 150) | Drive temperature from SMART or non-rotational `hwmon` |
| `x.host.drive-<id>-wear` | Int | % (0 … 255) | NVMe `percentage_used` or ATA `endurance_used.current_percent` |
| `x.host.drive-<id>-reallocated` | Int | ≥ 0 | ATA attribute 5 (`Reallocated_Sector_Ct`) |
| `x.host.drive-<id>-pending` | Int | ≥ 0 | ATA attribute 197 (`Current_Pending_Sector`) |
| `x.host.drive-<id>-uncorrectable` | Int | ≥ 0 | ATA attribute 198 (`Offline_Uncorrectable`) |
| `x.host.drive-<id>-media-errors` | Int | ≥ 0 | NVMe `media_errors` |
| `x.host.drive-<id>-critical-warning` | Int | 0 … 255 | NVMe `critical_warning` bitmask |
| `x.host.drive-<id>-power-on-hours` | Int | h (≥ 0) | `power_on_time.hours` |
| `x.host.drive-<id>-written` | Float | B (≥ 0) | NVMe `data_units_written × 512,000` |

## Cadence and freshness

* The agent runs one background sweep immediately after enrollment, then every
  10 minutes (600 s) with a 20 s per-command timeout and 90 s total sweep cap.
* Drives are paced at one signed line per 6-second P1 tick (after the host and
  Conol lines), followed by the `{"drives":…}` summary. Up to 16 drives are
  reported per sweep (~102 s worst case).
* Reconnecting re-queues the latest sweep immediately with its real `age`.
* The guest arms a watchdog for `1,800,000 − max(age) × 1,000` ms and clears
  live drive readings on disconnect, host timeout, or watchdog expiry.
* The dashboard marks a drive **Last check expired** (`stale`) when
  `now − checkedAt > 45 min`; stale drives emit no alerts.

## Alert thresholds

Only measured problems raise Warning or Critical signals. **Missing SMART
coverage never blocks a host's "Healthy" status** — it is shown as a neutral
coverage note instead.

| Signal | Warning | Critical | Clear band |
| --- | --- | --- | --- |
| SMART overall | — | `health === false`, or exit bit 3 or 4 | Fresh contrary reading |
| OS verdict | `warning` | `failing` or `unhealthy` | Fresh contrary reading |
| NVMe critical warning | Bit 1 only (temperature) | Any of bits 0, 2, 3, 4 | Reads `0` |
| Temperature — HDD / unknown | ≥ 50 °C | ≥ 60 °C | < 47 °C / < 57 °C |
| Temperature — SATA/other SSD | ≥ 60 °C | ≥ 70 °C | < 57 °C / < 67 °C |
| Temperature — NVMe | ≥ 70 °C | ≥ 80 °C | < 67 °C / < 77 °C |
| Reallocated, pending, uncorrectable, media errors | > 0 | — | Reads `0` |
| Wear used | ≥ 90% | ≥ 100% | < 88% / < 98% |

Exit bits 5–7, power-on hours, and total bytes written are informational only.

## Linux permissions

Reading SMART attributes requires raw device commands: `CAP_SYS_RAWIO` for SATA
passthrough, `CAP_SYS_ADMIN` for NVMe admin commands, plus read access to the
block device node. Adding the agent user to the `disk` group is neither
sufficient (it does not grant `CAP_SYS_RAWIO`/`CAP_SYS_ADMIN`) nor safe (it
grants raw write access to every disk).

Because the shipped user unit (`deploy/penatia-agent.service`) sets
`NoNewPrivileges=yes`, the kernel ignores setuid bits and file capabilities on
`execve`, and `sudo` refuses to run. **Setuid `smartctl`, `setcap` on
`smartctl`, and `sudoers` `NOPASSWD` rules all fail from inside the shipped
unit.**

### Option A: Root exporter timer (supported and recommended)

Keep `penatia-agent` completely unprivileged and install the root-owned systemd
timer that exports `smartctl --json=c` snapshots into `/run/penatia-smart/`.
The agent validates that each export file is a regular file (opened with
`O_NOFOLLOW`, verified via `fstat`), owned by `uid 0` inside a root-owned
directory, not group- or world-writable, at most 1 MiB, at most 15 minutes old,
and matching sysfs identity (every comparable serial and model field must agree,
allowing only libata's fixed 16-byte SCSI INQUIRY model truncation and a
whitespace-separated SAS vendor prefix before the product name).

**Install** (requires `smartmontools` installed):

```sh
sudo install -Dm755 deploy/penatia-smart-export /usr/local/sbin/penatia-smart-export
sudo install -Dm644 deploy/penatia-smart-export.service /etc/systemd/system/penatia-smart-export.service
sudo install -Dm644 deploy/penatia-smart-export.timer /etc/systemd/system/penatia-smart-export.timer
sudo systemctl daemon-reload
sudo systemctl enable --now penatia-smart-export.timer
```

**Verify:**

```sh
sudo systemctl start penatia-smart-export.service
ls -l /run/penatia-smart
penatia-agent --sample-drives
```

**Disable or remove:**

```sh
sudo systemctl disable --now penatia-smart-export.timer
sudo rm -f /etc/systemd/system/penatia-smart-export.{service,timer} \
           /usr/local/sbin/penatia-smart-export
sudo rm -rf /run/penatia-smart
sudo systemctl daemon-reload
```

### Option B: Privileged direct `smartctl` (not recommended)

If you choose not to use the timer, you can override `NoNewPrivileges=no` in a
drop-in for `penatia-agent.service` and apply
`setcap cap_sys_rawio,cap_sys_admin,cap_dac_read_search+ep` to a private copy
of `smartctl` pointed to by `PENATIA_SMARTCTL`. **Not recommended:** it removes
unit hardening and exposes raw disk capabilities to a network-facing user
service.

### Option C: No privileged access (graceful degradation)

With neither the exporter nor privileged `smartctl`, the agent degrades cleanly
to sysfs inventory, mount mapping, and non-rotational `hwmon` temperature.
Drives show "SMART unavailable" while healthy measured signals keep the host's
**Healthy** verdict.

## Standby behaviour

Non-NVMe probes on Linux and macOS pass `-n standby` to `smartctl`. When a
drive is spun down, `smartctl` exits with bit 1 set and a `STANDBY`/`SLEEP`
message; the agent reports `state: "asleep"` with no metrics, and the guest
preserves the last measured metrics and their original timestamps rather than
overwriting them or waking the drive. On sleeping drives, the dashboard expires
transient temperature alerts once the temperature metric's own timestamp is
older than 45 minutes while retaining persistent hardware faults. Rotational
drives never read `drivetemp` `hwmon` attributes because doing so can reset the
kernel spin-down timer.

## Privacy

* Drive IDs are the first 12 lowercase hex characters of
  `SHA-256("penatia-drive-v1\0" + kind + "\0" + value)` using WWID, else
  `model\0serial`, else weak `model\0cap\0node` (`weak: true`).
* Only the last 4 alphanumeric characters of the serial number (`sn`) and the
  trimmed model name leave the machine so you can locate the physical bay.
  Serials with 4 or fewer alphanumeric characters are omitted completely so a
  full serial number is never disclosed. Full serial numbers and WWNs never
  appear on the wire, in API responses, or in logs.
* Like all P1 telemetry, drive lines (including mount paths) are authenticated
  with HMAC-SHA256 but carried in plaintext. Deploy on a trusted LAN or VPN.
  Export files under `/run/penatia-smart` are mode `0644` and contain full
  `smartctl` JSON, which matches the serial visibility `/sys/block` already
  grants local users.

## Storage and retention

Drive telemetry uses the existing `app.capabilities` and `telemetry.telemetry`
day-partitioned tables with no schema migration. Each drive writes at most 10
numeric series × 144 sweeps = **1,440 rows/day** in steady state (under 2% of a
host's 6-second metrics; reconnect replays add one extra set each). Text
(`info`, `drive-scan`) and `null` values produce no telemetry rows. The guest
bounds dynamic declarations to 32 drive IDs per guest instance; historical
series for replaced drives remain queryable in PostgreSQL.

Penatia currently has no automated retention or rollup job; drive rows live as
long as host telemetry rows. The 31-day API query limit is a query span, not a
retention limit.

## Troubleshooting by `reason`

| `reason` | Meaning & remedy |
| --- | --- |
| `tool-missing` | `smartctl` not found and no export file exists. Install `smartmontools` and Option A, or set `PENATIA_SMARTCTL`. |
| `tool-incompatible` | `smartctl` output was not valid JSON (likely smartmontools < 7.0). Upgrade `smartmontools`. |
| `permission` | Direct `smartctl` lacked privileges, or export file had wrong owner/mode. Install Option A and verify `/run/penatia-smart/*.json` is owned by `root` and mode `0644`. |
| `export-stale` | Export file is older than 15 minutes. Check `systemctl status penatia-smart-export.timer`. |
| `export-mismatch` | Export file serial (or fallback model prefix/suffix) disagreed with sysfs (drive moved or replaced). Wait for the next timer run or run `systemctl start penatia-smart-export`. |
| `unsupported` | Device or bridge does not expose SMART (common on virtual disks and some USB bridges). |
| `timeout` | Probe exceeded 20 s or the 90 s sweep budget. Check `dmesg` for I/O errors. |
| `invalid` | Export file was a symlink, exceeded 1 MiB, or failed validation. |

## Limitations

* Hardware RAID controllers that hide member drives behind a single logical
  volume cannot report individual disk SMART data.
* Many USB-to-SATA/NVMe bridges block or mangle SMART passthrough.
* ZFS pool member mapping is not resolved automatically in v1.
* A drive that stays continuously in standby is never woken, so its SMART
  metrics remain empty until the drive naturally wakes.
* macOS and Windows do not ship a privileged SMART exporter in v1.
