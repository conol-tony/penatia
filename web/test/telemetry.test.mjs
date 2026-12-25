// Pure verification suite for Penatia #4:
// - compact-v1 & legacy decoding and strict validation
// - 15m two-bucket jitter -> 3-bucket tail rule
// - >=1,000 seeded ticks across all 4 ranges vs fresh full-window oracle
// - deterministic 30-visible-minute whole-page telemetry byte-budget gate (<= 4,500,000 B / 150,000 B/min)
//
// Run: node web/test/telemetry.test.mjs

import assert from "node:assert/strict";
import {
  RESYNC_MS,
  alignToBucket,
  decodeTelemetry,
  mergeTelemetryTail,
  midpointOf,
  planTelemetryFetch,
} from "../src/telemetry.ts";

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

  query(from, to, buckets, format = "compact-v1") {
    const bucketMs = (to - from) / buckets;
    const series = this.seriesMeta.map((meta) => {
      const key = `${meta.endpoint}:${meta.capability}`;
      const list = this.samples.get(key) || [];
      const acc = new Map(); // idx -> { sum, min, max, n }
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
        const avg = b.sum / b.n;
        if (format === "compact-v1") {
          return [idx, avg, b.min, b.max, b.n];
        }
        return { t: midpointOf(from, idx, bucketMs), v: avg, min: b.min, max: b.max, n: b.n };
      });
      return {
        endpoint: meta.endpoint,
        capability: meta.capability,
        unit: meta.unit,
        fidelity: meta.fidelity,
        points,
      };
    });
    const env = { device: this.device, from, to, bucket_ms: bucketMs, series };
    if (format === "compact-v1") env.format = "compact-v1";
    return env;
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

  // Reject malformed inputs.
  const badCases = [
    { ...compact, format: "compact-v2" },
    { ...compact, device: 99 },
    { ...compact, from: from + 1 },
    { ...compact, series: [compact.series[0], compact.series[0]] }, // duplicate key
    { ...compact, series: [{ ...compact.series[0], points: [[6, 1, 1, 1, 1]] }] }, // idx >= buckets
    { ...compact, series: [{ ...compact.series[0], points: [[2, 1, 1, 1, 1], [2, 1, 1, 1, 1]] }] }, // duplicate idx
    { ...compact, series: [{ ...compact.series[0], points: [[2, NaN, 1, 1, 1]] }] },
    { ...compact, series: [{ ...compact.series[0], points: [[2, 1, 1, 1, 0]] }] }, // n=0
    { ...compact, series: [{ ...compact.series[0], points: [[2, 1, 1, 1, 1.5]] }] }, // non-int n
    { ...compact, series: [{ ...compact.series[0], points: [[2, 1, 5, 2, 1]] }] }, // min > max
    { ...legacy, series: [{ ...legacy.series[0], points: [{ t: from + 24_999, v: 1, min: 1, max: 1, n: 1 }] }] }, // off-grid
  ];
  for (const [i, bad] of badCases.entries()) {
    assert.throws(() => decodeTelemetry(bad, expected), `expected rejection for bad case ${i}`);
  }
  console.log("decode & validation tests: PASS");
}

function testFifteenMinThreeBucketTail() {
  const cfg15 = RANGES[0];
  const cfg1h = RANGES[1];
  const t0 = 1_800_000_000_000; // exact multiple of 360_000
  const base15 = {
    device: 5,
    from: t0 - 90 * 10_000,
    to: t0,
    bucket_ms: 10_000,
    series: [{ endpoint: 1, capability: "x.host.cpu-percent", unit: "%", points: [] }],
  };
  const machine15 = { base: base15, lastFullDispatchAt: t0 - 10_000, lastFailed: false, forceFull: false };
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
  const machine1h = { base: base1h, lastFullDispatchAt: t0 - 10_000, lastFailed: false, forceFull: false };
  const plan1h2 = planTelemetryFetch(machine1h, cfg1h, t0 + 31_000);
  assert.equal(plan1h2.kind, "full");
  assert.equal(plan1h2.buckets, 120);
  console.log("15m 2-bucket jitter -> 3-bucket tail test: PASS");
}

function testSeededEquivalenceOracle() {
  const seed = 0x50454e4154494104n;
  const rng = makeRng(seed);
  let totalTicks = 0;
  let totalResyncChecks = 0;
  let totalTailChecks = 0;

  for (const cfg of RANGES) {
    const meta = [
      { endpoint: 1, capability: "x.host.cpu-percent", unit: "%", fidelity: "reported" },
      { endpoint: 2, capability: "x.host.network-rx", unit: "B/s", fidelity: "reported" },
      { endpoint: 2, capability: "x.host.network-tx", unit: "B/s", fidelity: "reported" },
      { endpoint: 3, capability: "x.host.agents", unit: null, fidelity: "reported" },
    ];
    const oracle = new RawTelemetryOracle(5, meta);
    let now = 1_800_000_000_000;

    // Seed initial historical samples across the window.
    for (let ts = now - cfg.buckets * cfg.bucketMs; ts < now; ts += Math.max(5_000, cfg.bucketMs / 2)) {
      oracle.addSample(1, "x.host.cpu-percent", ts, rng() < 0.15 ? 0 : 10 + rng() * 80);
      oracle.addSample(2, "x.host.network-rx", ts, rng() * 2e6);
      if (rng() < 0.7) oracle.addSample(2, "x.host.network-tx", ts, rng() * 5e5);
      oracle.addSample(3, "x.host.agents", ts, Math.floor(rng() * 5));
    }

    const machine = { base: null, lastFullDispatchAt: null, lastFailed: false, forceFull: true };
    let published = null;
    let frozenPin = null;
    let frozenPinCopy = null;
    let hasUnreconciledLateData = false;
    const ticksForRange = 300; // 4 * 300 = 1,200 ticks >= 1,000

    for (let tick = 0; tick < ticksForRange; tick++) {
      totalTicks++;
      const r = rng();

      // Advance clock with occasional jitter, backward jump, or visibility pause.
      if (r < 0.04) {
        // Visibility hide & return (forces full).
        now += 40_000 + Math.floor(rng() * 120_000);
        machine.forceFull = true;
      } else if (r < 0.07) {
        // Clock moves backwards.
        now -= cfg.bucketMs + 500;
      } else if (cfg.allowThreeBucketTail && r < 0.14) {
        // Boundary jitter causing 2-bucket jump on 15m.
        now += 2 * cfg.bucketMs + 100;
      } else {
        now += 9_500 + Math.floor(rng() * 1_500);
      }

      // Generate live samples, genuine zeroes, occasional gap deletions, and late historical arrivals.
      const sampleTs = now - Math.floor(rng() * 3_000);
      if (rng() < 0.85) {
        oracle.addSample(1, "x.host.cpu-percent", sampleTs, rng() < 0.2 ? 0 : 5 + rng() * 90);
      }
      if (rng() < 0.8) {
        oracle.addSample(2, "x.host.network-rx", sampleTs, rng() * 1e6);
        oracle.addSample(2, "x.host.network-rx", sampleTs + 500, rng() * 1e6); // unequal count
      }
      if (rng() < 0.12) {
        // Gap replacing a previous reading in the open/previous bucket.
        const T = alignToBucket(now, cfg.bucketMs);
        oracle.clearRange(2, "x.host.network-tx", T - 2 * cfg.bucketMs, T);
      } else {
        oracle.addSample(2, "x.host.network-tx", sampleTs, rng() * 3e5);
      }
      if (rng() < 0.08) {
        // Late-arriving older sample (outside tail, will reconcile on next full resync).
        const oldTs = now - Math.floor((3 + rng() * 5) * cfg.bucketMs);
        oracle.addSample(3, "x.host.agents", oldTs, 2);
        hasUnreconciledLateData = true;
      }

      // Simulate transient fetch error.
      if (rng() < 0.07 && published) {
        machine.lastFailed = true;
        continue;
      }

      const plan = planTelemetryFetch(machine, cfg, now);
      const wireFmt = tick % 2 === 0 ? "compact-v1" : "legacy";
      const raw = oracle.query(plan.from, plan.to, plan.buckets, wireFmt);
      const decoded = decodeTelemetry(raw, {
        device: 5,
        from: plan.from,
        to: plan.to,
        buckets: plan.buckets,
        bucketMs: plan.bucketMs,
      });

      if (plan.kind === "full") {
        machine.base = decoded;
        machine.lastFullDispatchAt = plan.dispatchAt;
        machine.lastFailed = false;
        machine.forceFull = false;
        published = decoded;
        hasUnreconciledLateData = false;
        totalResyncChecks++;

        // Exact oracle equality at EVERY resync!
        const freshOracle = decodeTelemetry(
          oracle.query(plan.windowFrom, plan.windowTo, cfg.buckets, "compact-v1"),
          { device: 5, from: plan.windowFrom, to: plan.windowTo, buckets: cfg.buckets, bucketMs: cfg.bucketMs },
        );
        assert.deepEqual(published, freshOracle, `resync oracle mismatch at ${cfg.key} tick ${tick}`);
      } else {
        const merged = mergeTelemetryTail(machine.base, decoded, plan);
        assert.equal(merged.ok, true, `merge failed at ${cfg.key} tick ${tick}`);
        machine.base = merged.data;
        machine.lastFailed = false;
        published = merged.data;
        totalTailChecks++;

        // When no older late-arrival was injected, even tails must equal a fresh full oracle!
        if (!hasUnreconciledLateData) {
          const freshOracle = decodeTelemetry(
            oracle.query(plan.windowFrom, plan.windowTo, cfg.buckets, "compact-v1"),
            { device: 5, from: plan.windowFrom, to: plan.windowTo, buckets: cfg.buckets, bucketMs: cfg.bucketMs },
          );
          assert.deepEqual(published, freshOracle, `tail oracle mismatch at ${cfg.key} tick ${tick}`);
        }
      }

      // Bounded lengths invariant on every step.
      for (const s of published.series) {
        assert(s.points.length <= cfg.buckets, `unbounded series length ${s.points.length} > ${cfg.buckets}`);
      }

      // Verify frozen pin immutability across merges & resyncs.
      if (!frozenPin && published.series[0].points.length > 0) {
        frozenPin = published.series[0].points[0];
        frozenPinCopy = structuredClone(frozenPin);
      } else if (frozenPin) {
        assert.deepEqual(frozenPin, frozenPinCopy, "merge mutated a frozen pinned Point!");
      }
    }

    // Verify unexpected tail series/metadata change triggers series_changed.
    const nextPlan = planTelemetryFetch(machine, cfg, now + 10_000);
    if (nextPlan.kind === "tail") {
      const alteredTail = {
        ...decodeTelemetry(oracle.query(nextPlan.from, nextPlan.to, nextPlan.buckets, "compact-v1")),
      };
      alteredTail.series = alteredTail.series.slice(0, -1);
      const res = mergeTelemetryTail(machine.base, alteredTail, nextPlan);
      assert.deepEqual(res, { ok: false, reason: "series_changed" });
    }
  }

  assert(totalTicks >= 1000);
  console.log(
    `seeded equivalence oracle: PASS (seed=${seed.toString(16)}, ticks=${totalTicks}, resyncs=${totalResyncChecks}, tails=${totalTailChecks})`,
  );
}

function testThirtyMinuteByteBudget() {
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
  const CONOL_14 = [
    [6, "x.conol.sessions-working", null],
    [6, "x.conol.sessions-waiting", null],
    [6, "x.conol.sessions-idle", null],
    [6, "x.conol.slot0-working", null],
    [6, "x.conol.slot0-waiting", null],
    [6, "x.conol.slot0-idle", null],
    [6, "x.conol.slot1-working", null],
    [6, "x.conol.slot1-waiting", null],
    [6, "x.conol.slot1-idle", null],
    [6, "x.conol.slot2-working", null],
    [6, "x.conol.slot2-waiting", null],
    [6, "x.conol.slot2-idle", null],
    [6, "x.conol.agents-claude", null],
    [6, "x.conol.agents-codex", null],
  ];
  const MINI_4 = [
    [1, "x.host.cpu-percent", "%"],
    [2, "x.host.memory-percent", "%"],
    [5, "x.host.agents", null],
    [6, "x.conol.sessions-working", null],
  ];
  const CPU_1 = [[1, "x.host.cpu-percent", "%"]];
  const CLIMATE_3 = [
    [2, "0x0402/0x0000", "°C"],
    [2, "0x0405/0x0000", "%"],
    [2, "0x0403/0x0000", "hPa"],
  ];

  // Dense timestamped realistic float payloads matching live gateway precision.
  function makePayload(device, from, to, buckets, specs, populatedConol, format) {
    const bucketMs = (to - from) / buckets;
    const series = specs.map(([endpoint, capability, unit], sIdx) => {
      const isConol = capability.startsWith("x.conol.");
      const points = [];
      if (!isConol || populatedConol) {
        for (let i = 0; i < buckets; i++) {
          const base = capability.includes("memory") || capability.includes("disk-free")
            ? 18_660_123_456 + i * 1024 + sIdx * 17
            : capability.includes("network") || capability.includes("disk-")
              ? 1_360_123.45 + (i % 13) * 1234.56
              : capability.includes("agents") || isConol
                ? (i + sIdx) % 5
                : 37.18234 + ((i + sIdx) % 19) * 0.3712;
          const v = Number(base.toFixed(6));
          const min = Number((v * 0.92).toFixed(6));
          const max = Number((v * 1.08).toFixed(6));
          const n = capability.includes("cpu") ? 2 : 3;
          if (format === "compact-v1") {
            points.push([i, v, min, max, n]);
          } else {
            points.push({ t: midpointOf(from, i, bucketMs), v, min, max, n });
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
  const BUDGET_30M = 4_500_000; // 150,000 B/min across 30 visible minutes

  console.log("\n30-visible-minute whole-page telemetry traffic budget (limit <= 4,500,000 B = 150,000 B/min):");
  for (const populatedConol of [true, false]) {
    const mainSpecs = [...HOST_20, ...CONOL_14];
    for (const cfg of RANGES) {
      const mainMachine = { base: null, lastFullDispatchAt: null, lastFailed: false, forceFull: true };
      const miniMachine = { base: null, lastFullDispatchAt: null, lastFailed: false, forceFull: true };
      const miniCfg = { buckets: 60, bucketMs: 60_000, allowThreeBucketTail: false };

      const counts = { mainFull: 0, mainTail: 0, miniFull: 0, miniTail: 0, cpu5: 0, cpu7: 0 };
      const bytes = { mainFull: 0, mainTail: 0, miniFull: 0, miniTail: 0, cpu5: 0, cpu7: 0 };
      let legacyMainBytes = 0;

      // Simulate [0, 1800 s) on exact 10 s ticks (180 ticks total: t = 0, 10, ..., 1790 s).
      for (let sec = 0; sec < 1800; sec += 10) {
        const now = startNow + sec * 1000;

        // 1. Main chart stream (every 10 s)
        const mp = planTelemetryFetch(mainMachine, cfg, now);
        const mWire = makePayload(5, mp.from, mp.to, mp.buckets, mainSpecs, populatedConol, "compact-v1");
        const mDec = decodeTelemetry(mWire, { device: 5, from: mp.from, to: mp.to, buckets: mp.buckets, bucketMs: mp.bucketMs });
        const mBytes = byteLen(mWire);
        if (mp.kind === "full") {
          counts.mainFull++;
          bytes.mainFull += mBytes;
          mainMachine.base = mDec;
          mainMachine.lastFullDispatchAt = mp.dispatchAt;
          mainMachine.forceFull = false;
        } else {
          counts.mainTail++;
          bytes.mainTail += mBytes;
          const merged = mergeTelemetryTail(mainMachine.base, mDec, mp);
          assert.equal(merged.ok, true);
          mainMachine.base = merged.data;
        }
        // Baseline comparison: legacy full-window every 10 s
        const legT = alignToBucket(now, cfg.bucketMs);
        legacyMainBytes += byteLen(makePayload(5, legT - cfg.buckets * cfg.bucketMs, legT, cfg.buckets, mainSpecs, populatedConol, "legacy"));

        // 2. Host mini-trend stream (every 30 s)
        if (sec % 30 === 0) {
          const tp = planTelemetryFetch(miniMachine, miniCfg, now);
          const tWire = makePayload(5, tp.from, tp.to, tp.buckets, MINI_4, populatedConol, "compact-v1");
          const tDec = decodeTelemetry(tWire, { device: 5, from: tp.from, to: tp.to, buckets: tp.buckets, bucketMs: tp.bucketMs });
          const tBytes = byteLen(tWire);
          if (tp.kind === "full") {
            counts.miniFull++;
            bytes.miniFull += tBytes;
            miniMachine.base = tDec;
            miniMachine.lastFullDispatchAt = tp.dispatchAt;
            miniMachine.forceFull = false;
          } else {
            counts.miniTail++;
            bytes.miniTail += tBytes;
            const merged = mergeTelemetryTail(miniMachine.base, tDec, tp);
            assert.equal(merged.ok, true);
            miniMachine.base = merged.data;
          }
        }

        // 3. CPU health streams for both online hosts (every 10 s, rolling 300s / 30 buckets, compact-v1)
        const cpu5Wire = makePayload(5, now - 300_000, now, 30, CPU_1, populatedConol, "compact-v1");
        const cpu7Wire = makePayload(7, now - 300_000, now, 30, CPU_1, populatedConol, "compact-v1");
        counts.cpu5++;
        counts.cpu7++;
        bytes.cpu5 += byteLen(cpu5Wire);
        bytes.cpu7 += byteLen(cpu7Wire);
      }

      // Assert exact plan-specified request counts!
      assert.deepEqual(counts, { mainFull: 6, mainTail: 174, miniFull: 6, miniTail: 54, cpu5: 180, cpu7: 180 });
      const totalBytes = Object.values(bytes).reduce((a, b) => a + b, 0);
      const mainBytes = bytes.mainFull + bytes.mainTail;
      const perMin = totalBytes / 30;
      const reductionPct = ((1 - mainBytes / legacyMainBytes) * 100).toFixed(2);
      const wholePageReductionPct = ((1 - totalBytes / legacyMainBytes) * 100).toFixed(2);
      console.log(
        `  host ${cfg.key.padEnd(3)} (conol=${populatedConol ? "pop " : "none"}): total=${totalBytes.toLocaleString()} B (${Math.round(perMin).toLocaleString()} B/min) | main=${mainBytes.toLocaleString()} B vs legacy=${legacyMainBytes.toLocaleString()} B (-${reductionPct}% main, -${wholePageReductionPct}% whole-vs-legacy-main)`,
      );
      assert(
        totalBytes <= BUDGET_30M,
        `Budget exceeded on ${cfg.key} (conol=${populatedConol}): ${totalBytes} > ${BUDGET_30M}`,
      );
    }
  }

  // Climate detail (3 sensor series, 2 online hosts still polling CPU health).
  for (const cfg of RANGES) {
    const mainMachine = { base: null, lastFullDispatchAt: null, lastFailed: false, forceFull: true };
    let totalBytes = 0;
    let mainFull = 0;
    let mainTail = 0;
    for (let sec = 0; sec < 1800; sec += 10) {
      const now = startNow + sec * 1000;
      const mp = planTelemetryFetch(mainMachine, cfg, now);
      const mWire = makePayload(4, mp.from, mp.to, mp.buckets, CLIMATE_3, false, "compact-v1");
      const mDec = decodeTelemetry(mWire, { device: 4, from: mp.from, to: mp.to, buckets: mp.buckets, bucketMs: mp.bucketMs });
      totalBytes += byteLen(mWire);
      if (mp.kind === "full") {
        mainFull++;
        mainMachine.base = mDec;
        mainMachine.lastFullDispatchAt = mp.dispatchAt;
        mainMachine.forceFull = false;
      } else {
        mainTail++;
        const merged = mergeTelemetryTail(mainMachine.base, mDec, mp);
        assert.equal(merged.ok, true);
        mainMachine.base = merged.data;
      }
      totalBytes += byteLen(makePayload(5, now - 300_000, now, 30, CPU_1, false, "compact-v1"));
      totalBytes += byteLen(makePayload(7, now - 300_000, now, 30, CPU_1, false, "compact-v1"));
    }
    assert.deepEqual({ mainFull, mainTail }, { mainFull: 6, mainTail: 174 });
    console.log(
      `  climate ${cfg.key.padEnd(3)}: total=${totalBytes.toLocaleString()} B (${Math.round(totalBytes / 30).toLocaleString()} B/min)`,
    );
    assert(totalBytes <= BUDGET_30M, `Climate budget exceeded on ${cfg.key}: ${totalBytes}`);
  }
  console.log("30-visible-minute byte budget gate: ALL RANGES PASS");
}

testDecodeAndValidation();
testFifteenMinThreeBucketTail();
testSeededEquivalenceOracle();
testThirtyMinuteByteBudget();
