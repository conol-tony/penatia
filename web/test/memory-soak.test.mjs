// Unit tests for the CDP-free memory soak assertion (Penatia #4 Section 4.6 + Astra Items 5-6 + Fable note #2).
// Covers: flat trace, measured healthy sawtooth (45-123 MiB, GC every 3-10 min at EVERY phase),
// rising sawtooth (+0.7 MiB/min) GC-trough warning, growing leak, overnight 480-min & +270 MiB jump
// even when overnight flag is false, Astra's exact counterexamples (41 samples / 90s spacing,
// 7 consecutive null footprints / 240s valid gap, 1 pre-t=0 240-bucket request + CPU-only traffic,
// reload in first 15s, wrong bucket width, Overview with detail/CPU-only traffic, missing logs/identity,
// diagnostic --pid mode, mid-run debugging flag, hidden/navigation/sleep events).
//
// Run: node web/test/memory-soak.test.mjs

import assert from "node:assert/strict";
import { evaluateSoakRun, parseVmmapSizeMiB, parseVmmapSummary } from "./memory-soak-assert.mjs";

const BASE_TS = 1_800_000_000_000;
const ROOT_CMD = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome --incognito --disable-extensions --no-first-run";
const RENDERER_CMD = "/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework/Helpers/Google Chrome Helper (Renderer) --type=renderer";

function makeForwarderTraffic(minutes, { device = 5, buckets = 240, bucketMs = 360_000, overview = false } = {}) {
  const entries = [];
  if (overview) {
    for (let sec = 0; sec <= minutes * 60; sec += 4) {
      entries.push({
        ts: BASE_TS + sec * 1000,
        status: 200,
        decodedBytes: 41_000,
        pathname: "/api/v1/devices",
      });
    }
    for (let sec = 0; sec <= minutes * 60; sec += 30) {
      const isFull = sec % 300 === 0;
      const b = isFull ? 60 : 2;
      const to = BASE_TS + sec * 1000;
      entries.push({
        ts: to,
        status: 200,
        decodedBytes: isFull ? 14_000 : 1_800,
        pathname: "/api/v1/devices/5/telemetry",
        device: 5,
        from: to - b * 60_000,
        to,
        buckets: b,
        bucketMs: 60_000,
        capCount: 4,
        hasCpu: true,
        hasMemoryPct: true,
        isCpuStream: false,
        isMiniStream: true,
        isMainStream: false,
        format: "compact-v1",
      });
    }
    return entries;
  }

  for (let sec = 0; sec <= minutes * 60; sec += 10) {
    const isFull = sec % 300 === 0;
    const b = isFull ? buckets : 2;
    const to = BASE_TS + sec * 1000;
    entries.push({
      ts: to,
      status: 200,
      decodedBytes: isFull ? 75_000 : 8_000,
      pathname: `/api/v1/devices/${device}/telemetry`,
      device,
      from: to - b * bucketMs,
      to,
      buckets: b,
      bucketMs,
      capCount: 34,
      hasCpu: true,
      hasMemoryPct: false,
      isCpuStream: false,
      isMiniStream: false,
      isMainStream: true,
      format: "compact-v1",
    });
  }
  return entries;
}

function makeValidity(hash = "#/devices/5") {
  return [{ ts: BASE_TS - 2000, kind: "ready", hidden: false, hash }];
}

function makeSamples(minutes, fpFn, opts = {}) {
  const stepSec = opts.stepSec ?? 30;
  const samples = [];
  for (let sec = 0; sec <= minutes * 60; sec += stepSec) {
    samples.push({
      ts: new Date(BASE_TS + sec * 1000).toISOString(),
      elapsedSec: sec,
      rendererPid: opts.pid ?? 4242,
      rendererStartTime: opts.startTime ?? "Fri Dec 25 10:00:00 2026",
      rendererCommand: opts.rendererCommand ?? RENDERER_CMD,
      chromeRootPid: opts.rootPid ?? 4200,
      chromeRootStartTime: opts.rootStartTime ?? "Fri Dec 25 09:59:55 2026",
      chromeRootCommand: opts.rootCommand ?? ROOT_CMD,
      physFootprintMiB: fpFn(sec),
      tag14MiB: opts.tag14Fn ? opts.tag14Fn(sec) : 22.0,
      tag14Regions: opts.tag14RegFn ? opts.tag14RegFn(sec) : 700,
      tag16MiB: Math.max(20, fpFn(sec) - 25),
    });
  }
  return samples;
}

function baseRun(minutes, samples, extra = {}) {
  const isOverview = Boolean(extra.isOverview);
  const expectedDevice = isOverview ? undefined : (extra.expectedDevice ?? 5);
  const expectedRangeBuckets = isOverview ? undefined : (extra.expectedRangeBuckets ?? 240);
  return {
    diagnosticOnly: false,
    chromeRootPid: 4200,
    chromeRootStartTime: "Fri Dec 25 09:59:55 2026",
    chromeRootCommand: ROOT_CMD,
    chromeSettingsVerified: true,
    launchFlags: ["--incognito", "--disable-extensions", "--no-first-run"],
    cdpDetected: false,
    sleepCheckPresent: true,
    sleepDetected: false,
    samples,
    expectedMinutes: minutes,
    intervalSec: 30,
    startTs: BASE_TS,
    endTs: BASE_TS + minutes * 60_000,
    forwarderEntries: makeForwarderTraffic(minutes, {
      device: expectedDevice ?? 5,
      buckets: expectedRangeBuckets ?? 240,
      overview: isOverview,
    }),
    visibilityEvents: makeValidity(isOverview ? "#/" : `#/devices/${expectedDevice ?? 5}`),
    expectedDevice,
    expectedRangeBuckets,
    isOverview,
    ...extra,
  };
}

// 1. vmmap parser unit check.
assert.equal(parseVmmapSizeMiB("92.7M"), 92.7);
assert.equal(parseVmmapSizeMiB("1G"), 1024);
assert.equal(parseVmmapSizeMiB("512K"), 0.5);
const parsed = parseVmmapSummary(`
Physical footprint:         118.4M
Physical footprint (peak):  126.6M
App-Specific Tag 14               48.0G    19.5M    17.4M    44.0M       0K       0K       0K      999
App-Specific Tag 16                1.4T    44.9M    44.9M    45.7M       0K       0K       0K      460
`);
assert.equal(parsed.physFootprintMiB, 118.4);
assert.equal(parsed.physPeakMiB, 126.6);
assert.equal(Number(parsed.tag14MiB.toFixed(1)), 61.4);
assert.equal(parsed.tag14Regions, 999);

// 2. Flat healthy 60-minute trace passes (both detail and Overview).
{
  const res = evaluateSoakRun(baseRun(60, makeSamples(60, () => 85.0)));
  assert.equal(res.pass, true, `flat detail should pass: ${JSON.stringify(res.failures)}`);
  assert.equal(res.metrics.fpSlopeLastTwoThirdsMiBPerMin, 0);
  assert.equal(res.metrics.risingTroughsFlag, false);

  const ov = evaluateSoakRun(baseRun(60, makeSamples(60, () => 78.0), { isOverview: true }));
  assert.equal(ov.pass, true, `flat overview should pass: ${JSON.stringify(ov.failures)}`);
}

// 3. Fable note (2): Measured healthy sawtooth (45-123 MiB, GC every 3-10 min) at EVERY phase must pass
//    and must NOT trigger rising-trough warnings!
{
  let testedPhases = 0;
  let maxSlope = -Infinity;
  for (const periodMin of [3, 4, 5, 6, 7, 8, 9, 10]) {
    const periodSec = periodMin * 60;
    for (let phaseSec = 0; phaseSec < periodSec; phaseSec += 15) {
      testedPhases++;
      const sawtooth = (sec) => {
        const frac = ((sec + phaseSec) % periodSec) / periodSec;
        return 45 + frac * (123 - 45);
      };
      const res = evaluateSoakRun(baseRun(60, makeSamples(60, sawtooth)));
      if (res.metrics.fpSlopeLastTwoThirdsMiBPerMin > maxSlope) {
        maxSlope = res.metrics.fpSlopeLastTwoThirdsMiBPerMin;
      }
      assert.equal(
        res.pass,
        true,
        `healthy sawtooth (P=${periodMin}m, phase=${phaseSec}s) failed: ${JSON.stringify(res.failures)}`,
      );
      assert.equal(res.metrics.risingTroughsFlag, false, `healthy sawtooth should not flag rising troughs`);
    }
  }
  console.log(`healthy sawtooth 45-123 MiB (3-10m GC, all phases): PASS (${testedPhases} phase checks, max slope=${maxSlope.toFixed(4)} MiB/min <= 0.5)`);
}

// 4. Astra Item 6: Rising sawtooth (+0.7 MiB/min on top of 45-123 MiB sawtooth) flags rising GC troughs!
{
  const risingSawtooth = (sec) => {
    const frac = (sec % 480) / 480;
    return 45 + frac * (123 - 45) + 0.7 * (sec / 60);
  };
  const res = evaluateSoakRun(baseRun(60, makeSamples(60, risingSawtooth)));
  assert.equal(res.metrics.risingTroughsFlag, true, "rising sawtooth (+0.7 MiB/min) must flag rising GC troughs");
  assert(res.warnings.some((w) => w.includes("rising GC troughs")));
}

// 5. Growing leak (+1.2 MiB/min) fails signed OLS gate.
{
  const res = evaluateSoakRun(baseRun(60, makeSamples(60, (sec) => 60 + 1.2 * (sec / 60))));
  assert.equal(res.pass, false);
  assert(res.failures.some((f) => f.includes("slope")));
}

// 6. Astra counterexample: 480-min run with +270 MiB median jump MUST FAIL even when CLI passes overnight: false!
{
  const samples = makeSamples(480, (sec) => (sec < 600 ? 70 : 340));
  const res = evaluateSoakRun(baseRun(480, samples, { overnight: false }));
  assert.equal(res.pass, false, "480m +270 MiB jump must fail even when overnight flag is false");
  assert(res.failures.some((f) => f.includes("250 MiB")));

  // And overnight: true requires >= 480 minutes!
  const shortOvernight = evaluateSoakRun(baseRun(180, makeSamples(180, () => 80), { overnight: true }));
  assert.equal(shortOvernight.pass, false, "overnight acceptance must require >= 480 min");
  assert(shortOvernight.failures.some((f) => f.includes("480 min")));
}

// 7. Astra counterexample: 41 samples spaced 90 s over 60 min (only 33.9% of scheduled 30 s slots) MUST FAIL!
{
  const sparse = makeSamples(60, () => 80, { stepSec: 90 });
  assert.equal(sparse.length, 41);
  const res = evaluateSoakRun(baseRun(60, sparse));
  assert.equal(res.pass, false, "41 samples @ 90s must fail scheduled 30s slot coverage");
  assert(res.failures.some((f) => f.includes("valid scheduled slot ratio")));
}

// 8. Astra counterexample: 7 consecutive null footprints (240 s valid gap) MUST FAIL!
{
  const samples = makeSamples(60, () => 80);
  for (let i = 20; i < 27; i++) samples[i].physFootprintMiB = null;
  const res = evaluateSoakRun(baseRun(60, samples));
  assert.equal(res.pass, false, "7 consecutive null footprints (240s valid gap) must fail");
  assert(res.failures.some((f) => f.includes("valid measurement gap")));

  // Leading-edge and trailing-edge valid gaps > 90s also fail!
  const leadGap = makeSamples(60, () => 80);
  for (let i = 0; i < 4; i++) leadGap[i].physFootprintMiB = null; // first valid at 120s
  assert.equal(evaluateSoakRun(baseRun(60, leadGap)).pass, false);

  const trailGap = makeSamples(60, () => 80);
  for (let i = trailGap.length - 4; i < trailGap.length; i++) trailGap[i].physFootprintMiB = null;
  assert.equal(evaluateSoakRun(baseRun(60, trailGap)).pass, false);
}

// 9. Short run, non-monotone timestamps, null/zero PID, missing/changed start time, diagnostic-only --pid all FAIL!
{
  assert.equal(evaluateSoakRun(baseRun(60, makeSamples(59, () => 80))).pass, false);

  const nonMono = makeSamples(60, () => 80);
  nonMono[10].elapsedSec = nonMono[9].elapsedSec;
  assert.equal(evaluateSoakRun(baseRun(60, nonMono)).pass, false);

  const zeroPid = makeSamples(60, () => 80, { pid: 0 });
  assert.equal(evaluateSoakRun(baseRun(60, zeroPid)).pass, false);

  const pidSwitch = makeSamples(60, () => 80);
  pidSwitch[50].rendererPid = 9999;
  assert.equal(evaluateSoakRun(baseRun(60, pidSwitch)).pass, false);

  const startSwitch = makeSamples(60, () => 80);
  startSwitch[50].rendererStartTime = "Fri Dec 25 10:25:00 2026";
  assert.equal(evaluateSoakRun(baseRun(60, startSwitch)).pass, false);

  const diag = evaluateSoakRun(baseRun(60, makeSamples(60, () => 80), { diagnosticOnly: true }));
  assert.equal(diag.pass, false);
  assert(diag.failures.some((f) => f.includes("diagnostic only")));
}

// 10. Missing evidence (forwarder log, visibility log, sleep check, root identity, settings check) all FAIL!
{
  const base = makeSamples(60, () => 80);
  assert.equal(evaluateSoakRun(baseRun(60, base, { forwarderEntries: undefined })).pass, false);
  assert.equal(evaluateSoakRun(baseRun(60, base, { visibilityEvents: undefined })).pass, false);
  assert.equal(evaluateSoakRun(baseRun(60, base, { sleepCheckPresent: false })).pass, false);
  assert.equal(evaluateSoakRun(baseRun(60, base, { chromeRootPid: null })).pass, false);
  assert.equal(evaluateSoakRun(baseRun(60, base, { chromeSettingsVerified: false })).pass, false);
}

// 11. Astra Item 5 counterexamples:
//     (a) Single pre-t=0 240-bucket request followed ONLY by 30-bucket CPU traffic MUST FAIL!
{
  const cpuOnly = [
    {
      ts: BASE_TS - 1000, // setup phase before t=0!
      status: 200,
      decodedBytes: 75_000,
      pathname: "/api/v1/devices/5/telemetry",
      device: 5,
      from: BASE_TS - 86_400_000,
      to: BASE_TS,
      buckets: 240,
      bucketMs: 360_000,
      capCount: 34,
      isCpuStream: false,
      isMiniStream: false,
      isMainStream: true,
    },
  ];
  for (let sec = 0; sec <= 3600; sec += 10) {
    const to = BASE_TS + sec * 1000;
    cpuOnly.push({
      ts: to,
      status: 200,
      decodedBytes: 900,
      pathname: "/api/v1/devices/5/telemetry",
      device: 5,
      from: to - 300_000,
      to,
      buckets: 30,
      bucketMs: 10_000,
      capCount: 1,
      hasCpu: true,
      isCpuStream: true,
      isMiniStream: false,
      isMainStream: false,
    });
  }
  const res = evaluateSoakRun(baseRun(60, makeSamples(60, () => 80), { forwarderEntries: cpuOnly }));
  assert.equal(res.pass, false, "setup 240-bucket + CPU-only traffic must fail");
  assert(res.failures.some((f) => f.includes("insufficient in-run full resyncs")));
  assert(res.failures.some((f) => f.includes("missing selected main telemetry")));
}

//     (b) Reload inside the first 15 s, visibility hide, route navigation, OS sleep, mid-run debugging flag all FAIL!
{
  const base = makeSamples(60, () => 80);
  const earlyReload = makeForwarderTraffic(60);
  earlyReload.push({ ts: BASE_TS + 5_000, status: 200, decodedBytes: 684, pathname: "/index.html" });
  assert.equal(
    evaluateSoakRun(baseRun(60, base, { forwarderEntries: earlyReload })).pass,
    false,
    "reload in first 15 s must fail",
  );

  const hiddenEv = [...makeValidity(), { ts: BASE_TS + 10_000, kind: "hidden", hidden: true, hash: "#/devices/5" }];
  assert.equal(evaluateSoakRun(baseRun(60, base, { visibilityEvents: hiddenEv })).pass, false);

  const navEv = [...makeValidity(), { ts: BASE_TS + 20_000, kind: "hashchange", hidden: false, hash: "#/" }];
  assert.equal(evaluateSoakRun(baseRun(60, base, { visibilityEvents: navEv })).pass, false);

  assert.equal(evaluateSoakRun(baseRun(60, base, { sleepDetected: true })).pass, false);

  const midDebug = makeSamples(60, () => 80);
  midDebug[40].chromeRootCommand = `${ROOT_CMD} --remote-debugging-port=9222`;
  assert.equal(evaluateSoakRun(baseRun(60, midDebug)).pass, false);
}

//     (c) Overview with CPU-only traffic (no mini tile streams) or with detail main telemetry MUST FAIL!
{
  const base = makeSamples(60, () => 80);
  const cpuOnly = [];
  for (let sec = 0; sec <= 3600; sec += 10) {
    const to = BASE_TS + sec * 1000;
    cpuOnly.push({
      ts: to,
      status: 200,
      decodedBytes: 900,
      pathname: "/api/v1/devices/5/telemetry",
      device: 5,
      from: to - 300_000,
      to,
      buckets: 30,
      bucketMs: 10_000,
      capCount: 1,
      hasCpu: true,
      isCpuStream: true,
      isMiniStream: false,
      isMainStream: false,
    });
  }
  assert.equal(
    evaluateSoakRun(baseRun(60, base, { isOverview: true, forwarderEntries: cpuOnly })).pass,
    false,
    "Overview must reject CPU-only traffic without tile mini streams",
  );
  assert.equal(
    evaluateSoakRun(baseRun(60, base, { isOverview: true, forwarderEntries: makeForwarderTraffic(60) })).pass,
    false,
    "Overview must reject detail main telemetry",
  );
}

// 12. Tag 14 sustained increase flags review warning without a hardcoded 700-region cutoff.
{
  const samples = makeSamples(60, () => 90, {
    tag14Fn: (sec) => 20 + 0.4 * (sec / 60),
    tag14RegFn: (sec) => 600 + Math.round(sec / 6),
  });
  const res = evaluateSoakRun(baseRun(60, samples));
  assert.equal(res.metrics.tag14ReviewFlag, true);
  assert(res.warnings.length > 0);
}

console.log("memory-soak-assert unit tests: ALL CASES PASS");
