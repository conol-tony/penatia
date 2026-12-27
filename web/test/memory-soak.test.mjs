// Unit tests for the CDP-free memory soak harness & evaluator (Penatia #4 Section 4.6 + Astra R3 #1-5 + Fable notes).
//
// Run: node web/test/memory-soak.test.mjs

import assert from "node:assert/strict";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { evaluateSoakRun, parseVmmapSizeMiB, parseVmmapSummary } from "./memory-soak-assert.mjs";
import {
  buildEvaluationInput,
  buildSanitizedChildEnv,
  selectEligibleRenderers,
  startFourGpuFixtureServer,
  startGetOnlyForwarder,
  verifyDisposableProfileClean,
} from "./memory-soak.mjs";

const BASE_TS = 1_800_000_000_000;
const ROOT_CMD =
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome --incognito --disable-extensions --no-first-run";
const RENDERER_CMD =
  "/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework/Helpers/Google Chrome Helper (Renderer) --type=renderer";
const GPU_CMD =
  "/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework/Helpers/Google Chrome Helper --type=gpu-process";

function makeForwarderTraffic(minutes, { device = 5, buckets = 240, bucketMs = 360_000, overview = false } = {}) {
  const entries = [];
  if (overview) {
    for (let sec = 0; sec <= minutes * 60; sec += 4) {
      entries.push({ ts: BASE_TS + sec * 1000, status: 200, decodedBytes: 41_000, pathname: "/api/v1/devices" });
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

function makeValidity(hash = "#/devices/5", chartId = "chart-cpu") {
  return [
    { ts: BASE_TS - 2500, kind: "load", hidden: false, hash, chartId: null, chartInViewport: null },
    { ts: BASE_TS - 2000, kind: "ready", hidden: false, hash, chartId, chartInViewport: true },
  ];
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
      devToolsPortFilePresent: false,
      prefsClean: true,
      lsofChecked: true,
      debuggingListenerDetected: false,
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
  const expectedScrollTarget = isOverview ? null : (extra.expectedScrollTarget === undefined ? "chart-cpu" : extra.expectedScrollTarget);
  return {
    diagnosticOnly: false,
    chromeRootPid: 4200,
    chromeRootStartTime: "Fri Dec 25 09:59:55 2026",
    chromeRootCommand: ROOT_CMD,
    chromeSettingsVerified: true,
    rendererCandidates: [{ pid: 4242, rssMiB: 130, startTime: "Fri Dec 25 10:00:00 2026" }],
    taskManagerConfirmed: false,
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
    visibilityEvents: makeValidity(isOverview ? "#/" : `#/devices/${expectedDevice ?? 5}`, expectedScrollTarget),
    expectedScrollTarget,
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

// 2. Flat healthy 60-minute trace passes (both detail with confirmed chart and Overview).
{
  const res = evaluateSoakRun(baseRun(60, makeSamples(60, () => 85.0)));
  assert.equal(res.pass, true, `flat detail should pass: ${JSON.stringify(res.failures)}`);
  assert.equal(res.metrics.validity.chartConfirmed, true);
  assert.equal(res.metrics.distinctValidSlots, 121);

  const ov = evaluateSoakRun(baseRun(60, makeSamples(60, () => 78.0), { isOverview: true }));
  assert.equal(ov.pass, true, `flat overview should pass: ${JSON.stringify(ov.failures)}`);
}

// 3. Fable note (2): Measured healthy sawtooth (45-123 MiB, GC every 3-10 min) at EVERY phase must pass!
{
  let testedPhases = 0;
  let maxSlope = -Infinity;
  for (const periodMin of [3, 4, 5, 6, 7, 8, 9, 10]) {
    const periodSec = periodMin * 60;
    for (let phaseSec = 0; phaseSec < periodSec; phaseSec += 15) {
      testedPhases++;
      const sawtooth = (sec) => 45 + (((sec + phaseSec) % periodSec) / periodSec) * (123 - 45);
      const res = evaluateSoakRun(baseRun(60, makeSamples(60, sawtooth)));
      if (res.metrics.fpSlopeLastTwoThirdsMiBPerMin > maxSlope) {
        maxSlope = res.metrics.fpSlopeLastTwoThirdsMiBPerMin;
      }
      assert.equal(res.pass, true, `healthy sawtooth failed: ${JSON.stringify(res.failures)}`);
      assert.equal(res.metrics.risingTroughsFlag, false);
    }
  }
  console.log(`healthy sawtooth 45-123 MiB (3-10m GC, all phases): PASS (${testedPhases} phase checks, max slope=${maxSlope.toFixed(4)} MiB/min <= 0.5)`);
}

// 4. Rising sawtooth (+0.7 MiB/min) flags rising GC troughs; +1.2 MiB/min fails OLS.
{
  const rising = (sec) => 45 + ((sec % 480) / 480) * (123 - 45) + 0.7 * (sec / 60);
  const res = evaluateSoakRun(baseRun(60, makeSamples(60, rising)));
  assert.equal(res.metrics.risingTroughsFlag, true);
  assert(res.warnings.some((w) => w.includes("rising GC troughs")));

  const leak = evaluateSoakRun(baseRun(60, makeSamples(60, (sec) => 60 + 1.2 * (sec / 60))));
  assert.equal(leak.pass, false);
}

// 5. Astra R3 #1: Wrong-child (GPU command), ambiguous-child (multiple renderers / runner-up within 2x),
//    and absent-chart / load-only validity MUST ALL FAIL!
{
  // Wrong child: GPU process command in samples -> FAIL!
  const gpuSamples = makeSamples(60, () => 80, { rendererCommand: GPU_CMD });
  const gpuRes = evaluateSoakRun(baseRun(60, gpuSamples));
  assert.equal(gpuRes.pass, false, "GPU child must be rejected");
  assert(gpuRes.failures.some((f) => f.includes("not an eligible tab renderer")));

  // selectEligibleRenderers excludes GPU, utility, extension, and top-chrome-webui.
  const eligible = selectEligibleRenderers(
    [
      { pid: 10, ppid: 4200, rssMiB: 200, command: GPU_CMD },
      { pid: 11, ppid: 4200, rssMiB: 150, command: `${RENDERER_CMD} --top-chrome-webui` },
      { pid: 12, ppid: 4200, rssMiB: 120, command: `${RENDERER_CMD} --extension-process` },
      { pid: 13, ppid: 4200, rssMiB: 110, command: RENDERER_CMD },
      { pid: 14, ppid: 9999, rssMiB: 190, command: RENDERER_CMD }, // wrong parent
    ],
    4200,
  );
  assert.deepEqual(eligible.map((c) => c.pid), [13]);

  // Ambiguous children without Task Manager confirmation (and runner-up within 2x RSS) -> FAIL!
  const ambigRes = evaluateSoakRun(
    baseRun(60, makeSamples(60, () => 80), {
      rendererCandidates: [
        { pid: 4242, rssMiB: 130, startTime: "Fri Dec 25 10:00:00 2026" },
        { pid: 4243, rssMiB: 90, startTime: "Fri Dec 25 10:00:01 2026" },
      ],
      taskManagerConfirmed: false,
    }),
  );
  assert.equal(ambigRes.pass, false, "ambiguous renderer candidates without Task Manager confirmation must fail");
  assert(ambigRes.failures.some((f) => f.includes("ambiguous renderer candidates")));
  assert(ambigRes.failures.some((f) => f.includes("within 2x")));

  // With explicit Task Manager confirmation -> PASS!
  const confirmedRes = evaluateSoakRun(
    baseRun(60, makeSamples(60, () => 80), {
      rendererCandidates: [
        { pid: 4242, rssMiB: 130, startTime: "Fri Dec 25 10:00:00 2026" },
        { pid: 4243, rssMiB: 90, startTime: "Fri Dec 25 10:00:01 2026" },
      ],
      taskManagerConfirmed: true,
    }),
  );
  assert.equal(confirmedRes.pass, true);

  // Absent chart / load-only (no `ready`, or `chartInViewport: false`) -> FAIL!
  const loadOnly = [{ ts: BASE_TS - 2000, kind: "load", hidden: false, hash: "#/devices/5", chartId: null, chartInViewport: null }];
  assert.equal(evaluateSoakRun(baseRun(60, makeSamples(60, () => 80), { visibilityEvents: loadOnly })).pass, false);

  const absentChart = [
    { ts: BASE_TS - 2000, kind: "ready", hidden: false, hash: "#/devices/5", chartId: "chart-cpu", chartInViewport: false },
  ];
  const absentRes = evaluateSoakRun(baseRun(60, makeSamples(60, () => 80), { visibilityEvents: absentChart }));
  assert.equal(absentRes.pass, false, "absent/off-viewport chart must fail");
  assert(absentRes.failures.some((f) => f.includes("not confirmed in viewport")));
}

// 6. Astra R3 #2: Sampler-to-evaluator mapping truthfulness (pmsetChecked=false, missing rootNow, DevToolsActivePort)!
{
  const baseSamples = makeSamples(60, () => 80);
  const mappedNoPmset = buildEvaluationInput({
    diagnosticOnly: false,
    chromeRootProc: { pid: 4200, startTime: "Fri Dec 25 09:59:55 2026", command: ROOT_CMD },
    profileCheck: { clean: true, devToolsPortFilePresent: false, prefsClean: true, debuggingListenerDetected: false },
    launchFlags: ["--incognito", "--disable-extensions", "--no-first-run"],
    cdpDetected: false,
    pmsetSleep: { checked: false, sleepEvents: [] },
    monoWallDriftSleep: false,
    rendererCandidates: [{ pid: 4242, rssMiB: 130, startTime: "Fri Dec 25 10:00:00 2026" }],
    taskManagerConfirmed: false,
    samples: baseSamples,
    args: { minutes: 60, intervalSec: 30, overnight: false, overview: false, device: 5, buckets: 240, scrollTarget: "chart-cpu" },
    startTs: BASE_TS,
    endTs: BASE_TS + 60 * 60_000,
    forwarderEntries: makeForwarderTraffic(60),
    validityEvents: makeValidity(),
    expectedHash: "#/devices/5",
  });
  assert.equal(mappedNoPmset.sleepCheckPresent, false, "must propagate pmsetSleep.checked=false truthfully");
  const resNoPmset = evaluateSoakRun(mappedNoPmset);
  assert.equal(resNoPmset.pass, false);
  assert(resNoPmset.failures.some((f) => f.includes("pmset")));

  // Missing root observation mid-run (no fallback to initial root!) -> FAIL!
  const missingRootSamples = makeSamples(60, () => 80);
  missingRootSamples[25].chromeRootPid = null;
  missingRootSamples[25].chromeRootStartTime = null;
  missingRootSamples[25].chromeRootCommand = null;
  assert.equal(evaluateSoakRun(baseRun(60, missingRootSamples)).pass, false);

  // Disposable profile with DevToolsActivePort file -> verifyDisposableProfileClean returns clean=false & evaluator fails!
  // Also test missing lsof (unavailable) and dirty/missing per-sample prefsClean -> MUST FAIL!
  const tmpProfile = fs.mkdtempSync(path.join(os.tmpdir(), "penatia-prof-test-"));
  try {
    const cleanNow = verifyDisposableProfileClean(tmpProfile, process.pid);
    assert.equal(cleanNow.clean, true, `clean disposable profile should verify clean: ${JSON.stringify(cleanNow)}`);
    assert.equal(cleanNow.lsofChecked, true);
    assert.equal(cleanNow.prefsClean, true);

    // lsof unavailable (empty PATH) -> MUST NOT report clean=true, and fails evaluation!
    const noLsof = verifyDisposableProfileClean(tmpProfile, process.pid, { PATH: "/nonexistent-empty-bin" });
    assert.equal(noLsof.lsofChecked, false, "missing lsof must report lsofChecked=false");
    assert.equal(noLsof.clean, false, "missing lsof must never report clean=true");
    const mappedNoLsof = buildEvaluationInput({
      diagnosticOnly: false,
      chromeRootProc: { pid: 4200, startTime: "Fri Dec 25 09:59:55 2026", command: ROOT_CMD },
      profileCheck: noLsof,
      launchFlags: ["--incognito", "--disable-extensions", "--no-first-run"],
      cdpDetected: false,
      pmsetSleep: { checked: true, sleepEvents: [] },
      monoWallDriftSleep: false,
      rendererCandidates: [{ pid: 4242, rssMiB: 130, startTime: "Fri Dec 25 10:00:00 2026" }],
      taskManagerConfirmed: false,
      samples: makeSamples(60, () => 80),
      args: { minutes: 60, intervalSec: 30, overnight: false, overview: false, device: 5, buckets: 240, scrollTarget: "chart-cpu" },
      startTs: BASE_TS,
      endTs: BASE_TS + 60 * 60_000,
      forwarderEntries: makeForwarderTraffic(60),
      validityEvents: makeValidity(),
      expectedHash: "#/devices/5",
    });
    assert.equal(mappedNoLsof.chromeSettingsVerified, false);
    assert.equal(evaluateSoakRun(mappedNoLsof).pass, false, "missing lsof profileCheck must fail evaluation");

    // Per-sample lsof unavailable -> FAIL!
    const midNoLsof = makeSamples(60, () => 80);
    midNoLsof[20].lsofChecked = false;
    const resMidNoLsof = evaluateSoakRun(baseRun(60, midNoLsof));
    assert.equal(resMidNoLsof.pass, false, "per-sample lsofChecked=false must fail evaluation");
    assert(resMidNoLsof.failures.some((f) => f.includes("lsof")));

    // Dirty Default/Preferences -> verifyDisposableProfileClean returns prefsClean=false, clean=false!
    fs.mkdirSync(path.join(tmpProfile, "Default"), { recursive: true });
    fs.writeFileSync(
      path.join(tmpProfile, "Default", "Preferences"),
      JSON.stringify({ devtools: { auto_open_devtools_for_tabs: true } }),
    );
    const dirtyPrefs = verifyDisposableProfileClean(tmpProfile, process.pid);
    assert.equal(dirtyPrefs.prefsClean, false);
    assert.equal(dirtyPrefs.clean, false);

    // Dirty or missing per-sample prefsClean -> FAIL!
    const midDirtyPrefs = makeSamples(60, () => 80);
    midDirtyPrefs[15].prefsClean = false;
    const resMidDirtyPrefs = evaluateSoakRun(baseRun(60, midDirtyPrefs));
    assert.equal(resMidDirtyPrefs.pass, false, "per-sample prefsClean=false must fail evaluation");
    assert(resMidDirtyPrefs.failures.some((f) => f.includes("preferences")));

    const midMissingPrefs = makeSamples(60, () => 80);
    delete midMissingPrefs[15].prefsClean;
    const resMidMissingPrefs = evaluateSoakRun(baseRun(60, midMissingPrefs));
    assert.equal(resMidMissingPrefs.pass, false, "omitted per-sample prefsClean must fail evaluation");
    assert(resMidMissingPrefs.failures.some((f) => f.includes("preferences")));

    fs.rmSync(path.join(tmpProfile, "Default"), { recursive: true, force: true });
    fs.writeFileSync(path.join(tmpProfile, "DevToolsActivePort"), "9222\n/devtools/browser/test\n");
    const dirty = verifyDisposableProfileClean(tmpProfile, process.pid);
    assert.equal(dirty.clean, false);
    assert.equal(dirty.devToolsPortFilePresent, true);
    const midDevTools = makeSamples(60, () => 80);
    midDevTools[30].devToolsPortFilePresent = true;
    assert.equal(evaluateSoakRun(baseRun(60, midDevTools)).pass, false);
  } finally {
    fs.rmSync(tmpProfile, { recursive: true, force: true });
  }
}

// 7. Astra R3 #3: Distinct 30-second slot coverage!
//    (a) 41 samples spaced 90 s WITH intervalSec: 90 passed -> MUST FAIL!
{
  const sparse90 = makeSamples(60, () => 80, { stepSec: 90 });
  assert.equal(sparse90.length, 41);
  const res = evaluateSoakRun(baseRun(60, sparse90, { intervalSec: 90 }));
  assert.equal(res.pass, false, "41 samples with intervalSec=90 must fail");
  assert(res.failures.some((f) => f.includes("acceptance cadence must be 30s")));
  assert(res.failures.some((f) => f.includes("distinct 30s slot coverage")));
}
//    (b) 121 readings clustered into 61 slots (2 readings per 60s slot) -> MUST FAIL!
{
  const clustered = [];
  for (let slot = 0; slot <= 120; slot += 2) {
    const baseSec = slot * 30;
    clustered.push({
      ts: new Date(BASE_TS + baseSec * 1000).toISOString(),
      elapsedSec: baseSec,
      rendererPid: 4242,
      rendererStartTime: "Fri Dec 25 10:00:00 2026",
      rendererCommand: RENDERER_CMD,
      chromeRootPid: 4200,
      chromeRootStartTime: "Fri Dec 25 09:59:55 2026",
      chromeRootCommand: ROOT_CMD,
      devToolsPortFilePresent: false,
      prefsClean: true,
      lsofChecked: true,
      debuggingListenerDetected: false,
      physFootprintMiB: 80,
      tag14MiB: 22,
      tag14Regions: 700,
      tag16MiB: 55,
    });
    if (slot < 120) {
      clustered.push({
        ts: new Date(BASE_TS + (baseSec + 1) * 1000).toISOString(),
        elapsedSec: baseSec + 1,
        rendererPid: 4242,
        rendererStartTime: "Fri Dec 25 10:00:00 2026",
        rendererCommand: RENDERER_CMD,
        chromeRootPid: 4200,
        chromeRootStartTime: "Fri Dec 25 09:59:55 2026",
        chromeRootCommand: ROOT_CMD,
        devToolsPortFilePresent: false,
        prefsClean: true,
        lsofChecked: true,
        debuggingListenerDetected: false,
        physFootprintMiB: 80,
        tag14MiB: 22,
        tag14Regions: 700,
        tag16MiB: 55,
      });
    }
  }
  assert.equal(clustered.length, 121);
  const res = evaluateSoakRun(baseRun(60, clustered));
  assert.equal(res.pass, false, "121 readings clustered into 61 slots must fail distinct 30s slot coverage");
  assert.equal(res.metrics.distinctValidSlots, 61);
  assert(res.failures.some((f) => f.includes("distinct 30s slot coverage")));
}

// 8. 7 consecutive null footprints (240s valid gap) & overnight 480m +270 MiB jump with overnight: false -> FAIL!
{
  const gapped = makeSamples(60, () => 80);
  for (let i = 20; i < 27; i++) gapped[i].physFootprintMiB = null;
  assert.equal(evaluateSoakRun(baseRun(60, gapped)).pass, false);

  const ov480 = makeSamples(480, (sec) => (sec < 600 ? 70 : 340));
  assert.equal(evaluateSoakRun(baseRun(480, ov480, { overnight: false })).pass, false);
  assert.equal(evaluateSoakRun(baseRun(180, makeSamples(180, () => 80), { overnight: true })).pass, false);
}

// 9. Astra R3 #5 (Security): real owner credential MUST NOT appear in bootstrap, child env, non-allowlisted upstream, or logs!
await (async () => {
  const DUMMY_REAL_SECRET = "penatia_real_owner_secret_9f8e7d6c5b4a";
  const cleanEnv = buildSanitizedChildEnv(
    { PATH: "/usr/bin", PENATIA_OWNER_TOKEN: DUMMY_REAL_SECRET, CUSTOM_TOK: DUMMY_REAL_SECRET, SAFE: "ok" },
    { secretEnvName: "CUSTOM_TOK", secretValue: DUMMY_REAL_SECRET },
  );
  assert.equal(cleanEnv.PENATIA_OWNER_TOKEN, undefined);
  assert.equal(cleanEnv.CUSTOM_TOK, undefined);
  assert.equal(cleanEnv.SAFE, "ok");
  assert(!JSON.stringify(cleanEnv).includes(DUMMY_REAL_SECRET), "sanitized child env must not contain real bearer");

  const seenUpstream = [];
  const mockUpstream = http.createServer((req, res) => {
    seenUpstream.push({ path: req.url, auth: req.headers.authorization || null });
    res.writeHead(200, { "Content-Type": "application/json" });
    res.end(JSON.stringify({ ok: true }));
  });
  await new Promise((r) => mockUpstream.listen(0, "127.0.0.1", r));
  const upPort = mockUpstream.address().port;

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "penatia-sec-test-"));
  const fwdLog = path.join(tmpDir, "forwarder.jsonl");
  const valLog = path.join(tmpDir, "validity.jsonl");
  const fwd = await startGetOnlyForwarder(`http://127.0.0.1:${upPort}`, fwdLog, valLog, {
    realOwnerToken: DUMMY_REAL_SECRET,
    bootstrapConfig: { hash: "#/devices/5", rangeStorageKey: "penatia.range.5", rangeKey: "24h" },
    expectedHash: "#/devices/5",
    scrollTarget: "chart-cpu",
  });
  try {
    // 1. Bootstrap returns opaque token, NEVER the real owner bearer!
    const bootRes = await fetch(`http://127.0.0.1:${fwd.port}/__soak_bootstrap`);
    assert.equal(bootRes.status, 200);
    const bootText = await bootRes.text();
    assert(!bootText.includes(DUMMY_REAL_SECRET), "bootstrap response must never contain real owner bearer");
    const boot = JSON.parse(bootText);
    assert(boot.token.startsWith("soak-"), "bootstrap must issue opaque soak session token");
    assert.notEqual(boot.token, DUMMY_REAL_SECRET);
    // Second bootstrap fetch is 404 (one-time).
    assert.equal((await fetch(`http://127.0.0.1:${fwd.port}/__soak_bootstrap`)).status, 404);

    // 2. Allowlisted GET /api/v1/devices with opaque token swaps to real owner bearer upstream.
    await fetch(`http://127.0.0.1:${fwd.port}/api/v1/devices`, {
      headers: { Authorization: `Bearer ${boot.token}` },
    });
    assert.equal(seenUpstream.at(-1).path, "/api/v1/devices");
    assert.equal(seenUpstream.at(-1).auth, `Bearer ${DUMMY_REAL_SECRET}`);

    // 3. Non-allowlisted GET /api/v1/locations with opaque token MUST NOT receive real owner bearer!
    await fetch(`http://127.0.0.1:${fwd.port}/api/v1/locations`, {
      headers: { Authorization: `Bearer ${boot.token}` },
    });
    assert.equal(seenUpstream.at(-1).path, "/api/v1/locations");
    assert.equal(seenUpstream.at(-1).auth, null, "non-allowlisted path must not receive real owner bearer");

    // 4. Four-GPU telemetry stream (12 GPU capabilities) is classified as isGpuStream, NOT isMainStream,
    //    so GPU polls never mask missing main-stream polls!
    const fourGpuCaps = [1, 2, 3, 4].flatMap((i) => {
      const id = String(i).padStart(12, "0");
      return [
        `x.host.gpu-${id}-utilization`,
        `x.host.gpu-${id}-vram-used`,
        `x.host.gpu-${id}-temperature`,
      ];
    });
    await fetch(
      `http://127.0.0.1:${fwd.port}/api/v1/devices/5/telemetry?capabilities=${encodeURIComponent(fourGpuCaps.join(","))}&from=0&to=86400000&buckets=240&format=compact-v1`,
      { headers: { Authorization: `Bearer ${boot.token}` } },
    );
    const gpuEntry = fwd.entries.at(-1);
    assert.equal(gpuEntry.capCount, 12);
    assert.equal(gpuEntry.isGpuStream, true, "GPU telemetry must be classified as isGpuStream");
    assert.equal(gpuEntry.isMainStream, false, "GPU telemetry must not be misclassified as isMainStream");

    // 5. Logs contain ZERO occurrences of real owner bearer!
    const fwdLogText = fs.existsSync(fwdLog) ? fs.readFileSync(fwdLog, "utf8") : "";
    const valLogText = fs.existsSync(valLog) ? fs.readFileSync(valLog, "utf8") : "";
    assert(!fwdLogText.includes(DUMMY_REAL_SECRET), "forwarder log leaked real bearer");
    assert(!valLogText.includes(DUMMY_REAL_SECRET), "validity log leaked real bearer");
  } finally {
    fwd.server.close();
    mockUpstream.close();
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
  console.log("soak credential isolation & 4-GPU stream classification: PASS");
})();

// 9. End-to-end 4-GPU fixture upstream wired through startGetOnlyForwarder:
//    verifies gzipped compact-v1 12-series GPU payloads, stream classification, and byte/request gates.
await (async () => {
  const distDir = path.resolve(path.dirname(new URL(import.meta.url).pathname), "../dist");
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "penatia-4gpu-fixture-"));
  const fixture = await startFourGpuFixtureServer(distDir, 5);
  const fwd = await startGetOnlyForwarder(
    fixture.url,
    path.join(tmpDir, "forwarder.jsonl"),
    path.join(tmpDir, "validity.jsonl"),
    {
      realOwnerToken: "fixture-4gpu-token",
      bootstrapConfig: { hash: "#/devices/5", rangeStorageKey: "penatia.range.5", rangeKey: "1h" },
      expectedHash: "#/devices/5",
      scrollTarget: "chart-cpu",
    },
  );
  try {
    const boot = await (await fetch(`http://127.0.0.1:${fwd.port}/__soak_bootstrap`)).json();
    const devs = await (
      await fetch(`http://127.0.0.1:${fwd.port}/api/v1/devices`, {
        headers: { Authorization: `Bearer ${boot.token}` },
      })
    ).json();
    assert.equal(devs.devices.length, 1);
    const gpuCaps = devs.devices[0].endpoints[0].capabilities
      .map((c) => c.id)
      .filter((id) => id.endsWith("-utilization") || id.endsWith("-vram-used") || id.endsWith("-temperature"));
    assert.equal(gpuCaps.length, 12, "4-GPU fixture must expose 12 GPU history series");

    const now = Date.now();
    await fetch(
      `http://127.0.0.1:${fwd.port}/api/v1/devices/5/telemetry?capabilities=${encodeURIComponent(gpuCaps.join(","))}&from=${now - 3600_000}&to=${now}&buckets=120&format=compact-v1`,
      { headers: { Authorization: `Bearer ${boot.token}`, "Accept-Encoding": "gzip" } },
    );
    const fullEntry = fwd.entries.at(-1);
    assert.equal(fullEntry.status, 200);
    assert.equal(fullEntry.capCount, 12);
    assert.equal(fullEntry.isGpuStream, true);
    assert.equal(fullEntry.isMainStream, false);
    assert(fullEntry.wireBytes > 0 && fullEntry.wireBytes < 65536, `unexpected 12-series full size: ${fullEntry.wireBytes}`);

    // Also measure tail (2-bucket) size from the live 4-GPU fixture server through the forwarder.
    await fetch(
      `http://127.0.0.1:${fwd.port}/api/v1/devices/5/telemetry?capabilities=${encodeURIComponent(gpuCaps.join(","))}&from=${now - 60_000}&to=${now}&buckets=2&format=compact-v1`,
      { headers: { Authorization: `Bearer ${boot.token}` } },
    );
    const tailEntry = fwd.entries.at(-1);
    assert.equal(tailEntry.status, 200);
    assert.equal(tailEntry.capCount, 12);
    assert.equal(tailEntry.isGpuStream, true);
    assert(tailEntry.wireBytes > 0 && tailEntry.wireBytes < 8192, `unexpected 12-series tail size: ${tailEntry.wireBytes}`);

    // Evaluator unit check using measured wire/decoded bytes from the live 4-GPU fixture server.
    const fourGpuTraffic = makeForwarderTraffic(60);
    for (let i = 0; i < 60; i++) {
      const t = BASE_TS + i * 60_000;
      fourGpuTraffic.push({
        ...tailEntry,
        ts: t,
        from: t - 360_000 * 2,
        to: t,
        buckets: 2,
        bucketMs: 360_000,
      });
    }
    const res4Gpu = evaluateSoakRun(baseRun(60, makeSamples(60, () => 82), { forwarderEntries: fourGpuTraffic }));
    assert.equal(res4Gpu.pass, true, `4-GPU soak gate must pass: ${res4Gpu.failures.join("; ")}`);
  } finally {
    fwd.server.close();
    fixture.server.close();
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
})();

console.log("memory-soak-assert & harness unit tests: ALL CASES PASS");
