// Pure verification suite for Penatia #4:
// - compact-v1 & legacy decoding and strict validation (including required device identity)
// - backward clock reversal (even within one aligned bucket) & 15m 3-bucket jitter rule
// - production TelemetryWindowController unit tests (single-flight, hide-abort, superseded replies,
//   schema-change resetCount on tail AND same-key full / visibility return, 3-period stale recovery)
// - >=1,000 seeded ticks across all 4 ranges driving production TelemetryWindowController against
//   an independent absolute-time object oracle (no production midpointOf/decodeTelemetry on expected side)
// - fast pure 30-visible-minute byte estimate using real 20+14 IDs and gateway-precision floats
//   (mounted-UI browser byte measurement runs in web/test/dashboard.cjs)
//
// Run: node web/test/telemetry.test.mjs

import assert from "node:assert/strict";
import fs from "node:fs";
import {
  RESYNC_MS,
  TelemetryWindowController,
  alignToBucket,
  decodeTelemetry,
  mergeTelemetryTail,
  planTelemetryFetch,
  telemetrySchemaEquals,
} from "../src/telemetry.ts";

// Keep fast byte estimate strictly locked to the real 14 Conol series in web/src/conol.ts.
const conolSrc = fs.readFileSync(new URL("../src/conol.ts", import.meta.url), "utf8");
const CONOL_WORKING = "x.conol.working";
const CONOL_SERIES = [
  "x.conol.working",
  "x.conol.waiting",
  "x.conol.working-claude",
  "x.conol.working-codex",
  "x.conol.working-cursor",
  "x.conol.working-opencode",
  "x.conol.working-agy",
  "x.conol.working-other",
  "x.conol.env0-working",
  "x.conol.env0-waiting",
  "x.conol.env1-working",
  "x.conol.env1-waiting",
  "x.conol.env2-working",
  "x.conol.env2-waiting",
];
for (const id of ["x.conol.working", "x.conol.waiting", "x.conol.working-claude", "x.conol.working-codex", "x.conol.working-cursor", "x.conol.working-opencode", "x.conol.working-agy", "x.conol.working-other"]) {
  assert(conolSrc.includes(`"${id}"`), `web/src/conol.ts missing ${id}`);
}
assert(conolSrc.includes("`x.conol.env${slot}-${name}`"), "web/src/conol.ts env pattern changed");

const RANGES = [
  { key: "15m", buckets: 90, bucketMs: 10_000, allowThreeBucketTail: true },
  { key: "1h", buckets: 120, bucketMs: 30_000, allowThreeBucketTail: false },
  { key: "6h", buckets: 180, bucketMs: 120_000, allowThreeBucketTail: false },
  { key: "24h", buckets: 240, bucketMs: 360_000, allowThreeBucketTail: false },
];

// Deterministic xorshift64* PRNG (no external deps).
function makeRng(seed) {
  let state = BigInt(seed) & ((1n << 64n) - 1n);
  if (state === 0n) state = 1n;
  return () => {
    state ^= state >> 12n;
    state ^= (state << 25n) & ((1n << 64n) - 1n);
    state ^= state >> 27n;
    const out = (state * 0x2545f4914f6cdd1dn) & ((1n << 64n) - 1n);
    return Number(out >> 11n) / 9007199254740992;
  };
}

// Independent midpoint calculation (does NOT call production midpointOf).
function independentMidpoint(from, idx, bucketMs) {
  return from + Math.round((idx + 0.5) * bucketMs);
}

// Independent raw-sample oracle matching PostgreSQL width_bucket + gateway midpoint rule.
class RawTelemetryOracle {
  constructor(device, seriesMeta) {
    this.device = device;
    this.seriesMeta = seriesMeta; // [{ endpoint, capability, unit, fidelity }]
    this.samples = new Map(); // key -> Array<{ ts, v }>
    for (const s of seriesMeta) this.samples.set(`${s.endpoint}:${s.capability}`, []);
  }

  addSample(endpoint, capability, ts, v) {
    const key = `${endpoint}:${capability}`;
    let list = this.samples.get(key);
    if (!list) {
      list = [];
      this.samples.set(key, list);
    }
    list.push({ ts, v });
  }

  clearRange(endpoint, capability, from, to) {
    const key = `${endpoint}:${capability}`;
    const list = this.samples.get(key);
    if (!list) return;
    this.samples.set(
      key,
      list.filter((s) => s.ts < from || s.ts >= to),
    );
  }

  // Independent expected object-point Telemetry (never calls decodeTelemetry or midpointOf).
  expectedObjectWindow(from, to, buckets) {
    const bucketMs = (to - from) / buckets;
    const series = this.seriesMeta.map((meta) => {
      const key = `${meta.endpoint}:${meta.capability}`;
      const list = this.samples.get(key) || [];
      const acc = new Map();
      for (const s of list) {
        if (s.ts < from || s.ts >= to) continue;
        const idx = Math.min(buckets - 1, Math.max(0, Math.floor((s.ts - from) / bucketMs)));
        const cur = acc.get(idx);
        if (!cur) acc.set(idx, { sum: s.v, min: s.v, max: s.v, n: 1 });
        else {
          cur.sum += s.v;
          if (s.v < cur.min) cur.min = s.v;
          if (s.v > cur.max) cur.max = s.v;
          cur.n += 1;
        }
      }
      const indices = [...acc.keys()].sort((a, b) => a - b);
      const points = indices.map((idx) => {
        const b = acc.get(idx);
        return {
          t: independentMidpoint(from, idx, bucketMs),
          v: b.sum / b.n,
          min: b.min,
          max: b.max,
          n: b.n,
        };
      });
      const out = {
        endpoint: meta.endpoint,
        capability: meta.capability,
        unit: meta.unit,
        points,
      };
      if (meta.fidelity !== undefined) out.fidelity = meta.fidelity;
      return out;
    });
    return { device: this.device, from, to, bucket_ms: bucketMs, series };
  }

  wireResponse(from, to, buckets, format = "compact-v1") {
    const obj = this.expectedObjectWindow(from, to, buckets);
    if (format !== "compact-v1") return obj;
    return {
      format: "compact-v1",
      device: obj.device,
      from: obj.from,
      to: obj.to,
      bucket_ms: obj.bucket_ms,
      series: obj.series.map((s) => ({
        ...s,
        points: s.points.map((p) => [
          Math.round((p.t - obj.from) / obj.bucket_ms - 0.5),
          p.v,
          p.min,
          p.max,
          p.n,
        ]),
      })),
    };
  }
}

// Deterministic virtual clock + timer scheduler for driving production TelemetryWindowController.
class FakeClock {
  constructor(startMs) {
    this.nowMs = startMs;
    this.nextId = 1;
    this.timers = new Map(); // id -> { at, interval, fn }
  }
  now = () => this.nowMs;
  setTimeoutFn = (fn, ms) => {
    const id = this.nextId++;
    this.timers.set(id, { at: this.nowMs + Math.max(0, ms), interval: null, fn });
    return id;
  };
  clearTimeoutFn = (id) => {
    this.timers.delete(id);
  };
  setIntervalFn = (fn, ms) => {
    const id = this.nextId++;
    this.timers.set(id, { at: this.nowMs + ms, interval: ms, fn });
    return id;
  };
  clearIntervalFn = (id) => {
    this.timers.delete(id);
  };
  async flushMicrotasks() {
    for (let i = 0; i < 8; i++) await Promise.resolve();
  }
  async advance(ms) {
    const target = this.nowMs + ms;
    while (true) {
      let earliestId = null;
      let earliestAt = Infinity;
      for (const [id, t] of this.timers) {
        if (t.at <= target && t.at < earliestAt) {
          earliestAt = t.at;
          earliestId = id;
        }
      }
      if (earliestId === null) break;
      const entry = this.timers.get(earliestId);
      if (!entry) continue;
      this.nowMs = entry.at;
      if (entry.interval !== null) {
        entry.at += entry.interval;
      } else {
        this.timers.delete(earliestId);
      }
      entry.fn();
      await this.flushMicrotasks();
    }
    this.nowMs = target;
    await this.flushMicrotasks();
  }
}

function testDecodeAndValidation() {
  const from = 1_700_000_000_000;
  const to = from + 60_000;
  const bucketMs = 10_000;
  const compact = {
    format: "compact-v1",
    device: 5,
    from,
    to,
    bucket_ms: bucketMs,
    series: [
      { endpoint: 1, capability: "x.host.cpu-percent", unit: "%", fidelity: "reported", points: [[2, 0, 0, 0, 2], [5, 42.5, 40.1, 45.9, 3]] },
      { endpoint: 2, capability: "x.host.cpu-percent", unit: "%", fidelity: "assumed", points: [] },
    ],
  };
  const legacy = {
    device: 5,
    from,
    to,
    bucket_ms: bucketMs,
    series: [
      {
        endpoint: 1,
        capability: "x.host.cpu-percent",
        unit: "%",
        fidelity: "reported",
        points: [
          { t: from + 25_000, v: 0, min: 0, max: 0, n: 2 },
          { t: from + 55_000, v: 42.5, min: 40.1, max: 45.9, n: 3 },
        ],
      },
      { endpoint: 2, capability: "x.host.cpu-percent", unit: "%", fidelity: "assumed", points: [] },
    ],
  };
  const expected = { device: 5, from, to, buckets: 6, bucketMs };
  const decC = decodeTelemetry(compact, expected);
  const decL = decodeTelemetry(legacy, expected);
  assert.deepEqual(decC, decL, "compact-v1 and legacy must decode identically");

  // Missing or wrong device ID MUST be rejected in BOTH compact-v1 and legacy formats!
  const compactNoDevice = { ...compact };
  delete compactNoDevice.device;
  const legacyNoDevice = { ...legacy };
  delete legacyNoDevice.device;

  const badCases = [
    ["unknown format", { ...compact, format: "compact-v2" }],
    ["compact wrong device", { ...compact, device: 99 }],
    ["legacy wrong device", { ...legacy, device: 99 }],
    ["compact missing device", compactNoDevice],
    ["legacy missing device", legacyNoDevice],
    ["bounds mismatch", { ...compact, from: from + 1 }],
    ["duplicate key", { ...compact, series: [compact.series[0], compact.series[0]] }],
    ["idx >= buckets", { ...compact, series: [{ ...compact.series[0], points: [[6, 1, 1, 1, 1]] }] }],
    ["duplicate idx", { ...compact, series: [{ ...compact.series[0], points: [[2, 1, 1, 1, 1], [2, 1, 1, 1, 1]] }] }],
    ["NaN value", { ...compact, series: [{ ...compact.series[0], points: [[2, NaN, 1, 1, 1]] }] }],
    ["n=0", { ...compact, series: [{ ...compact.series[0], points: [[2, 1, 1, 1, 0]] }] }],
    ["non-int n", { ...compact, series: [{ ...compact.series[0], points: [[2, 1, 1, 1, 1.5]] }] }],
    ["min > max", { ...compact, series: [{ ...compact.series[0], points: [[2, 1, 5, 2, 1]] }] }],
    ["legacy off-grid", { ...legacy, series: [{ ...legacy.series[0], points: [{ t: from + 24_999, v: 1, min: 1, max: 1, n: 1 }] }] }],
  ];
  for (const [label, bad] of badCases) {
    assert.throws(() => decodeTelemetry(bad, expected), `expected rejection for ${label}`);
  }
  console.log("decode & validation tests (including missing/wrong device in both formats): PASS");
}

function testClockReversalAndJitter() {
  const cfg15 = RANGES[0];
  const cfg1h = RANGES[1];
  const t0 = 1_800_000_000_000;
  const base15 = {
    device: 5,
    from: t0 - 90 * 10_000,
    to: t0,
    bucket_ms: 10_000,
    series: [{ endpoint: 1, capability: "x.host.cpu-percent", unit: "%", points: [] }],
  };
  const machine15 = {
    base: base15,
    lastFullDispatchAt: t0 - 10_000,
    lastDispatchAt: t0 - 10_000,
    lastFailed: false,
    forceFull: false,
  };
  // 2-bucket jump (T = t0 + 20_000) on 15m -> 3-bucket tail!
  const plan2 = planTelemetryFetch(machine15, cfg15, t0 + 10_500);
  assert.equal(plan2.kind, "tail");
  assert.equal(plan2.buckets, 3);
  assert.equal(plan2.from, t0 - 10_000);
  assert.equal(plan2.to, t0 + 20_000);

  // 3-bucket jump (T = t0 + 30_000) on 15m -> full!
  const plan3 = planTelemetryFetch(machine15, cfg15, t0 + 20_500);
  assert.equal(plan3.kind, "full");
  assert.equal(plan3.buckets, 90);

  // Same 2-bucket jump on 1h -> full (NOT 3-bucket tail)!
  const base1h = { ...base15, from: t0 - 120 * 30_000, to: t0, bucket_ms: 30_000 };
  const machine1h = {
    base: base1h,
    lastFullDispatchAt: t0 - 10_000,
    lastDispatchAt: t0 - 10_000,
    lastFailed: false,
    forceFull: false,
  };
  const plan1h2 = planTelemetryFetch(machine1h, cfg1h, t0 + 31_000);
  assert.equal(plan1h2.kind, "full");
  assert.equal(plan1h2.buckets, 120);

  // Backward clock move WITHIN ONE ALIGNED BUCKET (3,599,800 ms after 3,599,900 ms with B=30,000) -> MUST force full!
  const revBase = {
    device: 5,
    from: 3_600_000 - 120 * 30_000,
    to: 3_600_000,
    bucket_ms: 30_000,
    series: [{ endpoint: 1, capability: "x.host.cpu-percent", unit: "%", points: [] }],
  };
  const revMachine = {
    base: revBase,
    lastFullDispatchAt: 3_570_000,
    lastDispatchAt: 3_599_900,
    lastFailed: false,
    forceFull: false,
  };
  assert.equal(alignToBucket(3_599_900, 30_000), 3_600_000);
  assert.equal(alignToBucket(3_599_800, 30_000), 3_600_000);
  const revPlan = planTelemetryFetch(revMachine, cfg1h, 3_599_800);
  assert.equal(revPlan.kind, "full", "backward clock move within same bucket must force full");
  assert.equal(revPlan.buckets, 120);

  console.log("clock reversal (intra-bucket) & 15m 3-bucket jitter tests: PASS");
}

async function testControllerHookBehavior() {
  const makeTel = (plan, seriesList) => ({
    device: 5,
    from: plan.from,
    to: plan.to,
    bucket_ms: plan.bucketMs,
    series: seriesList.map(([endpoint, capability, unit, fidelity, val]) => ({
      endpoint,
      capability,
      unit,
      fidelity,
      points: [
        {
          t: independentMidpoint(plan.from, plan.buckets - 1, plan.bucketMs),
          v: val,
          min: val,
          max: val,
          n: 2,
        },
      ],
    })),
  });

  // 1. Stale recovery: nonzero-latency initial success (t=0 -> resolves t=500), followed by a 35s delayed tail.
  //    At t=30_500 (3 * 10s after lastSuccessAt=500): marks stale, aborts/invalidates overdue tail,
  //    keeps old cutoff (loadedAt=500, dispatchAt=0), forces ONE recovery full, late tail cannot clear stale!
  {
    const clock = new FakeClock(1_800_000_000_000);
    let hidden = false;
    const calls = [];
    const pending = [];
    const snapshots = [];

    const ctrl = new TelemetryWindowController({
      deviceId: 5,
      buckets: 120,
      bucketMs: 30_000,
      everyMs: 10_000,
      now: clock.now,
      isHidden: () => hidden,
      setIntervalFn: clock.setIntervalFn,
      clearIntervalFn: clock.clearIntervalFn,
      setTimeoutFn: clock.setTimeoutFn,
      clearTimeoutFn: clock.clearTimeoutFn,
      fetchTelemetry: (plan, signal) => {
        const idx = calls.length;
        calls.push({ idx, kind: plan.kind, dispatchAt: plan.dispatchAt, signal });
        return new Promise((resolve, reject) => {
          pending.push({ idx, plan, signal, resolve, reject });
        });
      },
      onChange: (snap) => snapshots.push({ at: clock.nowMs, ...snap }),
    });

    ctrl.start();
    await clock.flushMicrotasks();
    assert.equal(calls.length, 1);
    assert.equal(calls[0].kind, "full");

    // Nonzero-latency initial success at t = +500ms.
    await clock.advance(500);
    const req0 = pending.shift();
    req0.resolve(makeTel(req0.plan, [[1, "x.host.cpu-percent", "%", "reported", 22]]));
    await clock.flushMicrotasks();
    assert.equal(ctrl.getSnapshot().failed, false);
    assert.equal(ctrl.getSnapshot().loadedAt, 1_800_000_000_500);
    assert.equal(ctrl.getSnapshot().dispatchAt, 1_800_000_000_000);

    // At t = +10_000ms: tail dispatched, stalls for 35s!
    await clock.advance(9_500);
    assert.equal(calls.length, 2);
    assert.equal(calls[1].kind, "tail");
    const overdueTail = pending.shift();

    // Advance to t = +30_499ms (1ms before 3 visible periods since lastSuccessAt=500): NOT stale yet, single-flight!
    await clock.advance(20_499);
    assert.equal(ctrl.getSnapshot().failed, false, "must not mark stale 1ms before 3*everyMs");
    assert.equal(calls.length, 2, "single-flight must not dispatch a second tail while stalled");
    assert.equal(overdueTail.signal.aborted, false);

    // Advance 1ms to t = +30_500ms: EXACTLY 3 visible periods since lastSuccessAt!
    await clock.advance(1);
    assert.equal(ctrl.getSnapshot().failed, true, "must mark stale at 3 visible periods since success");
    assert.equal(ctrl.getSnapshot().loadedAt, 1_800_000_000_500, "must keep old loadedAt cutoff");
    assert.equal(ctrl.getSnapshot().dispatchAt, 1_800_000_000_000, "must keep old dispatchAt cutoff");
    assert.equal(overdueTail.signal.aborted, true, "overdue tail must be aborted");
    assert.equal(calls.length, 3, "must immediately force one recovery full");
    assert.equal(calls[2].kind, "full", "recovery call must be full");
    const recoveryFull = pending.shift();

    // Simulate the overdue tail STILL resolving late (ignoring AbortSignal) at t = +45_000ms:
    // MUST NOT clear stale warning or overwrite old cutoff!
    await clock.advance(14_500);
    overdueTail.resolve(makeTel(overdueTail.plan, [[1, "x.host.cpu-percent", "%", "reported", 99]]));
    await clock.flushMicrotasks();
    assert.equal(ctrl.getSnapshot().failed, true, "late overdue tail must not clear stale warning");
    assert.equal(ctrl.getSnapshot().loadedAt, 1_800_000_000_500, "late overdue tail must not alter cutoff");
    assert.equal(ctrl.getSnapshot().data.series[0].points[0].v, 22, "late overdue tail must not overwrite data");

    // Now resolve the recovery full with unchanged schema -> clears stale, updates cutoff, keeps resetCount=0 (pin preserved!).
    recoveryFull.resolve(makeTel(recoveryFull.plan, [[1, "x.host.cpu-percent", "%", "reported", 33]]));
    await clock.flushMicrotasks();
    assert.equal(ctrl.getSnapshot().failed, false);
    assert.equal(ctrl.getSnapshot().loadedAt, 1_800_000_045_000);
    assert.equal(ctrl.getSnapshot().dispatchAt, 1_800_000_030_500);
    assert.equal(ctrl.getSnapshot().resetCount, 0, "unchanged schema recovery must preserve pin");

    // 2. Same-key full dropping a series on visibility return -> MUST increment resetCount!
    hidden = true;
    ctrl.onVisibilityChange();
    await clock.advance(60_000);
    assert.equal(calls.length, 3, "zero dispatches while hidden");
    hidden = false;
    ctrl.onVisibilityChange();
    await clock.flushMicrotasks();
    assert.equal(calls.length, 4);
    assert.equal(calls[3].kind, "full");
    const visFull = pending.shift();
    // Change unit from "%" to "pct" (schema change on same-key full!)
    visFull.resolve(makeTel(visFull.plan, [[1, "x.host.cpu-percent", "pct", "reported", 44]]));
    await clock.flushMicrotasks();
    assert.equal(ctrl.getSnapshot().resetCount, 1, "unit change on visibility-return full must increment resetCount");

    // Drop the series completely on a subsequent full -> resetCount increments again!
    await clock.advance(RESYNC_MS);
    const dropFull = pending.pop();
    assert.equal(dropFull.plan.kind, "full");
    dropFull.resolve({ device: 5, from: dropFull.plan.from, to: dropFull.plan.to, bucket_ms: dropFull.plan.bucketMs, series: [] });
    await clock.flushMicrotasks();
    assert.equal(ctrl.getSnapshot().resetCount, 2, "dropped series on scheduled full must increment resetCount");

    // 3. Hide-abort + access-loss (403) clears data and invokes onAccessLoss.
    let accessLost = null;
    const ctrl2 = new TelemetryWindowController({
      deviceId: 5,
      buckets: 120,
      bucketMs: 30_000,
      everyMs: 10_000,
      now: clock.now,
      isHidden: () => hidden,
      setIntervalFn: clock.setIntervalFn,
      clearIntervalFn: clock.clearIntervalFn,
      setTimeoutFn: clock.setTimeoutFn,
      clearTimeoutFn: clock.clearTimeoutFn,
      accessLossStatus: (e) => (e && typeof e === "object" && "status" in e ? e.status : null),
      fetchTelemetry: async () => {
        throw { status: 403 };
      },
      onChange: () => {},
      onAccessLoss: (st) => {
        accessLost = st;
      },
    });
    ctrl2.start();
    await clock.flushMicrotasks();
    assert.equal(accessLost, 403);
    assert.equal(ctrl2.getSnapshot().data, undefined);
    assert.equal(ctrl2.getSnapshot().resetCount, 1);

    ctrl.dispose();
    ctrl2.dispose();
  }

  // Verify telemetrySchemaEquals checks endpoint, capability, unit, fidelity (and ignores order/points).
  const baseA = {
    device: 5,
    from: 0,
    to: 60_000,
    bucket_ms: 10_000,
    series: [
      { endpoint: 1, capability: "x.host.cpu-percent", unit: "%", fidelity: "reported", points: [] },
      { endpoint: 2, capability: "x.host.memory-used", unit: "B", fidelity: "reported", points: [] },
    ],
  };
  assert.equal(telemetrySchemaEquals(baseA, { ...baseA, series: [baseA.series[1], baseA.series[0]] }), true);
  assert.equal(telemetrySchemaEquals(baseA, { ...baseA, series: [baseA.series[0]] }), false);
  assert.equal(
    telemetrySchemaEquals(baseA, {
      ...baseA,
      series: [{ ...baseA.series[0], endpoint: 9 }, baseA.series[1]],
    }),
    false,
  );
  assert.equal(
    telemetrySchemaEquals(baseA, {
      ...baseA,
      series: [{ ...baseA.series[0], unit: "pct" }, baseA.series[1]],
    }),
    false,
  );
  assert.equal(
    telemetrySchemaEquals(baseA, {
      ...baseA,
      series: [{ ...baseA.series[0], fidelity: "assumed" }, baseA.series[1]],
    }),
    false,
  );

  console.log("TelemetryWindowController unit tests (stale recovery, hide-abort, schema reset, access loss): PASS");
}

async function testSeededEquivalenceOracle() {
  const seed = 0x50454e4154494104n;
  const rng = makeRng(seed);
  let totalTicks = 0;
  let totalFullChecks = 0;
  let totalTailChecks = 0;
  let totalTailIntervalChecks = 0;
  let totalSupersededInjected = 0;

  for (const cfg of RANGES) {
    const meta = [
      { endpoint: 1, capability: "x.host.cpu-percent", unit: "%", fidelity: "reported" },
      { endpoint: 2, capability: "x.host.network-rx", unit: "B/s", fidelity: "reported" },
      { endpoint: 2, capability: "x.host.network-tx", unit: "B/s", fidelity: "reported" },
      { endpoint: 3, capability: "x.host.agents", unit: null, fidelity: "reported" },
    ];
    const oracle = new RawTelemetryOracle(5, meta);
    const clock = new FakeClock(1_800_000_000_000);
    let hidden = false;

    for (let ts = clock.nowMs - cfg.buckets * cfg.bucketMs; ts < clock.nowMs; ts += Math.max(5_000, cfg.bucketMs / 2)) {
      oracle.addSample(1, "x.host.cpu-percent", ts, rng() < 0.15 ? 0 : 10 + rng() * 80);
      oracle.addSample(2, "x.host.network-rx", ts, rng() * 2e6);
      if (rng() < 0.7) oracle.addSample(2, "x.host.network-tx", ts, rng() * 5e5);
      oracle.addSample(3, "x.host.agents", ts, Math.floor(rng() * 5));
    }

    let nextFetchMode = "ok"; // "ok" | "error" | "superseded"
    let wireToggle = 0;
    let lastDispatchedPlan = null;
    let lastDecodedReply = null;
    let pendingSuperseded = null;

    const ctrl = new TelemetryWindowController({
      deviceId: 5,
      buckets: cfg.buckets,
      bucketMs: cfg.bucketMs,
      everyMs: 10_000,
      allowThreeBucketTail: cfg.allowThreeBucketTail,
      now: clock.now,
      isHidden: () => hidden,
      setIntervalFn: () => 0, // driven explicitly via ctrl.dispatch("tick") on exact simulated timestamps
      clearIntervalFn: () => {},
      setTimeoutFn: () => 0,
      clearTimeoutFn: () => {},
      fetchTelemetry: (plan, _signal, expected) => {
        lastDispatchedPlan = plan;
        if (nextFetchMode === "error") {
          nextFetchMode = "ok";
          return Promise.reject(new Error("transient 503"));
        }
        const fmt = wireToggle++ % 2 === 0 ? "compact-v1" : "legacy";
        const wire = oracle.wireResponse(plan.from, plan.to, plan.buckets, fmt);
        const decoded = decodeTelemetry(wire, expected);
        lastDecodedReply = decoded;
        if (nextFetchMode === "superseded") {
          nextFetchMode = "ok";
          return new Promise((resolve) => {
            pendingSuperseded = { resolve, value: decoded };
          });
        }
        return Promise.resolve(decoded);
      },
      onChange: () => {},
    });

    // Track ONLY the exact older-correction midpoints (key = `${endpoint}:${cap}@${t}`)
    // that are permitted to lag until the next full resync.
    const trackedOlderCorrections = new Set();
    let prevPublished = null;
    let frozenPinSnapshot = null;
    let frozenPinSnapshotClone = null;

    const ticksForRange = 300; // 4 * 300 = 1,200 ticks
    for (let tick = 0; tick < ticksForRange; tick++) {
      totalTicks++;
      const r = rng();

      if (tick === 0) {
        await ctrl.dispatch("mount");
      } else {
        // Advance clock with jitter, backward moves (including intra-bucket!), visibility hide/return, or superseded injection.
        if (r < 0.04) {
          hidden = true;
          ctrl.onVisibilityChange();
          clock.nowMs += 40_000 + Math.floor(rng() * 120_000);
          hidden = false;
          ctrl.onVisibilityChange();
          await clock.flushMicrotasks();
        } else {
          if (r < 0.06) {
            // Backward clock move within one bucket!
            clock.nowMs -= Math.min(500, Math.floor(cfg.bucketMs / 4));
          } else if (r < 0.08) {
            // Larger backward clock jump.
            clock.nowMs -= cfg.bucketMs + 500;
          } else if (cfg.allowThreeBucketTail && r < 0.14) {
            clock.nowMs += 2 * cfg.bucketMs + 100;
          } else {
            clock.nowMs += 9_500 + Math.floor(rng() * 1_500);
          }

          // Generate live samples, genuine zeroes, occasional gap deletions, and tracked older corrections.
          const sampleTs = clock.nowMs - Math.floor(rng() * 3_000);
          if (rng() < 0.85) {
            oracle.addSample(1, "x.host.cpu-percent", sampleTs, rng() < 0.2 ? 0 : 5 + rng() * 90);
          }
          if (rng() < 0.8) {
            oracle.addSample(2, "x.host.network-rx", sampleTs, rng() * 1e6);
            oracle.addSample(2, "x.host.network-rx", sampleTs + 500, rng() * 1e6);
          }
          if (rng() < 0.14) {
            // Gap deletion in the tail span (omitted midpoints + sometimes empty tail array).
            const T = alignToBucket(clock.nowMs, cfg.bucketMs);
            oracle.clearRange(2, "x.host.network-tx", T - 2 * cfg.bucketMs, T);
          } else {
            oracle.addSample(2, "x.host.network-tx", sampleTs, rng() * 3e5);
          }
          if (rng() < 0.08) {
            // Older correction strictly outside the tail; track its exact bucket timestamp.
            const T = alignToBucket(clock.nowMs, cfg.bucketMs);
            const F = T - cfg.buckets * cfg.bucketMs;
            const oldOffsetBuckets = 4 + Math.floor(rng() * 5);
            const oldTs = T - oldOffsetBuckets * cfg.bucketMs + Math.floor(cfg.bucketMs / 2);
            if (oldTs >= F && oldTs < T - 3 * cfg.bucketMs) {
              oracle.addSample(3, "x.host.agents", oldTs, 2);
              const idx = Math.floor((oldTs - F) / cfg.bucketMs);
              const mid = independentMidpoint(F, idx, cfg.bucketMs);
              trackedOlderCorrections.add(`3:x.host.agents@${mid}`);
            }
          }

          // Inject a superseded reply (stall -> hide/abort -> visible recovery -> resolve stale reply late!).
          if (r >= 0.94 && prevPublished) {
            nextFetchMode = "superseded";
            void ctrl.dispatch("tick");
            await clock.flushMicrotasks();
            assert(pendingSuperseded !== null, "expected pending superseded request");
            const stale = pendingSuperseded;
            pendingSuperseded = null;
            // Hide aborts it, return triggers a fresh full, then stale resolves late!
            hidden = true;
            ctrl.onVisibilityChange();
            clock.nowMs += 5_000;
            hidden = false;
            ctrl.onVisibilityChange();
            await clock.flushMicrotasks();
            const afterRecovery = structuredClone(ctrl.getSnapshot().data);
            stale.resolve(stale.value);
            await clock.flushMicrotasks();
            assert.deepEqual(ctrl.getSnapshot().data, afterRecovery, "superseded reply must be ignored");
            totalSupersededInjected++;
          } else if (rng() < 0.07 && prevPublished) {
            nextFetchMode = "error";
            await ctrl.dispatch("tick");
            assert.equal(ctrl.getSnapshot().failed, true);
            assert.deepEqual(ctrl.getSnapshot().data, prevPublished, "transient error must retain last published data");
            continue;
          } else {
            await ctrl.dispatch("tick");
          }
        }
      }

      const snap = ctrl.getSnapshot();
      assert.equal(snap.failed, false);
      const published = snap.data;
      assert(published, `missing published data at ${cfg.key} tick ${tick}`);
      const plan = lastDispatchedPlan;
      assert(plan);

      const expectedFull = oracle.expectedObjectWindow(plan.windowFrom, plan.windowTo, cfg.buckets);

      if (plan.kind === "full") {
        // FULL RESYNC: MUST match independent expectedObjectWindow 100% identically!
        assert.deepEqual(published, expectedFull, `full resync oracle mismatch at ${cfg.key} tick ${tick}`);
        trackedOlderCorrections.clear();
        totalFullChecks++;
      } else {
        totalTailChecks++;
        totalTailIntervalChecks++;
        assert.equal(published.from, plan.windowFrom);
        assert.equal(published.to, plan.windowTo);
        assert.equal(published.bucket_ms, cfg.bucketMs);
        assert.equal(published.device, 5);
        assert.equal(published.series.length, expectedFull.series.length);

        const cutoff = plan.from;
        for (let sIdx = 0; sIdx < published.series.length; sIdx++) {
          const ps = published.series[sIdx];
          const es = expectedFull.series[sIdx];
          const prevS = prevPublished.series[sIdx];
          assert.equal(ps.endpoint, es.endpoint);
          assert.equal(ps.capability, es.capability);
          assert.equal(ps.unit, es.unit);
          assert.equal(ps.fidelity, es.fidelity);
          assert(ps.points.length <= cfg.buckets);

          // 1. EVERY tail interval [cutoff, plan.windowTo) MUST match the independent oracle EXACTLY
          //    (including omitted midpoints and empty point arrays!), EVEN when older corrections exist!
          const pubTail = ps.points.filter((p) => p.t >= cutoff);
          const expTail = es.points.filter((p) => p.t >= cutoff);
          assert.deepEqual(
            pubTail,
            expTail,
            `tail interval mismatch at ${cfg.key} tick ${tick} series ${ps.capability}`,
          );

          // 2. Retained prefix [plan.windowFrom, cutoff) MUST equal the prior published prefix verbatim!
          const pubPrefix = ps.points.filter((p) => p.t < cutoff);
          const prevPrefix = prevS.points.filter((p) => p.t >= plan.windowFrom && p.t < cutoff);
          assert.deepEqual(
            pubPrefix,
            prevPrefix,
            `retained prefix diverged from previous publication at ${cfg.key} tick ${tick} series ${ps.capability}`,
          );

          // 3. Any difference between retained prefix and independent oracle MUST belong ONLY to trackedOlderCorrections!
          const expPrefix = es.points.filter((p) => p.t < cutoff);
          const pubByT = new Map(pubPrefix.map((p) => [p.t, p]));
          const expByT = new Map(expPrefix.map((p) => [p.t, p]));
          const allTs = new Set([...pubByT.keys(), ...expByT.keys()]);
          for (const t of allTs) {
            const a = pubByT.get(t);
            const b = expByT.get(t);
            const same =
              a && b && a.t === b.t && a.v === b.v && a.min === b.min && a.max === b.max && a.n === b.n;
            if (!same) {
              const tag = `${ps.endpoint}:${ps.capability}@${t}`;
              assert(
                trackedOlderCorrections.has(tag),
                `untracked prefix divergence ${tag} at ${cfg.key} tick ${tick}: pub=${JSON.stringify(a)} exp=${JSON.stringify(b)}`,
              );
            }
          }
        }
      }

      // Freeze an ENTIRE pinned snapshot (all series points + metadata) and verify immutability!
      if (!frozenPinSnapshot && published.series[0].points.length > 0) {
        const pinnedT = published.series[0].points[0].t;
        const pts = {};
        for (const s of published.series) {
          pts[`${s.endpoint}:${s.capability}`] = s.points.find((p) => p.t === pinnedT) ?? null;
        }
        frozenPinSnapshot = { t: pinnedT, bucketMs: published.bucket_ms, partialThrough: null, points: pts };
        frozenPinSnapshotClone = structuredClone(frozenPinSnapshot);
      } else if (frozenPinSnapshot) {
        assert.deepEqual(frozenPinSnapshot, frozenPinSnapshotClone, "merge/resync mutated frozen pin object!");
      }

      prevPublished = published;
    }

    ctrl.dispose();
  }

  assert(totalTicks >= 1000, `expected >= 1000 ticks, got ${totalTicks}`);
  assert(totalTailIntervalChecks >= 800, `expected >= 800 compared tail intervals, got ${totalTailIntervalChecks}`);
  assert(totalSupersededInjected >= 20, `expected >= 20 superseded replies tested, got ${totalSupersededInjected}`);
  console.log(
    `seeded production-controller equivalence oracle: PASS (seed=${seed.toString(16)}, ticks=${totalTicks}, fulls=${totalFullChecks}, comparedTails=${totalTailIntervalChecks}, superseded=${totalSupersededInjected})`,
  );
}

// Fast pure byte-budget estimate using the REAL 20+14 capability IDs from web/src/conol.ts
// and unrounded gateway-precision floats (authoritative mounted-UI measurement runs in dashboard.cjs).
function testThirtyMinuteByteEstimateFastCheck() {
  const HOST_20 = [
    [1, "x.host.cpu-percent", "%"],
    [1, "x.host.load-1", null],
    [1, "x.host.load-5", null],
    [1, "x.host.load-15", null],
    [2, "x.host.memory-used", "B"],
    [2, "x.host.swap-used", "B"],
    [3, "x.host.network-rx", "B/s"],
    [3, "x.host.network-tx", "B/s"],
    [3, "x.host.disk-read", "B/s"],
    [3, "x.host.disk-write", "B/s"],
    [4, "x.host.disk-free", "B"],
    [5, "x.host.agents", null],
    [5, "x.host.agents-claude", null],
    [5, "x.host.agents-codex", null],
    [5, "x.host.agents-gemini", null],
    [5, "x.host.agents-aider", null],
    [5, "x.host.agents-cursor", null],
    [5, "x.host.agents-copilot", null],
    [5, "x.host.agents-opencode", null],
    [5, "x.host.agents-windsurf", null],
  ];
  assert.equal(CONOL_SERIES.length, 14, "CONOL_SERIES must have 14 real series");
  const CONOL_14 = CONOL_SERIES.map((id) => [5, id, null]);
  const MINI_4 = [
    [1, "x.host.cpu-percent", "%"],
    [2, "x.host.memory-percent", "%"],
    [5, "x.host.agents", null],
    [5, CONOL_WORKING, null],
  ];
  const CPU_1 = [[1, "x.host.cpu-percent", "%"]];

  function makePayload(device, from, to, buckets, specs, populatedConol, format) {
    const bucketMs = (to - from) / buckets;
    const series = specs.map(([endpoint, capability, unit], sIdx) => {
      const isConol = capability.startsWith("x.conol.");
      const isCount = isConol || capability.startsWith("x.host.agents");
      const isBytes = capability.includes("memory-used") || capability.includes("swap-used") || capability.includes("disk-free");
      const points = [];
      if (!isConol || populatedConol) {
        for (let i = 0; i < buckets; i++) {
          let s1, s2, s3;
          if (isCount) {
            const b = (i + sIdx) % 4;
            s1 = b;
            s2 = b + ((i + sIdx) % 2);
            s3 = b + ((i + sIdx) % 3 === 0 ? 1 : 0);
          } else if (isBytes) {
            const b = 18_660_120_000 + i * 4096 + sIdx * 1024;
            s1 = b;
            s2 = b + 8192;
            s3 = b + 16384;
          } else if (capability.includes("network") || capability.includes("disk-")) {
            const b = 1_360_120 + ((i + sIdx) % 17) * 1234.5;
            s1 = b - 312.5;
            s2 = b + 17.25;
            s3 = b + 418.75;
          } else {
            const b = 37.2 + ((i + sIdx) % 19) * 0.4;
            s1 = Math.round((b - 1.3) * 10) / 10;
            s2 = Math.round((b + 0.2) * 10) / 10;
            s3 = Math.round((b + 1.7) * 10) / 10;
          }
          // Full unrounded IEEE-754 double average as returned by PostgreSQL avg().
          const v = (s1 + s2 + s3) / 3;
          const min = Math.min(s1, s2, s3);
          const max = Math.max(s1, s2, s3);
          const n = capability.includes("cpu") ? 2 : 3;
          if (format === "compact-v1") {
            points.push([i, v, min, max, n]);
          } else {
            points.push({ t: independentMidpoint(from, i, bucketMs), v, min, max, n });
          }
        }
      }
      return { endpoint, capability, unit, fidelity: "reported", points };
    });
    const env = { device, from, to, bucket_ms: bucketMs, series };
    if (format === "compact-v1") env.format = "compact-v1";
    return env;
  }

  const byteLen = (obj) => Buffer.byteLength(JSON.stringify(obj), "utf8");
  const startNow = 1_800_000_000_000;
  const BUDGET_30M = 4_500_000;

  console.log("\nFast pure 30-min byte estimate (real 20+14 IDs, full IEEE-754 gateway precision):");
  for (const populatedConol of [true, false]) {
    const mainSpecs = [...HOST_20, ...CONOL_14];
    for (const cfg of RANGES) {
      const mainMachine = { base: null, lastFullDispatchAt: null, lastDispatchAt: null, lastFailed: false, forceFull: true };
      const miniMachine = { base: null, lastFullDispatchAt: null, lastDispatchAt: null, lastFailed: false, forceFull: true };
      const miniCfg = { buckets: 60, bucketMs: 60_000, allowThreeBucketTail: false };
      const counts = { mainFull: 0, mainTail: 0, miniFull: 0, miniTail: 0, cpu5: 0, cpu7: 0 };
      let totalBytes = 0;

      for (let sec = 0; sec < 1800; sec += 10) {
        const now = startNow + sec * 1000;
        const mp = planTelemetryFetch(mainMachine, cfg, now);
        const mWire = makePayload(5, mp.from, mp.to, mp.buckets, mainSpecs, populatedConol, "compact-v1");
        const mDec = decodeTelemetry(mWire, { device: 5, from: mp.from, to: mp.to, buckets: mp.buckets, bucketMs: mp.bucketMs });
        totalBytes += byteLen(mWire);
        if (mp.kind === "full") {
          counts.mainFull++;
          mainMachine.base = mDec;
          mainMachine.lastFullDispatchAt = mp.dispatchAt;
          mainMachine.lastDispatchAt = mp.dispatchAt;
          mainMachine.forceFull = false;
        } else {
          counts.mainTail++;
          const merged = mergeTelemetryTail(mainMachine.base, mDec, mp);
          assert.equal(merged.ok, true);
          mainMachine.base = merged.data;
          mainMachine.lastDispatchAt = mp.dispatchAt;
        }

        if (sec % 30 === 0) {
          const tp = planTelemetryFetch(miniMachine, miniCfg, now);
          const tWire = makePayload(5, tp.from, tp.to, tp.buckets, MINI_4, populatedConol, "compact-v1");
          const tDec = decodeTelemetry(tWire, { device: 5, from: tp.from, to: tp.to, buckets: tp.buckets, bucketMs: tp.bucketMs });
          totalBytes += byteLen(tWire);
          if (tp.kind === "full") {
            counts.miniFull++;
            miniMachine.base = tDec;
            miniMachine.lastFullDispatchAt = tp.dispatchAt;
            miniMachine.lastDispatchAt = tp.dispatchAt;
            miniMachine.forceFull = false;
          } else {
            counts.miniTail++;
            const merged = mergeTelemetryTail(miniMachine.base, tDec, tp);
            assert.equal(merged.ok, true);
            miniMachine.base = merged.data;
            miniMachine.lastDispatchAt = tp.dispatchAt;
          }
        }

        totalBytes += byteLen(makePayload(5, now - 300_000, now, 30, CPU_1, populatedConol, "compact-v1"));
        totalBytes += byteLen(makePayload(7, now - 300_000, now, 30, CPU_1, populatedConol, "compact-v1"));
        counts.cpu5++;
        counts.cpu7++;
      }

      assert.deepEqual(counts, { mainFull: 6, mainTail: 174, miniFull: 6, miniTail: 54, cpu5: 180, cpu7: 180 });
      console.log(`  estimate ${cfg.key.padEnd(3)} (conol=${populatedConol ? "pop " : "none"}): ${totalBytes.toLocaleString()} B (${Math.round(totalBytes / 30).toLocaleString()} B/min)`);
      assert(totalBytes <= BUDGET_30M, `Budget exceeded on ${cfg.key}: ${totalBytes}`);
    }
  }
  console.log("fast pure byte estimate: PASS");
}

await (async () => {
  testDecodeAndValidation();
  testClockReversalAndJitter();
  await testControllerHookBehavior();
  await testSeededEquivalenceOracle();
  testThirtyMinuteByteEstimateFastCheck();
})();
