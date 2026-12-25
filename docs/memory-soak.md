# Dashboard Memory Regression Soak & Recurrence Capture

Procedure for running CDP-free memory acceptance checks on macOS and for
capturing diagnostic evidence if a headed browser tab ever grows abnormally
(Penatia #4).

## 1. CDP-free macOS acceptance soak

Playwright and DevTools enable Blink's `InspectorNetworkAgent`, which buffers
response bodies in `PartitionAlloc` (`App-Specific Tag 14`) and creates a false
`+3.7–4.5 MiB/min` growth signal. Acceptance runs must use **no CDP, no
Playwright, no DevTools, no tracing, and no forced GC**.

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

Steps when the clean headed Incognito window opens:
1. Do **not** open DevTools. Log in normally with the owner token.
2. Navigate to the target device/range and scroll `#chart-cpu` into view on host pages.
3. Open **Chrome Task Manager** (`Window → Task Manager`), locate the tab's renderer PID, and enter it at the prompt.
4. The sampler locks onto `(PID, process start time)`, records `vmmap -summary` + GPU/Network RSS every 30 s, derives reload/range/visibility integrity strictly from the GET-only forwarder log (`forwarder.jsonl`, no tokens or response bodies logged), and exits nonzero on any contamination or threshold failure:
   - OLS slope of `Physical footprint` (MiB) over the **last two-thirds** of the run must be finite and `<= 0.5 MiB/min`.
   - Overnight runs (`>= 180 min`) also fail if `last_5min_median - first_5min_median > 250 MiB`.
   - Any wrong range, instrumented flag, reload, PID/start-time change, sampling gap `> 90 s`, `< 90%` valid samples, or complete visible minute without expected telemetry fails the run.
   - `Tag 14` (`PartitionAlloc`) byte slope and first/last 5-minute median region counts are reported and flagged on sustained increases.

Run the assertion unit tests (including flat, measured healthy 45–123 MiB sawtooth across all phases, leaks, gaps, and contamination):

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
