# GPU monitoring

`penatia-agent` collects read-only GPU load, memory, temperature, power, and
clock telemetry as an ordinary user with no elevated privileges, no new network
port, and no database migration.

## Support matrix

Live ordinary-user hardware probes are the source of truth. Drivers that have
not been probed on live hardware are marked **fixture-only (unverified)**.

| Platform / driver | Metrics collected | Memory model | Verification status |
| --- | --- | --- | --- |
| Linux · Mali (`mali` via `devfreq`) | Utilization (`load`), clock (`cur_freq`/`max_freq`), unique `gpu-thermal` temperature | Integrated / shared (no VRAM) | **Verified at idle** (RK3568 Mali-G52, Linux 5.10.110; `panfrost` and non-zero load unverified) |
| Linux · Intel `i915` | RC6 **Powered up** (`awake`), clock (`rps_act_freq_mhz`/`rps_max_freq_mhz`) | Integrated / shared (no VRAM) | **Verified source** (Raptor Lake-P `8086:a7a8`, Jasper Lake `8086:4e71`) |
| macOS · Apple Silicon (`IOAccelerator` via `/usr/sbin/ioreg`) | Utilization (`Device Utilization %`), shared memory in use (`In use system memory`) | Integrated / shared (no total) | **Verified source** (Apple M5 probe) |
| Linux · Intel `xe` | RC6/gtidle **Powered up** (`awake`), clock (`act_freq`/`max_freq`) | Integrated or discrete | **Fixture-only (unverified)** |
| Linux · AMD `amdgpu` | Utilization (`gpu_busy_percent`), VRAM (discrete only, requiring non-`unknown` `mem_info_vram_vendor`), hwmon temp / power / clock | Dedicated (discrete) or unknown (APU) | **Fixture-only (unverified)** |
| Linux / Windows · NVIDIA (`nvidia-smi`) | Utilization, dedicated VRAM, temperature, power draw/limit, graphics clock | Discrete / dedicated | **Fixture-only (unverified)** |
| Linux · NVIDIA Jetson (`tegra` sysfs) | Utilization (`load / 10`), `GPU-therm` / `gpu-thermal` temperature | Integrated / shared | **Fixture-only (unverified)** |
| Windows · DXGI + PDH | Busiest GPU engine type utilization, dedicated VRAM usage (positively discrete NVIDIA only) | Dedicated or unknown | **Fixture-only (unverified)** — runs after Windows agent lands |

## Why Linux Intel iGPUs show "Powered up" instead of utilization

On stock Linux kernels with `kernel.perf_event_paranoid >= 2`, unprivileged
processes cannot open system-wide i915 PMU busy counters (`rcs0-busy`). Rather
than fabricating utilization from clocks or requiring root, Penatia reads
`gt/gt0/rc6_residency_ms` and publishes `100 × (1 − Δrc6_ms / Δt_ms)` as a
separate `awake` capability labelled **Powered up** ("Share of time the GPU was
out of standby"). It is never labelled as utilization, never alerts, and is null
on the first sample, counter reset, zero interval, or when RC6 is disabled.
Windows Intel GPUs sampled through DXGI/PDH report real engine utilization
(`src: "pdh-engine"`, `driver: "dxgi"`), so the dashboard selects the
`-utilization` series for DXGI/PDH providers and `-awake` for Linux `i915`/`xe`.

## Dedicated VRAM vs. shared memory

- **Dedicated VRAM** (`mem: "dedicated"`): discrete cards with a known capacity
  publish `vram-used` (bytes) and static `vram_total` inside the `info` JSON.
  The dashboard displays a bar with binary units (`GiB`) and derives the current
  percentage without storing a separate percentage series or computing
  historical percentages from today's capacity.
- **Shared system memory** (`mem: "shared"`): Apple Silicon reports driver
  `In use system memory` as `shared-used` in binary bytes with no total and no
  percentage bar. AMD APUs do not report carved-out UMA as dedicated VRAM.

## Capabilities (endpoint 1 · Processor)

Paired computers gain GPU capabilities on existing endpoint 1 without
re-adoption; existing series IDs are preserved. Anyone with a `view` grant on
endpoint 1 can read GPU capabilities and history. All GPU capabilities are
read-only (`readable`, `reportable`, `nullable`, never `writable`).

| Capability | Type | Unit | Range | History |
| --- | --- | --- | --- | --- |
| `x.host.gpu-scan` | Text (JSON) | — | — | None |
| `x.host.gpu-<id>-info` | Text (JSON) | — | — | None |
| `x.host.gpu-<id>-utilization` | Float | `%` | `0..=100` | Yes |
| `x.host.gpu-<id>-awake` | Float | `%` | `0..=100` | Yes |
| `x.host.gpu-<id>-vram-used` | Float | `B` | `>= 0` | Yes |
| `x.host.gpu-<id>-shared-used` | Float | `B` | `>= 0` | Yes |
| `x.host.gpu-<id>-temperature` | Float | `°C` | `-50..=200` | Yes |
| `x.host.gpu-<id>-power` | Float | `W` | `>= 0` | Yes |
| `x.host.gpu-<id>-clock` | Float | `MHz` | `>= 0` | Yes |

Static values (`vram_total`, `power_limit`, `clock_max`, `model`, `vendor`,
`driver`, `kind`, `mem`, `state`, `src`) live in `info` text JSON and cost zero
telemetry rows.

## Identity and history continuity

Each GPU ID is the first 12 lowercase hex characters of
`SHA-256("penatia-gpu-v1\0" + kind + "\0" + value)`:

- `pci`: `<dddd:bb:dd.f>\0<vvvv>:<dddd>` (lowercase) — PCI GPUs on Linux.
- `of`: `<device name>\0<first compatible>` — SoC GPUs (for example `fde60000.gpu\0arm,mali-bifrost`).
- `apple`: `<model>\0<IOAccelerator service ordinal>` — Apple Silicon.
- `win`: `<vvvv>:<dddd>:<subsys>:<rev>\0<ordinal sorted by LUID>` — all Windows DXGI adapters. Windows intentionally uses DXGI `win` identities for NVIDIA cards as well (rather than `pci`) because `DXGI_ADAPTER_DESC1` does not expose PCI bus/device/function without `nvidia-smi`, ensuring identity never changes when `nvidia-smi` fails, times out, or returns a reduced/partial query.

Identity never depends on DRM card numbering or whether a sensor or CLI succeeded.
On Windows, `nvidia-smi` readings are merged onto a DXGI adapter only when a
verified hardware association exists: a unique full-query `vendor:device` match
(which caches `pci_addr -> (LUID, vendor, device)`), or a reduced query matching
an already verified, still-present cache entry. Reduced queries never populate
the cache and never match by cardinality or model name; contradictory or
ambiguous multi-card matches retain their per-LUID DXGI/PDH metrics rather than
guessing across adapters. For Linux PCI-derived IDs, moving a card to a different
PCI slot starts a new series while installing an identical card in the same slot
continues the existing series; Windows `win` IDs do not encode PCI slot location,
and two identical Windows adapters may swap histories across boots because LUIDs
are assigned per boot.

## Wire protocol, 958-byte budget, cadence, and storage cost

GPU telemetry travels as one signed P1 line `{"gpu":{"v":1,"g":[...]}}` after
the host report (and optional Conol record) is accepted:

- **958-byte payload limit** (`penatia_wire::MAX_LINE - 66`): enforced in code
  by deterministic degradation — (1) drop `drv`, (2) shorten `model` to 16
  bytes, (3) drop trailing GPUs and increment `more`. Exact sizes pinned by unit
  tests: single Mali GPU `202 B`, single full discrete NVIDIA GPU `287 B`, four
  realistic full NVIDIA GPUs `957 B` (after dropping `drv` and shortening
  `model` to 16 bytes, keeping all 4 GPUs), and two worst-case GPUs `723 B`
  intact.
- **Cadence and expiry:** hosts with at least one GPU send one line every 6 s
  tick (25 s guest watchdog expiry; repeated early disconnects preserve the
  original 25 s inherited-scan deadline rather than postponing it). Hosts with
  no GPU send one empty record `{"gpu":{"v":1,"g":[]}}` per connection (and once
  if GPUs disappear), storing zero telemetry rows. Enumeration errors (including
  unreadable Linux identity files, unrecognized or statistics-free `ioreg`
  output, and before the first successful macOS `ioreg` or Windows DXGI scan)
  never emit an empty record: previously known GPUs stay listed as `unavailable`
  or the tick omits the GPU line so the watchdog ages out stale values rather
  than falsely reporting "No GPU detected".
- **Storage and retention:** at 6 s cadence (14,400 samples/day per live
  numeric series), a Mali SoC adds ~43,200 rows/day, an Intel i915 host adds
  ~28,800 rows/day, an Apple Silicon Mac adds ~28,800 rows/day, and a fully
  instrumented discrete card adds ~72,000 rows/day. GPU rows follow the same
  retention as host telemetry rows.
- **Runtime power management:** before spawning `nvidia-smi`, the agent checks
  `power/runtime_status` for every Linux NVIDIA PCI card and skips the spawn
  when **all** NVIDIA cards are `suspended` (reporting them `asleep`). On a
  mixed host with one active and one suspended NVIDIA card, `nvidia-smi` still
  runs for the active card. Discrete `amdgpu` cards skip hwmon reads when
  `suspended`. Command-backed providers (`ioreg`, `nvidia-smi`, Windows PDH) run
  on a background worker with a 1.5 s deadline: Unix commands poll pipes
  non-blockingly (`O_NONBLOCK` + `poll`) in bounded drain passes on the worker
  thread (zero detached reader threads even if a `setsid` descendant holds pipes
  open, and continuous stdout/stderr cannot bypass the deadline) and `SIGKILL`
  the process group on timeout; Windows runs with `CREATE_NO_WINDOW`, assigns
  the child to a Job Object (`KILL_ON_JOB_CLOSE` + `TerminateJobObject`), polls
  anonymous pipes non-blockingly via `PeekNamedPipe` (zero reader threads), and
  isolates PDH open/collect on a dedicated single-flight helper with a 1.5 s
  budget and backoff so a stalled PDH call cannot starve `nvidia-smi`; worker
  shutdown is bounded (300 ms) after provider teardown, and stale or superseded
  samples are discarded by start timestamp, so GPU collection never blocks host
  reports.

## Alerts

Only **GPU temperature** raises health signals:

| Level | Trigger | Clear (hysteresis) |
| --- | --- | --- |
| Warning | `>= 90 °C` | `< 87 °C` |
| Critical | `>= 100 °C` | `< 97 °C` |

Utilization, powered-up time, VRAM, shared memory, power, and clock never alert.
Missing, `asleep`, `unavailable`, or retired GPUs produce no signal and never
block a host from claiming **Healthy**.

## Privacy

Like host and Conol reports, GPU lines travel in plaintext inside the
authenticated P1 session (deploy over a trusted LAN or VPN). Model and driver
strings are sent as sanitized ASCII. GPU IDs are truncated SHA-256 hashes of
hardware addresses; NVIDIA GPU UUIDs and board serial numbers are never read or
transmitted, and raw CLI output is never logged.

## Environment switches and troubleshooting

- `PENATIA_GPU=off` — disable GPU collection completely (sends nothing; GPU
  section stays hidden).
- `PENATIA_GPU_ROOT=/path` — override the Linux sysfs/proc root (tests and
  offline diagnostics).
- `PENATIA_NVIDIA_SMI=/absolute/path` — override `nvidia-smi` discovery (no
  `PATH` search is performed).

Inspect the exact wire line locally without pairing or a gateway:

```sh
penatia-agent --sample-gpu
```

`penatia-agent --sample` output is unchanged.

## Limitations

Per-process GPU usage, NPUs (such as Rockchip RKNPU), NVIDIA MIG instances, fan
speed, memory/requested clocks, and privileged tools (`powermetrics`, root PMU,
`intel_gpu_top`, `radeontop`, `rocm-smi`, `tegrastats`) are out of scope in v1.
