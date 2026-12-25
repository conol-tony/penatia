// Unit tests for the CDP-free memory soak assertion (Penatia #4 Section 4.6 + fable note #2).
// Covers: flat trace, measured healthy sawtooth (45-123 MiB, GC every 3-10 min at EVERY phase),
// growing leak, overnight median delta > 250 MiB, truncated run, sampling gap > 90s,
// < 90% valid samples, PID/start-time switch, instrumented flags, reload & missing traffic in forwarder log.
//
// Run: node web/test/memory-soak.test.mjs

import assert from "node:assert/strict";
import { evaluateSoakRun, parseVmmapSizeMiB, parseVmmapSummary } from "./memory-soak-assert.mjs";

const BASE_TS = 1_800_000_000_000;

function makeForwarderTraffic(minutes, device = 5, buckets = 240) {
  const entries = [];
  for (let sec = 0; sec <= minutes * 60; sec += 10) {
    entries.push({
      ts: BASE_TS + sec * 1000,
      status: 200,
      decodedBytes: sec % 300 === 0 ? 75_000 : 8_000,
      pathname: `/api/v1/devices/${device}/telemetry`,
      device,
      buckets: sec % 300 === 0 ? buckets : 2,
      format: "compact-v1",
    });
  }
  return entries;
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
      physFootprintMiB: fpFn(sec),
      tag14MiB: opts.tag14Fn ? opts.tag14Fn(sec) : 22.0,
      tag14Regions: opts.tag14RegFn ? opts.tag14RegFn(sec) : 700,
      tag16MiB: Math.max(20, fpFn(sec) - 25),
    });
  }
  return samples;
}

function baseRun(minutes, samples, extra = {}) {
  return {
    launchFlags: ["--incognito", "--disable-extensions", "--no-first-run"],
    cdpDetected: false,
    samples,
    expectedMinutes: minutes,
    startTs: BASE_TS,
    endTs: BASE_TS + minutes * 60_000,
    forwarderEntries: makeForwarderTraffic(minutes),
    expectedDevice: 5,
    expectedRangeBuckets: 240,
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

// 2. Flat healthy 60-minute trace passes.
{
  const res = evaluateSoakRun(baseRun(60, makeSamples(60, () => 85.0)));
  assert.equal(res.pass, true, `flat should pass: ${JSON.stringify(res.failures)}`);
  assert.equal(res.metrics.fpSlopeLastTwoThirdsMiBPerMin, 0);
}

// 3. Fable note (2): Measured healthy sawtooth (45–123 MiB, GC every 3–10 min) at EVERY phase must pass!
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
        `healthy sawtooth (P=${periodMin}m, phase=${phaseSec}s) failed: slope=${res.metrics.fpSlopeLastTwoThirdsMiBPerMin}, failures=${JSON.stringify(res.failures)}`,
      );
    }
  }
  console.log(`healthy sawtooth 45-123 MiB (3-10m GC, all phases): PASS (${testedPhases} phase checks, max slope=${maxSlope.toFixed(4)} MiB/min <= 0.5)`);
}

// 4. Growing leak (+1.2 MiB/min) fails.
{
  const res = evaluateSoakRun(baseRun(60, makeSamples(60, (sec) => 60 + 1.2 * (sec / 60))));
  assert.equal(res.pass, false);
  assert(res.failures.some((f) => f.includes("slope")));
}

// 5. Overnight (480 min) flat-slope late jump exceeding 250 MiB median delta fails.
{
  const samples = makeSamples(480, (sec) => (sec < 600 ? 70 : 340));
  const res = evaluateSoakRun(baseRun(480, samples, { overnight: true }));
  assert.equal(res.pass, false);
  assert(res.failures.some((f) => f.includes("250 MiB")));
}

// 6. Truncated / short run fails.
{
  const res = evaluateSoakRun(baseRun(60, makeSamples(40, () => 80)));
  assert.equal(res.pass, false);
  assert(res.failures.some((f) => f.includes("short run")));
}

// 7. Sampling gap > 90s fails.
{
  const samples = makeSamples(60, () => 80).filter((s) => s.elapsedSec !== 930 && s.elapsedSec !== 960 && s.elapsedSec !== 990);
  const res = evaluateSoakRun(baseRun(60, samples));
  assert.equal(res.pass, false);
  assert(res.failures.some((f) => f.includes("sampling gap")));
}

// 8. < 90% valid samples fails.
{
  const samples = makeSamples(60, () => 80);
  for (let i = 0; i < 20; i++) samples[i].physFootprintMiB = null;
  const res = evaluateSoakRun(baseRun(60, samples));
  assert.equal(res.pass, false);
  assert(res.failures.some((f) => f.includes("valid sample ratio")));
}

// 9. PID switch fails; process start-time reuse fails.
{
  const samples = makeSamples(60, () => 80);
  samples[50].rendererPid = 9999;
  const res = evaluateSoakRun(baseRun(60, samples));
  assert.equal(res.pass, false);
  assert(res.failures.some((f) => f.includes("PID changed")));

  const samples2 = makeSamples(60, () => 80);
  samples2[50].rendererStartTime = "Fri Dec 25 10:25:00 2026";
  const res2 = evaluateSoakRun(baseRun(60, samples2));
  assert.equal(res2.pass, false);
  assert(res2.failures.some((f) => f.includes("start time changed")));
}

// 10. Instrumented launch flag fails.
{
  const res = evaluateSoakRun(
    baseRun(60, makeSamples(60, () => 80), { launchFlags: ["--incognito", "--remote-debugging-port=9222"] }),
  );
  assert.equal(res.pass, false);
  assert(res.failures.some((f) => f.includes("instrumented")));
}

// 11. Forwarder-derived reload & missing visible-minute traffic fail (zero bundle logger).
{
  const entries = makeForwarderTraffic(60);
  entries.push({ ts: BASE_TS + 120_000, status: 200, decodedBytes: 684, pathname: "/index.html", device: null, buckets: null, format: null });
  const res = evaluateSoakRun(baseRun(60, makeSamples(60, () => 80), { forwarderEntries: entries }));
  assert.equal(res.pass, false);
  assert(res.failures.some((f) => f.includes("reload detected")));

  const missingMin = makeForwarderTraffic(60).filter((e) => !(e.ts >= BASE_TS + 600_000 && e.ts < BASE_TS + 660_000));
  const res2 = evaluateSoakRun(baseRun(60, makeSamples(60, () => 80), { forwarderEntries: missingMin }));
  assert.equal(res2.pass, false);
  assert(res2.failures.some((f) => f.includes("missing expected telemetry traffic")));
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

console.log("memory-soak-assert unit tests: ALL 12 CASES PASS");
