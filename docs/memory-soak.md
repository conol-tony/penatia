# Dashboard Memory Regression Soak & Recurrence Capture

Procedure for running CDP-free memory acceptance checks on macOS and for
capturing diagnostic evidence if a headed browser tab ever grows abnormally
(Penatia #4).

## 1. CDP-free macOS acceptance soak

Playwright and DevTools enable Blink's `InspectorNetworkAgent`, which buffers
response bodies in `PartitionAlloc` (`App-Specific Tag 14`) and creates a false
`+3.7–4.5 MiB/min` growth signal. Acceptance runs must use **no CDP, no
Playwright, no DevTools, no tracing, and no forced GC**.

The byte budget (`<= 150,000 B/min` / `<= 4,500,000 B` per 30 visible minutes)
is now measured directly on the mounted built UI in `web/test/dashboard.cjs`
(`PENATIA_FIXTURE_SUITE=bytes`) and confirmed from decoded forwarder logs during
live soaks. Note on the 15-minute range: `planTelemetryFetch` permits a
3-bucket tail on a 2-bucket boundary jitter jump (re-reading the old open bucket
instead of forcing a full resync); a 3-bucket jump still forces a full.

Run the external sampler and GET-only loopback forwarder:

```sh
# 60-minute check on device 5 at 24 hours (repeat for 15m/90, 1h/120, 6h/180,
# device 4 at 15m/90, and --overview):
node web/test/memory-soak.mjs \
  --upstream http://127.0.0.1:18080 \
  --out /tmp/penatia-soak-dev5-24h \
  --minutes 60 \
  --device 5 \
  --buckets 240

# 8-hour overnight check (keep display awake with `caffeinate -d`):
caffeinate -d node web/test/memory-soak.mjs \
  --upstream http://127.0.0.1:18080 \
  --out /tmp/penatia-soak-dev5-24h-8h \
  --minutes 480 \
  --device 5 \
  --buckets 240 \
  --overnight
```

Acceptance requires launching a clean headed Incognito root via `memory-soak.mjs`
(passing `--pid` directly is diagnostic-only and fails acceptance).

Steps when the clean headed Incognito window opens:
1. Do **not** open DevTools. Log in normally with the owner token (or supply
   `--auto-token-env PENATIA_OWNER_TOKEN` for unattended headed runs using a
   one-time loopback-only bootstrap that never logs the token).
2. Navigate to the target device/range and scroll `#chart-cpu` into view on host pages.
3. In interactive mode, open **Chrome Task Manager** (`Window → Task Manager`),
   locate the tab's renderer PID, and enter it at the prompt.
4. The sampler locks onto both the launched Chrome root `(PID, start time)` and
   its child renderer `(PID, start time)`, schedules `vmmap -summary` + GPU/Network
   RSS samples against absolute 30 s deadlines, injects a test-only visibility /
   navigation / reload beacon strictly inside the forwarder's HTML response (never
   in `web/src` or `web/dist`), checks macOS sleep via `pmset -g log` + monotonic
   clock drift, records sanitized query classification with uncompressed decoded
   byte lengths (`forwarder.jsonl`, `validity.jsonl`, no tokens or response bodies),
   and exits nonzero on any contamination or threshold failure:
   - Signed OLS slope of `Physical footprint` (MiB) over the **last two-thirds**
     of the run must be finite and `<= 0.5 MiB/min`.
   - Rising GC troughs (10-minute rolling window minima after warm-up) are
     tracked and flagged for repeat/overnight review when rising monotonically.
   - Overnight runs (`--overnight` or duration `>= 180 min`) fail if
     `last_5min_median - first_5min_median > 250 MiB`; `--overnight` acceptance
     requires the full `480` minutes.
   - Full elapsed duration (`>= expectedMinutes`), monotone timestamps, positive
     stable root and renderer PID/start time, `>= 90%` of scheduled 30 s slots
     valid, and `<= 90 s` between valid measurements including leading/trailing
     edge gaps are all required.
   - Any wrong route or bucket width, missing in-run full resyncs, complete
     visible minute without the selected main stream (or Overview's real tile +
     registry streams on `--overview`), any hide/navigation/reload (including
     during the first 15 s), OS sleep, missing log/identity evidence, or
     debugging/tracing flag anywhere in root or renderer processes fails the run.
   - `Tag 14` (`PartitionAlloc`) byte slope and first/last 5-minute median region
     counts are reported and flagged on sustained increases.

Run the assertion unit tests (including flat, measured healthy 45–123 MiB
sawtooth across all phases, rising-sawtooth trough control, leaks, gaps, and
all negative contamination cases):

```sh
node web/test/memory-soak.test.mjs
```

## 2. Capturing a real headed recurrence

If a Penatia tab in a normal headed Chrome profile grows unexpectedly again,
capture the following **before** opening DevTools, reloading, or closing the tab:

1. **Chrome Task Manager** (`Window → Task Manager`, right-click headers to enable columns):
   - Tab name, Process ID (`<renderer_pid>`), `Memory footprint`, `JavaScript memory`, and the separate `GPU Process` row (`<gpu_pid>`).
2. **Environment notes** (never record the bearer token or `localStorage` contents):
   - Chrome version (`chrome://version`), enabled extensions, whether DevTools or any inspector was open, total open tabs, active route and time range, tab uptime, visible time, and macOS sleep/wake history (`pmset -g log | grep -E "Sleep|Wake" | tail -n 20`).
3. **Native allocator snapshots** immediately and again 5 minutes later:
   ```sh
   vmmap -summary <renderer_pid> > /tmp/penatia-bloated-t0.txt
   vmmap -summary <gpu_pid>      > /tmp/penatia-bloated-gpu-t0.txt
   # wait 5 minutes
   vmmap -summary <renderer_pid> > /tmp/penatia-bloated-t5.txt
   ```
4. Compare `Physical footprint`, `App-Specific Tag 14` (PartitionAlloc), `App-Specific Tag 16` (V8/Oilpan), `IOSurface`/Metal, and `CG raster` against a clean headed Incognito run of the same route, varying one factor at a time (extensions, DevTools, sleep/wake).
