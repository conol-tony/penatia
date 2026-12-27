// Pure unit & property tests for Penatia #13 GPU monitoring model, alerts, and summary.
// Run: node --test test/gpu.test.mjs (from web/)

import assert from "node:assert/strict";
import { after, test } from "node:test";
import { createServer } from "vite";

const server = await createServer({
  configFile: false,
  optimizeDeps: { noDiscovery: true },
  server: { middlewareMode: true, hmr: false, watch: null },
});
after(() => server.close());

const {
  GPU_CAP,
  GPU_SCAN_ID,
  gpuHistoryIds,
  gpuLabel,
  gpuSignals,
  gpuSignature,
  gpuSummary,
  readGpus,
} = await server.ssrLoadModule("/src/gpu.ts");
const {
  CPU_BUCKET_MS,
  HOST,
  consumed,
  evaluateCpuWindow,
  evaluateHostHealth,
  signals,
} = await server.ssrLoadModule("/src/host.ts");

function cap(id, value, reported_at = 1000, overrides = {}) {
  return {
    id,
    label: id,
    type: typeof value === "string" ? "text" : "float",
    unit: null,
    min: null,
    max: null,
    readable: true,
    writable: false,
    reportable: true,
    nullable: true,
    can_set: false,
    fidelity: "reported",
    choices: [],
    value,
    reported_at,
    pending: false,
    ...overrides,
  };
}

function makeCaps(entries) {
  return new Map(entries.map((c) => [c.id, c]));
}

function gpuInfo(overrides = {}) {
  return JSON.stringify({
    v: 1,
    model: "NVIDIA GeForce RTX 4090",
    vendor: "nvidia",
    driver: "nvidia 560.35.03",
    kind: "discrete",
    mem: "dedicated",
    state: "ok",
    src: "nvidia-smi",
    vram_total: 24 * 1024 ** 3,
    power_limit: 450,
    clock_max: 2520,
    ...overrides,
  });
}

function fullGpuCaps(id = "000000000001", at = 1000, infoOverrides = {}, values = {}) {
  return [
    cap(`x.host.gpu-${id}-info`, gpuInfo(infoOverrides), at),
    cap(`x.host.gpu-${id}-utilization`, values.util ?? 47, at),
    cap(`x.host.gpu-${id}-awake`, values.awake ?? null, at),
    cap(`x.host.gpu-${id}-vram-used`, values.vramUsed ?? 5 * 1024 ** 3, at),
    cap(`x.host.gpu-${id}-shared-used`, values.sharedUsed ?? null, at),
    cap(`x.host.gpu-${id}-temperature`, values.temp ?? 64.5, at),
    cap(`x.host.gpu-${id}-power`, values.power ?? 182, at),
    cap(`x.host.gpu-${id}-clock`, values.clock ?? 2100, at),
  ];
}

test("parses_valid_info_and_rejects_malformed", () => {
  const caps = makeCaps([
    cap(GPU_SCAN_ID, JSON.stringify({ v: 1, n: 2, more: 0 }), 1000),
    ...fullGpuCaps("000000000001", 1000),
    cap("x.host.gpu-000000000002-info", "not json", 1000),
    cap("x.host.gpu-000000000003-info", JSON.stringify({ v: 2, model: "Bad", vendor: "amd", kind: "discrete", mem: "dedicated", state: "ok", src: "amdgpu" }), 1000),
  ]);
  const { scan, gpus } = readGpus(caps);
  assert.deepEqual(scan, { v: 1, n: 2, more: 0, reportedAt: 1000 });
  assert.equal(gpus.length, 1);
  assert.equal(gpus[0].id, "000000000001");
  assert.equal(gpus[0].model, "NVIDIA GeForce RTX 4090");
  assert.equal(gpus[0].utilization, 47);
  assert.equal(gpus[0].vramUsed, 5 * 1024 ** 3);
  assert.equal(gpus[0].vramTotal, 24 * 1024 ** 3);
  assert.ok(Math.abs(gpus[0].vramPercent - (5 / 24) * 100) < 0.01);
});

test("groups_require_the_scan_batch_timestamp", () => {
  const caps = makeCaps([
    cap(HOST.cpu, 15, 9999), // different CPU timestamp must NEVER disqualify GPU batch
    cap(GPU_SCAN_ID, JSON.stringify({ v: 1, n: 1, more: 0 }), 2000),
    ...fullGpuCaps("000000000001", 2000, {}, { util: 50, temp: 65 }),
    // Stale retired GPU from an earlier batch
    ...fullGpuCaps("000000000002", 1500),
    // Stale numeric value on live GPU (mismatched timestamp)
    cap("x.host.gpu-000000000001-power", 300, 1500),
  ]);
  const { gpus } = readGpus(caps);
  assert.equal(gpus.length, 1);
  assert.equal(gpus[0].id, "000000000001");
  assert.equal(gpus[0].utilization, 50);
  assert.equal(gpus[0].power, null, "numeric member with different timestamp must be ignored");
});

test("null_scan_hides_everything", () => {
  const caps = makeCaps([
    cap(GPU_SCAN_ID, null, 2000),
    ...fullGpuCaps("000000000001", 2000),
  ]);
  const res = readGpus(caps);
  assert.equal(res.scan, null);
  assert.deepEqual(res.gpus, []);
  assert.equal(gpuSummary(caps), null);
  assert.deepEqual(gpuSignals(caps), []);
});

test("empty_scan_reports_no_gpu", () => {
  const caps = makeCaps([cap(GPU_SCAN_ID, JSON.stringify({ v: 1, n: 0, more: 0 }), 2000)]);
  const res = readGpus(caps);
  assert.deepEqual(res.scan, { v: 1, n: 0, more: 0, reportedAt: 2000 });
  assert.deepEqual(res.gpus, []);
  assert.equal(gpuSummary(caps), null);
});

test("intel_shows_powered_up_not_utilization", () => {
  const caps = makeCaps([
    cap(GPU_SCAN_ID, JSON.stringify({ v: 1, n: 1, more: 0 }), 2000),
    cap(
      "x.host.gpu-8d21e6f04c7a-info",
      gpuInfo({
        model: "Intel UHD Graphics",
        vendor: "intel",
        driver: "i915",
        kind: "integrated",
        mem: "shared",
        state: "partial",
        src: "none",
        vram_total: undefined,
        power_limit: undefined,
        clock_max: 1400,
      }),
      2000,
    ),
    cap("x.host.gpu-8d21e6f04c7a-utilization", null, 2000),
    cap("x.host.gpu-8d21e6f04c7a-awake", 12, 2000),
    cap("x.host.gpu-8d21e6f04c7a-clock", 0, 2000),
  ]);
  const { gpus } = readGpus(caps);
  assert.equal(gpus.length, 1);
  assert.equal(gpus[0].loadKind, "awake");
  assert.equal(gpus[0].utilization, null);
  assert.equal(gpus[0].awake, 12);
  assert.equal(gpus[0].clock, 0);
  assert.equal(gpuSummary(caps), "GPU · powered up 12%");
  assert.deepEqual(gpuHistoryIds(gpus), ["x.host.gpu-8d21e6f04c7a-awake"]);
});

test("shared_memory_has_no_percentage", () => {
  const caps = makeCaps([
    cap(GPU_SCAN_ID, JSON.stringify({ v: 1, n: 1, more: 0 }), 2000),
    cap(
      "x.host.gpu-aabbccddeeff-info",
      gpuInfo({
        model: "Apple M5",
        vendor: "apple",
        driver: "AGXAcceleratorG17G",
        kind: "integrated",
        mem: "shared",
        state: "ok",
        src: "apple-agx",
        vram_total: undefined,
        power_limit: undefined,
        clock_max: undefined,
      }),
      2000,
    ),
    cap("x.host.gpu-aabbccddeeff-utilization", 47, 2000),
    cap("x.host.gpu-aabbccddeeff-shared-used", 2_021_539_840, 2000),
  ]);
  const { gpus } = readGpus(caps);
  assert.equal(gpus.length, 1);
  assert.equal(gpus[0].sharedUsed, 2_021_539_840);
  assert.equal(gpus[0].vramUsed, null);
  assert.equal(gpus[0].vramTotal, null);
  assert.equal(gpus[0].vramPercent, null);
  assert.equal(gpuSummary(caps), "GPU 47%");
});

test("temperature_thresholds_and_hysteresis", () => {
  const make = (temp) =>
    makeCaps([
      cap(GPU_SCAN_ID, JSON.stringify({ v: 1, n: 1, more: 0 }), 1000),
      ...fullGpuCaps("000000000001", 1000, {}, { temp }),
    ]);

  const key = "gpu-000000000001-temperature";
  // 89.9 -> ok
  assert.equal(gpuSignals(make(89.9))[0].level, "ok");
  // 90 -> warn
  assert.equal(gpuSignals(make(90))[0].level, "warn");
  // 88 with previous warn -> stays warn (clear is < 87)
  assert.equal(gpuSignals(make(88), { [key]: "warn" })[0].level, "warn");
  // 86.9 with previous warn -> ok
  assert.equal(gpuSignals(make(86.9), { [key]: "warn" })[0].level, "ok");
  // 100 -> crit
  assert.equal(gpuSignals(make(100), { [key]: "warn" })[0].level, "crit");
  // 97.5 with previous crit -> stays crit (clear is < 97)
  assert.equal(gpuSignals(make(97.5), { [key]: "crit" })[0].level, "crit");
  // 96.5 with previous crit -> steps down to warn
  assert.equal(gpuSignals(make(96.5), { [key]: "crit" })[0].level, "warn");
  // 86.5 with previous crit -> ok
  assert.equal(gpuSignals(make(86.5), { [key]: "crit" })[0].level, "ok");
});

test("utilization_and_vram_never_signal", () => {
  const caps = makeCaps([
    cap(GPU_SCAN_ID, JSON.stringify({ v: 1, n: 1, more: 0 }), 1000),
    ...fullGpuCaps("000000000001", 1000, {}, { util: 100, vramUsed: 24 * 1024 ** 3, temp: 70 }),
  ]);
  const list = gpuSignals(caps);
  assert.equal(list.length, 1);
  assert.equal(list[0].key, "gpu-000000000001-temperature");
  assert.equal(list[0].level, "ok");

  // Even when asleep/unavailable, produces zero signals.
  const asleepCaps = makeCaps([
    cap(GPU_SCAN_ID, JSON.stringify({ v: 1, n: 1, more: 0 }), 1000),
    cap("x.host.gpu-000000000001-info", gpuInfo({ state: "asleep" }), 1000),
    cap("x.host.gpu-000000000001-temperature", 105, 1000),
  ]);
  assert.deepEqual(gpuSignals(asleepCaps), []);
});

test("missing_data_does_not_block_healthy", () => {
  const caps = makeCaps([
    cap(HOST.cpu, 12, 1000),
    cap(HOST.memory, 30, 1000),
    cap(GPU_SCAN_ID, null, null),
  ]);
  const points = Array.from({ length: 30 }, (_, i) => ({
    t: 1_000_000 - (29 - i) * 10_000,
    v: 12,
    min: 10,
    max: 15,
    n: 2,
  }));
  const cpu = evaluateCpuWindow(points, 1_000_000 - 300_000, 1_000_000, CPU_BUCKET_MS, 1_000_000, 1_000_000);
  const { health } = evaluateHostHealth(caps, cpu, undefined, 1_000_000);
  assert.equal(health.canClaimHealthy, true);
  assert.equal(signals(caps, 12).some((s) => s.level !== "ok"), false);
});

test("gpu_ids_are_reserved_from_generic_panels", () => {
  const caps = makeCaps([
    cap(GPU_SCAN_ID, JSON.stringify({ v: 1, n: 1, more: 0 }), 2000),
    ...fullGpuCaps("000000000001", 2000),
    // Retired GPU from earlier batch must ALSO be reserved.
    ...fullGpuCaps("000000000002", 1000),
    cap("x.host.custom-extra", 1, 2000),
  ]);
  const used = consumed(caps);
  assert.equal(used.has(GPU_SCAN_ID), true);
  assert.equal(used.has("x.host.gpu-000000000001-utilization"), true);
  assert.equal(used.has("x.host.gpu-000000000002-info"), true);
  assert.equal(used.has("x.host.custom-extra"), false);
  assert.equal(gpuLabel(GPU_SCAN_ID), "GPU scan");
  assert.equal(gpuLabel("x.host.gpu-3f9c0a17b2e4-awake"), "GPU (3f9c0a) · Powered up");
});

test("duplicate_models_get_distinct_labels", () => {
  const caps = makeCaps([
    cap(GPU_SCAN_ID, JSON.stringify({ v: 1, n: 2, more: 0 }), 1000),
    ...fullGpuCaps("ab1200000001", 1000, { model: "NVIDIA GeForce RTX 4090" }),
    ...fullGpuCaps("ab3400000002", 1000, { model: "NVIDIA GeForce RTX 4090" }),
  ]);
  const { gpus } = readGpus(caps);
  assert.equal(gpus.length, 2);
  assert.equal(gpus[0].label, "NVIDIA GeForce RTX 4090 (ab1)");
  assert.equal(gpus[1].label, "NVIDIA GeForce RTX 4090 (ab3)");
  assert.notEqual(gpus[0].label, gpus[1].label);
});

test("overview_never_mixes_cards", () => {
  // Single card with dedicated VRAM -> includes VRAM from that card.
  const single = makeCaps([
    cap(GPU_SCAN_ID, JSON.stringify({ v: 1, n: 1, more: 0 }), 1000),
    ...fullGpuCaps("000000000001", 1000, {}, { util: 47, vramUsed: 5 * 1024 ** 3 }),
  ]);
  assert.equal(gpuSummary(single), "GPU 47% · 5.0 / 24\u00a0GiB");

  // Two cards (one busy iGPU without VRAM, one idle dGPU with VRAM) -> never appends dGPU VRAM.
  const dual = makeCaps([
    cap(GPU_SCAN_ID, JSON.stringify({ v: 1, n: 2, more: 0 }), 1000),
    ...fullGpuCaps("000000000001", 1000, { kind: "integrated", mem: "shared", vram_total: undefined }, { util: 78, vramUsed: null }),
    ...fullGpuCaps("000000000002", 1000, {}, { util: 10, vramUsed: 8 * 1024 ** 3 }),
  ]);
  assert.equal(gpuSummary(dual), "2 GPUs · busiest 78%");
});

test("capability_name_grammar_matches_shared_cases", () => {
  for (const ok of [
    "x.host.gpu-scan",
    "x.host.gpu-3f9c0a17b2e4-info",
    "x.host.gpu-3f9c0a17b2e4-utilization",
    "x.host.gpu-3f9c0a17b2e4-awake",
    "x.host.gpu-3f9c0a17b2e4-vram-used",
    "x.host.gpu-3f9c0a17b2e4-shared-used",
    "x.host.gpu-3f9c0a17b2e4-temperature",
    "x.host.gpu-3f9c0a17b2e4-power",
    "x.host.gpu-3f9c0a17b2e4-clock",
  ]) {
    assert.equal(GPU_CAP.test(ok), true, ok);
  }
  for (const bad of [
    "x.host.gpu-3F9C0A17B2E4-info",
    "x.host.gpu-3f9c0a17b2e-info",
    "x.host.gpu-3f9c0a17b2e4-uuid",
    "x.host.gpu-count",
  ]) {
    assert.equal(GPU_CAP.test(bad), false, bad);
  }
});

test("seeded_property_invariants_permutation_batch_and_bounds", () => {
  // Deterministic xorshift32 PRNG.
  let s = 0x1357_9bdf;
  const rand = () => {
    s ^= s << 13;
    s ^= s >>> 17;
    s ^= s << 5;
    return (s >>> 0) / 0x1_0000_0000;
  };
  const shuffle = (arr) => {
    const a = [...arr];
    for (let i = a.length - 1; i > 0; i--) {
      const j = Math.floor(rand() * (i + 1));
      [a[i], a[j]] = [a[j], a[i]];
    }
    return a;
  };

  for (let trial = 0; trial < 100; trial++) {
    const batchAt = 10_000 + trial * 100;
    const entries = [cap(GPU_SCAN_ID, JSON.stringify({ v: 1, n: 3, more: 0 }), batchAt)];
    for (let i = 0; i < 3; i++) {
      const id = `${trial.toString(16).padStart(8, "0")}${i.toString(16).padStart(4, "0")}`;
      const infoAt = rand() < 0.7 ? batchAt : batchAt - 50;
      const total = Math.floor(rand() * 16 + 1) * 1024 ** 3;
      const used = Math.floor(rand() * total * 1.3); // intentionally sometimes > total
      const util = rand() < 0.8 ? rand() * 120 - 10 : null; // intentionally sometimes out of range
      entries.push(
        ...fullGpuCaps(
          id,
          infoAt,
          { vram_total: total },
          {
            util,
            vramUsed: used,
            temp: rand() * 260 - 60,
          },
        ),
      );
    }

    const r1 = readGpus(makeCaps(entries));
    const r2 = readGpus(makeCaps(shuffle(entries)));
    assert.deepEqual(r1, r2, "readGpus must be invariant under capability-map permutation");
    assert.equal(gpuSignature(makeCaps(entries)), gpuSignature(makeCaps(shuffle(entries))));

    for (const g of r1.gpus) {
      assert.equal(g.reportedAt, batchAt, "never include a mixed-timestamp group");
      if (g.utilization !== null) {
        assert.ok(Number.isFinite(g.utilization) && g.utilization >= 0 && g.utilization <= 100);
      }
      if (g.vramPercent !== null) {
        assert.ok(Number.isFinite(g.vramPercent) && g.vramPercent >= 0 && g.vramPercent <= 100);
      }
    }
  }
});
