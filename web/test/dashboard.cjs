// Run against the local UI. With PENATIA_OWNER_TOKEN, mix live GETs with
// the fixture. All commands are intercepted, even in the live test.
const { chromium } = require("playwright");
const assert = require("node:assert/strict");
const fs = require("node:fs");

const out = process.argv[2] || "/tmp/penatia-dashboard";
const owner = process.env.PENATIA_OWNER_TOKEN;
const fixture = {
  id: 99001,
  name: "Studio outlets",
  model: "Dual energy meter",
  vendor: "Example",
  plugin: "test.outlets",
  lifecycle: "ready",
  availability: "available",
  endpoints: [4, 8].map((number, i) => ({
    number,
    device_type: null,
    label: i ? "Monitor" : "Desk lamp",
    capabilities: [
      { id: "x.test.load", label: "Load", type: "float", unit: "W", value: i ? 38.6 : 7.8 },
      { id: "0x0006/0x0000", label: "Power", type: "bool", value: true, can_set: true },
      { id: "x.test.limit", label: "Limit", type: "int", value: 80, min: 1, max: 200, unit: "W", can_set: true },
      {
        id: "x.test.restore",
        label: "After outage",
        type: "int",
        value: 1,
        can_set: true,
        choices: [
          { value: 1, label: "Restore" },
          { value: 2, label: "Stay off" },
        ],
      },
    ].map((c) => ({
      unit: null,
      min: null,
      max: null,
      nullable: false,
      choices: [],
      pending: false,
      fidelity: "reported",
      writable: !!c.can_set,
      can_set: false,
      reported_at: Date.now(),
      ...c,
    })),
  })),
};

const computer = {
  ...fixture,
  id: 99002,
  name: "Build machine",
  model: "Penatia Agent",
  plugin: "dev.conol.host@test",
  // Processor metadata matches the host plugin, including optional identity fields.
  endpoints: [
    ["Processor", ["cpu-percent", "CPU", 37.18, "%"], ["load-1", "Load · 1 min", 9.5], ["load-5", "Load · 5 min", 8.2],
      ["load-15", "Load · 15 min", 7.1], ["cpu-count", "Logical CPUs", 8],
      ["cpu-model", "CPU model", "Example CPU"], ["os-version", "OS version", "Linux (Example 12)"]],
    ["Memory and swap", ["memory-percent", "Memory", 54.3, "%"], ["memory-used", "Memory used", 18.66e9, "B"],
      ["memory-total", "Memory total", 34359738368, "B"], ["swap-used", "Swap used", 6.5 * 2 ** 30, "B"],
      ["swap-total", "Swap total", 8 * 2 ** 30, "B"]],
    ["Network and disk I/O", ["network-rx", "Network receive", 1360000, "B/s"], ["network-tx", "Network send", 41000, "B/s"],
      ["disk-read", "Disk read", 999999, "B/s"], ["disk-write", "Disk write", 25000, "B/s"]],
    ["Root volume · /", ["disk-free", "Disk free", 40e9, "B"], ["disk-used", "Disk used", 954.6e9, "B"],
      ["disk-total", "Disk total", 994.6e9, "B"]],
    ["Coding agent processes", ["agents", "Agent CLIs", 5], ["agents-claude", "Claude", 2], ["agents-codex", "Codex", 3],
      ["agents-gemini", "Gemini", 0], ["agents-aider", "Aider", 0]],
  ].map(([label, ...metrics], index) => ({
    number: index + 1, label, device_type: null,
    capabilities: metrics.map(([name, label, value, unit]) => ({
      ...fixture.endpoints[0].capabilities[0], id: "x.host." + name, label, value,
      type: typeof value === "string" ? "text" : name.startsWith("agents") || name === "cpu-count" ? "int" : "float",
      nullable: ["cpu-count", "cpu-model", "os-version"].includes(name),
      min: name === "cpu-count" ? 1 : null, unit: unit || null,
    })),
  })),
};

const hotCpuHost = {
  ...fixture,
  id: 99003,
  name: "Render node",
  model: "Penatia Agent",
  plugin: "dev.conol.host@render",
  endpoints: [
    ["Processor", ["cpu-percent", "CPU", 85.0, "%"], ["load-1", "Load · 1 min", 4.0], ["load-5", "Load · 5 min", 4.0],
      ["load-15", "Load · 15 min", 3.5], ["cpu-count", "Logical CPUs", 8],
      ["cpu-model", "CPU model", "13th Gen Intel(R) Core(TM) i5-13420H"], ["os-version", "OS version", "Linux (Arch Linux)"]],
    ["Memory and swap", ["memory-percent", "Memory", 42.0, "%"], ["memory-used", "Memory used", 14e9, "B"],
      ["memory-total", "Memory total", 34359738368, "B"], ["swap-used", "Swap used", 0, "B"],
      ["swap-total", "Swap total", 8 * 2 ** 30, "B"]],
    ["Root volume · /", ["disk-free", "Disk free", 600e9, "B"], ["disk-used", "Disk used", 400e9, "B"],
      ["disk-total", "Disk total", 1000e9, "B"]],
  ].map(([label, ...metrics], index) => ({
    number: index + 1, label, device_type: null,
    capabilities: metrics.map(([name, label, value, unit]) => ({
      ...fixture.endpoints[0].capabilities[0], id: "x.host." + name, label, value,
      type: typeof value === "string" ? "text" : name === "cpu-count" ? "int" : "float", unit: unit || null,
    })),
  })),
};

// Astra R2-01 controlled CPU stream: 10% historically, then exactly 300 s at 85% (or partial/recovered).
let hotCpuMode = "step85"; // "step85" | "partial2m" | "recovered20"
let hotCpuAnchorTo = null;
let failComputerTelemetry = false;
let computerShift = 0;
let zeroAgentsMode = false;
let sparseDayMode = false;
let unequalNetworkSamples = false;
let forceLegacyWire = false;

// Frozen epochs per (fixture mode, bucket_ms) so closed-bucket values and gap intervals
// depend only on absolute bucket timestamps, never on a moving request `to`.
const fixtureAnchors = new Map();
function anchorFor(key, from, to, buckets, bucketMs) {
  let anchor = fixtureAnchors.get(key);
  if (!anchor) {
    const fullN = buckets > 3 ? buckets : fullBucketsFor(bucketMs);
    const anchorFrom = buckets > 3 ? from : to - fullN * bucketMs;
    anchor = { from: anchorFrom, to: anchorFrom + fullN * bucketMs, fullN };
    fixtureAnchors.set(key, anchor);
  }
  return anchor;
}
function clearAnchors(prefix) {
  for (const k of fixtureAnchors.keys()) {
    if (!prefix || k.startsWith(prefix)) fixtureAnchors.delete(k);
  }
}
function setHotCpuMode(mode) {
  hotCpuMode = mode;
  hotCpuAnchorTo = null;
  clearAnchors(`hist:${hotCpuHost.id}:`);
}
function setSparseDayMode(flag) {
  sparseDayMode = flag;
  clearAnchors(`hist:${computer.id}:`);
}
function setConolMode(mode) {
  conolMode = mode;
  clearAnchors("conol:");
}

function fullBucketsFor(bucketMs) {
  if (bucketMs === 10_000) return 90;
  if (bucketMs === 30_000) return 120;
  if (bucketMs === 120_000) return 180;
  if (bucketMs === 360_000) return 240;
  if (bucketMs === 60_000) return 60;
  return 60;
}

function encodeWire(payload, params) {
  if (forceLegacyWire || params.get("format") !== "compact-v1") return payload;
  return {
    format: "compact-v1",
    ...payload,
    series: payload.series.map((s) => ({
      ...s,
      points: s.points.map((p) => [
        Math.round((p.t - payload.from) / payload.bucket_ms - 0.5),
        p.v,
        p.min,
        p.max,
        p.n,
      ]),
    })),
  };
}

function history(params, device = fixture, { raw = false } = {}) {
  const from = Number(params.get("from")),
    to = Number(params.get("to")),
    buckets = Number(params.get("buckets")) || 60;
  const bucket_ms = (to - from) / buckets;
  const modeKey =
    device === hotCpuHost
      ? hotCpuMode
      : device === computer
        ? sparseDayMode
          ? "sparse"
          : "normal"
        : "default";
  const fullN = buckets > 3 ? buckets : fullBucketsFor(bucket_ms);
  const anchor = anchorFor(`hist:${device.id}:${modeKey}:${bucket_ms}:${fullN}`, from, to, buckets, bucket_ms);
  if (device === hotCpuHost && hotCpuAnchorTo === null) {
    hotCpuAnchorTo = Date.now();
  }
  const hotAnchor = hotCpuAnchorTo ?? anchor.to;
  const hotStart = hotAnchor - 300_000;
  const hotPartialCutoff = hotAnchor - 120_000;
  const computerGapEnd = anchor.from + 4 * bucket_ms;
  const sparseCutoff = anchor.to - 2.5 * 3_600_000;
  const payload = {
    device: device.id,
    from,
    to,
    bucket_ms,
    series: device.endpoints.flatMap((e, index) => e.capabilities
      .filter((c) => params.get("capabilities").split(",").includes(c.id) && !c.writable && typeof c.value === "number")
      .map((c) => {
        const pts = [];
        for (let i = 0; i < buckets; i++) {
          const bStart = from + bucket_ms * i;
          const bEnd = bStart + bucket_ms;
          const t = bStart + Math.round(bucket_ms * 0.5);
          // Absolute epoch-indexed bucket number: invariant as `to` advances.
          const epochIdx = Math.floor(bStart / bucket_ms);
          if (device === hotCpuHost && c.id === "x.host.cpu-percent") {
            if (hotCpuMode === "partial2m" && t < hotPartialCutoff) continue;
            if (hotCpuMode === "recovered20") {
              pts.push({ t, v: 20, min: 20, max: 20, n: 2 });
              continue;
            }
            // Exact time-weighted average of 10% before anchored hotStart and 85% from hotStart onward.
            const hotOverlap = Math.max(0, bEnd - Math.max(bStart, hotStart));
            const clampedHot = Math.min(bucket_ms, hotOverlap);
            const coldOverlap = bucket_ms - clampedHot;
            const v = (85 * clampedHot + 10 * coldOverlap) / bucket_ms;
            pts.push({ t, v, min: coldOverlap > 0 ? 10 : 85, max: clampedHot > 0 ? 85 : 10, n: 2 });
            continue;
          }
          // Sparse 24h mode: only populate from anchored sparseCutoff onward (R3-07).
          if (device === computer && sparseDayMode && bEnd < sparseCutoff) continue;
          // Leave a deliberate gap on the oldest 4 buckets of the anchored window for empty-pin testing.
          if (device === computer && !sparseDayMode && bStart < computerGapEnd) continue;
          // All-zero agents mode (R3-05): valid zero observations with timestamps and sample counts.
          if (device === computer && zeroAgentsMode && c.id.startsWith("x.host.agents")) {
            pts.push({ t, v: 0, min: 0, max: 0, n: 2 });
            continue;
          }
          const base = c.value + (device === computer && c.id === "x.host.cpu-percent" ? computerShift : 0);
          const v = base * (1 + 0.15 * Math.sin(epochIdx / (index + 2)) + 0.1 * Math.cos(epochIdx / 5));
          if (device === computer && unequalNetworkSamples) {
            if (c.id === "x.host.network-rx") {
              pts.push({ t, v: 2_400_000, min: 400_000, max: 6_200_000, n: 2 });
              continue;
            }
            if (c.id === "x.host.network-tx") {
              pts.push({ t, v: 95_000, min: 20_000, max: 210_000, n: 4 });
              continue;
            }
            if (c.id === "x.host.disk-read") {
              pts.push({ t, v: 12_000_000, min: 2_000_000, max: 24_000_000, n: 3 });
              continue;
            }
            if (c.id === "x.host.disk-write") {
              pts.push({ t, v: 1_500_000, min: 300_000, max: 4_000_000, n: 6 });
              continue;
            }
            if (c.id === "x.host.disk-free") {
              pts.push({ t, v: 40e9, min: 39.8e9, max: 40.2e9, n: 3 });
              continue;
            }
            pts.push({ t, v, min: v * 0.9, max: v * 1.1, n: 5 });
            continue;
          }
          pts.push({ t, v, min: v, max: v, n: 1 });
        }
        return { endpoint: e.number, capability: c.id, unit: c.unit, points: pts };
      })),
  };
  return raw ? payload : encodeWire(payload, params);
}

// RFC 0004: a computer that also shares Conol session counts, as the host guest reports them.
const HARNESSES = ["claude", "codex", "cursor", "opencode", "agy", "other"];
const ROLES = { prod: "Production", staging: "Staging", dev: "Development" };
const STATES = { ok: "Running", offline: "Stopped", stale: "Out of date", missing: "Not found" };
const conolHost = structuredClone({ ...computer, id: 99004, name: "Agent Mac", plugin: "dev.conol.host@agents" });
const RFC_SLOTS = [["prod", "ok", [1, 2, 0, 0, 0, 0], 1, 4], ["staging", "offline"], null];

/** Set the 27 x.conol.* values from wire slots. `null` clears them, as a disconnect or an older agent does. */
function setConol(slots) {
  const sum = (list) => list.reduce((a, b) => a + b, 0);
  const list = slots || [null, null, null];
  const known = list.some(Boolean) && list.every((s) => !s || s[1] === "ok" || s[1] === "offline");
  const ok = list.filter((s) => s?.[1] === "ok");
  const total = (pick) => (known ? sum(ok.map(pick)) : null);
  const choices = (names) => Object.entries(names).map(([value, label]) => ({ value, label }));
  const caps = [
    ["working", total((s) => sum(s[2]))],
    ["waiting", total((s) => s[3])],
    ["idle", total((s) => s[4])],
    ...HARNESSES.map((h, i) => [`working-${h}`, total((s) => s[2][i])]),
    ...list.flatMap((s, i) => [
      [`env${i}-working`, s?.[2] ? sum(s[2]) : null],
      [`env${i}-waiting`, s?.[3] ?? null],
      [`env${i}-idle`, s?.[4] ?? null],
      [`env${i}-role`, s?.[0] ?? null, choices(ROLES)],
      [`env${i}-state`, s?.[1] ?? null, choices(STATES)],
      [`env${i}-by-agent`, s?.[2]?.join(",") ?? null],
    ]),
  ].map(([name, value, choices = []]) => ({
    ...fixture.endpoints[0].capabilities[0],
    id: "x.conol." + name, unit: null, value, choices, nullable: true,
    label: name.replace(/^env(\d)-(.*)$/, (_, n, k) => `Environment ${+n + 1} · ${k === "by-agent" ? "working by agent" : k}`),
    type: /role|state|by-agent/.test(name) ? "text" : "int",
  }));
  const agents = conolHost.endpoints[4];
  agents.capabilities = [...agents.capabilities.filter((c) => !c.id.startsWith("x.conol.")), ...caps];
}
setConol(RFC_SLOTS);

// Peaks of the parts fall in different samples: Claude 2 and Codex 3, but never more than 4 together.
const CONOL_POINTS = {
  working: [2.5, 1, 4], waiting: [0.5, 0, 2], "working-claude": [1, 0, 2], "working-codex": [1.5, 1, 3],
  "env0-working": [2.5, 1, 4], "env0-waiting": [0.5, 0, 2], "env1-working": [0, 0, 0], "env1-waiting": [0, 0, 0],
};
/**
 * Session history modes. CPU always covers every bucket, so session coverage must come from the session series.
 * - "gaps": two blank stretches in every series.
 * - "zeroGap": the combined and Staging series report only the first two buckets, both zero; Production reports all.
 * - "noCombined": no combined or Staging history; Production reports all.
 * - "zero": every series reports zero in every bucket.
 * - "staleTail": the combined and Staging series stop at 80%; Production carries on.
 */
let conolMode = "gaps";
let telemetryRequests = 0;
function conolHistory(params, { raw = false } = {}) {
  const wanted = params.get("capabilities").split(",");
  const n = Number(params.get("buckets"));
  if (wanted.includes("x.conol.env0-working") && n > 3) telemetryRequests++;
  const base = history(params, { id: conolHost.id, endpoints: computer.endpoints }, { raw: true });
  const fullN = n > 3 ? n : fullBucketsFor(base.bucket_ms);
  const anchor = anchorFor(`conol:${conolMode}:${base.bucket_ms}:${fullN}`, base.from, base.to, n, base.bucket_ms);
  const gap1End = anchor.from + 10 * base.bucket_ms;
  const gap2Start = anchor.from + 40 * base.bucket_ms;
  const gap2End = anchor.from + 50 * base.bucket_ms;
  const zeroGapEnd = anchor.from + 2 * base.bucket_ms;
  const staleTailCutoff = anchor.from + Math.ceil(anchor.fullN * 0.8) * base.bucket_ms;
  const has = (id, bStart) => {
    const production = id.startsWith("x.conol.env0-");
    if (conolMode === "gaps") return !(bStart < gap1End || (bStart >= gap2Start && bStart < gap2End));
    if (conolMode === "zeroGap") return production || bStart < zeroGapEnd;
    if (conolMode === "noCombined") return production;
    if (conolMode === "staleTail") return production || bStart < staleTailCutoff;
    return true;
  };
  const series = wanted.filter((id) => id.startsWith("x.conol.")).map((id) => {
    const quiet = conolMode === "zero" || (conolMode === "zeroGap" && !id.startsWith("x.conol.env0-"));
    const [v, min, max] = quiet ? [0, 0, 0] : CONOL_POINTS[id.slice(8)] || [0, 0, 0];
    const never = id.startsWith("x.conol.env2-");
    const points = never
      ? []
      : Array.from({ length: n }, (_, i) => i)
          .filter((i) => has(id, base.from + base.bucket_ms * i))
          .map((i) => ({ t: base.from + Math.round(base.bucket_ms * (i + 0.5)), v, min, max, n: 5 }));
    return { endpoint: 5, capability: id, unit: null, points };
  });
  const payload = { ...base, series: [...base.series, ...series] };
  return raw ? payload : encodeWire(payload, params);
}

/** Verify anchored shared fixtures keep every overlapping closed bucket identical after advancing one bucket. */
function assertAnchoredFixtures() {
  clearAnchors();
  const savedRequests = telemetryRequests;
  const ranges = [
    { key: "15m", bucketMs: 10_000, buckets: 90 },
    { key: "1h", bucketMs: 30_000, buckets: 120 },
    { key: "6h", bucketMs: 120_000, buckets: 180 },
    { key: "24h", bucketMs: 360_000, buckets: 240 },
  ];
  const baseTo = 1_760_000_000_000;
  const compareOverlap = (a, b, overlapFrom, overlapTo, label) => {
    assert.equal(a.series.length, b.series.length, `${label}: series count mismatch`);
    for (let si = 0; si < a.series.length; si++) {
      const sa = a.series[si];
      const sb = b.series[si];
      assert.equal(sa.capability, sb.capability, `${label}: capability mismatch`);
      const pa = sa.points.filter((p) => p.t >= overlapFrom && p.t < overlapTo);
      const pb = sb.points.filter((p) => p.t >= overlapFrom && p.t < overlapTo);
      assert.deepEqual(pa, pb, `${label} (${sa.capability}): overlapping closed buckets drifted on advance`);
    }
  };

  for (const r of ranges) {
    const to0 = Math.floor(baseTo / r.bucketMs) * r.bucketMs;
    const from0 = to0 - r.buckets * r.bucketMs;
    const to1 = to0 + r.bucketMs;
    const from1 = from0 + r.bucketMs;
    const overlapFrom = from1;
    const overlapTo = to0;

    // 1. Computer host history (with 4-bucket anchored gap + deterministic wave).
    setSparseDayMode(false);
    const compCaps = "x.host.cpu-percent,x.host.memory-percent,x.host.disk-free";
    const p0 = new URLSearchParams({ from: String(from0), to: String(to0), buckets: String(r.buckets), capabilities: compCaps });
    const p1 = new URLSearchParams({ from: String(from1), to: String(to1), buckets: String(r.buckets), capabilities: compCaps });
    const pTail = new URLSearchParams({ from: String(to1 - 2 * r.bucketMs), to: String(to1), buckets: "2", capabilities: compCaps });
    const h0 = history(p0, computer, { raw: true });
    const h1 = history(p1, computer, { raw: true });
    const ht = history(pTail, computer, { raw: true });
    compareOverlap(h0, h1, overlapFrom, overlapTo, `computer ${r.key} full-advance`);
    compareOverlap(h0, ht, to1 - 2 * r.bucketMs, to0, `computer ${r.key} tail-overlap`);

    // 2. Outlets/generic device history.
    const fixCaps = "x.test.load";
    const f0 = history(new URLSearchParams({ from: String(from0), to: String(to0), buckets: String(r.buckets), capabilities: fixCaps }), fixture, { raw: true });
    const f1 = history(new URLSearchParams({ from: String(from1), to: String(to1), buckets: String(r.buckets), capabilities: fixCaps }), fixture, { raw: true });
    compareOverlap(f0, f1, overlapFrom, overlapTo, `fixture ${r.key} full-advance`);

    // 3. Conol history across modes ("gaps", "staleTail", "zeroGap"): fixed bucket 50 must never disappear on advance.
    const conolCaps = "x.host.cpu-percent,x.conol.working,x.conol.waiting,x.conol.env0-working,x.conol.env1-working";
    for (const mode of ["gaps", "staleTail", "zeroGap"]) {
      setConolMode(mode);
      const c0 = conolHistory(new URLSearchParams({ from: String(from0), to: String(to0), buckets: String(r.buckets), capabilities: conolCaps }), { raw: true });
      const c1 = conolHistory(new URLSearchParams({ from: String(from1), to: String(to1), buckets: String(r.buckets), capabilities: conolCaps }), { raw: true });
      const ct = conolHistory(new URLSearchParams({ from: String(to1 - 2 * r.bucketMs), to: String(to1), buckets: "2", capabilities: conolCaps }), { raw: true });
      compareOverlap(c0, c1, overlapFrom, overlapTo, `conol ${mode} ${r.key} full-advance`);
      compareOverlap(c0, ct, to1 - 2 * r.bucketMs, to0, `conol ${mode} ${r.key} tail-overlap`);
      if (mode === "gaps") {
        // Bucket 50 right after the [40..49] gap must remain present at its exact timestamp after advancing one bucket.
        const t50 = from0 + Math.round(r.bucketMs * 50.5);
        const w0 = c0.series.find((s) => s.capability === "x.conol.working").points.find((p) => p.t === t50);
        const w1 = c1.series.find((s) => s.capability === "x.conol.working").points.find((p) => p.t === t50);
        assert(w0 && w1, `conol gaps ${r.key}: bucket 50 disappeared after advancing one bucket`);
        assert.deepEqual(w0, w1, `conol gaps ${r.key}: bucket 50 mutated after advancing one bucket`);
      }
    }
  }
  setConolMode("gaps");
  setHotCpuMode("step85");
  setSparseDayMode(false);
  clearAnchors();
  telemetryRequests = savedRequests;
  console.log("Anchored shared fixtures (history + conolHistory overlap invariance): PASS");
}

/** Coverage claims (R7-01), pinned gaps across scopes (R7-02), tile fit (R7-03) and readings (R7-05). */
async function conolRound7(page, panel, tile, coverage, shot, api, browser) {
  const refresh = async () => {
    const before = telemetryRequests;
    // Trigger an explicit visibility-return full resync after historical fixture mode changes.
    await page.evaluate(() => {
      let hidden = true;
      Object.defineProperty(document, "hidden", { configurable: true, get: () => hidden });
      document.dispatchEvent(new Event("visibilitychange"));
      hidden = false;
      document.dispatchEvent(new Event("visibilitychange"));
    });
    while (telemetryRequests <= before) await page.waitForTimeout(100);
    await page.waitForTimeout(300);
  };
  const scope = (name) => panel.getByRole("button", { name, exact: true }).click();
  const plotted = panel.locator(".chart-zero-note, .chart-empty");

  // Two zero buckets with full CPU coverage: a claim about two samples, never about the range.
  setConolMode("zeroGap");
  setConol([RFC_SLOTS[0], ["staging", "stale"], null]);
  await scope("All");
  await refresh();
  await panel.getByText("All engines · 2 of 120 intervals reported. No activity in those samples.").waitFor();
  assert.match(await page.locator(".toolbar-coverage").innerText(), /CPU 120 of 120 intervals/);
  assert.equal(await plotted.innerText(), "No activity recorded in sampled intervals.");
  assert.doesNotMatch(await panel.innerText(), /in this range|Sampled peak 0/);
  await scope("Production");
  assert.equal(await coverage(), "Production · 120 of 120 intervals reported.");
  assert.equal(await plotted.count(), 0);
  await scope("All");
  await page.getByRole("button", { name: "24 hours" }).click();
  await panel.getByText("All engines · 2 of 240 intervals reported. No activity in those samples.").waitFor();
  // Fable #4: 24h waiting overlay draws as a lighter polyline (no vertical step H walls).
  const waitPath24 = await panel.locator(".tone-waiting path.line").first().getAttribute("d");
  assert(waitPath24 && !waitPath24.includes("H"), `24h waiting line should use polyline, got: ${waitPath24}`);
  await shot("conol-r7-zero-gap-24h", 1440);
  await page.setViewportSize({ width: 1440, height: 940 });
  await page.getByRole("button", { name: "1 hour" }).click();

  // No combined history while one environment is healthy.
  setConolMode("noCombined");
  await refresh();
  assert.equal(await coverage(), "All engines · 0 of 120 intervals reported.");
  assert.match(await plotted.innerText(), /Combined history unavailable\.\s+Select Production to see its readings\./);

  // Every bucket reported and all zero; then the same history while work has just started.
  setConolMode("zero");
  setConol([["prod", "ok", [0, 0, 0, 0, 0, 0], 0, 2], ["staging", "offline"], null]);
  await refresh();
  await lead(tile, "0 working · 0 waiting");
  assert.equal(await coverage(), "All engines · 120 of 120 intervals reported.");
  assert.equal(await plotted.innerText(), "No activity recorded in sampled intervals.");
  setConol(RFC_SLOTS);
  await lead(tile, "3 working · 1 waiting");
  assert.equal(await coverage(), "All engines · 120 of 120 intervals reported. Current activity has not reached the history yet.");
  assert.equal(await plotted.count(), 0, "no quiet claim while sessions are working now");

  // A pinned gap in All is a bucket: Production has readings there, and they stay through a refresh.
  setConolMode("staleTail");
  setConol([RFC_SLOTS[0], ["staging", "stale"], null]);
  await refresh();
  const readout = page.locator(".toolbar-inspect-desktop");
  const hit = panel.locator("svg .hit");
  await hit.scrollIntoViewIfNeeded();
  const box = await hit.boundingBox();
  await page.mouse.click(box.x + box.width * 0.9, box.y + box.height / 2);
  await readout.getByText(/No readings for \d/).waitFor();
  const gapTime = (await readout.innerText()).replace("No readings for ", "");
  const populated = new RegExp(`Avg ${gapTime}[\\s\\S]*Production Working\\s+2\\.5\\s*\\(1–4\\)[\\s\\S]*Waiting\\s+0\\.5[\\s\\S]*5 readings`);
  await scope("Production");
  assert.match(await readout.innerText(), populated);
  assert.deepEqual((await panel.locator(".legend li").allInnerTexts()).map((t) => t.replace(/\s+/g, " ").trim()), ["Working 2.5", "Waiting 0.5"]);
  await refresh();
  assert.match(await readout.innerText(), populated, "the pinned bucket survives a refresh");
  await scope("All");
  assert.equal(await readout.innerText(), `No readings for ${gapTime}`);
  await scope("Production");
  assert.match(await readout.innerText(), populated);
  // The other direction: pinned with readings in Production, then a scope without them.
  await page.locator(".toolbar-live.desktop-live").click();
  await page.mouse.click(box.x + box.width * 0.95, box.y + box.height / 2);
  await readout.getByText(/Production Working/).waitFor();
  await scope("All");
  await readout.getByText(/No readings for \d/).waitFor();
  await page.locator(".toolbar-live.desktop-live").click();

  // Touch: the same switch from a tapped gap.
  const phone = await browser.newPage({ viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true });
  phone.setDefaultTimeout(30000);
  await phone.route("**/api/v1/**", api);
  await phone.goto(process.env.PENATIA_FIXTURE_URL || "http://127.0.0.1:18080/");
  await phone.locator("#token").fill("fixture");
  await phone.getByRole("button", { name: "Connect to gateway" }).click();
  await phone.locator(".tile").first().waitFor();
  await phone.evaluate((id) => (location.hash = `#/devices/${id}`), conolHost.id);
  const phonePanel = phone.locator("#chart-conol");
  const phoneHit = phonePanel.locator("svg .hit");
  await phoneHit.scrollIntoViewIfNeeded();
  await phone.waitForTimeout(500);
  const pbox = await phoneHit.boundingBox();
  await phone.touchscreen.tap(pbox.x + pbox.width * 0.9, pbox.y + pbox.height / 2);
  const dock = phone.locator(".inspect-panel");
  await dock.getByText(/No readings for \d/).waitFor();
  await phonePanel.getByRole("button", { name: "Production", exact: true }).tap();
  await dock.getByText(/Production Working/).waitFor();
  assert.match(await dock.innerText(), /Average of 5 readings[\s\S]*Production Working\s+2\.5 \(1–4\)\s+Waiting\s+0\.5/);
  await phone.screenshot({ path: `${out}/conol-r7-gap-production-phone.png`, animations: "disabled" });
  await phonePanel.getByRole("button", { name: "All", exact: true }).tap();
  await dock.getByText(/No readings for \d/).waitFor();
  await phone.close();

  // R7-03: headlines stay inside the tile content box, one line per environment, no line opening with "·".
  setConolMode("gaps");
  setConol([RFC_SLOTS[0], ["staging", "missing"], ["dev", "stale"]]);
  await lead(tile, "Development unavailable");
  for (const width of [1024, 1280, 1440, 1680]) {
    await page.setViewportSize({ width, height: 900 });
    await page.waitForTimeout(300);
    const fit = await page.evaluate(() => {
      const value = document.querySelector(".summary-tile .summary-sessions");
      const tileBox = value.closest(".summary-tile");
      const right = tileBox.getBoundingClientRect().right - parseFloat(getComputedStyle(tileBox).paddingRight);
      const range = document.createRange();
      range.selectNodeContents(value);
      const textRight = Math.max(...[...range.getClientRects()].map((r) => r.right));
      return { over: textRight - right, lines: value.innerText.split("\n") };
    });
    assert(fit.over <= 0.5, `${width}px: the headline overflows its tile by ${fit.over}px`);
    assert(fit.lines.every((l) => !l.trim().startsWith("·")), `${width}px: a line starts with a separator`);
  }
  await shot("conol-r7-tile-fit", 1440);
  await page.setViewportSize({ width: 1440, height: 940 });

  // R7-05: named breakdowns, roles in place of slot numbers, unbound slots only under Raw values.
  setConol([RFC_SLOTS[0], ["staging", "offline"], null]);
  await tile.locator(".summary-value").filter({ hasText: /^3 working · 1 waiting$/ }).waitFor();
  await page.locator("details.readings > summary").click();
  const table = page.locator("details.readings > table");
  assert.match(await table.innerText(), /Production · working by agent\s+Codex 2 · Claude Code 1/);
  assert.match(await table.innerText(), /Staging · working by agent/);
  assert.equal(await table.locator("code").filter({ hasText: "x.conol.env2-" }).count(), 0);
  assert.doesNotMatch(await table.innerText(), /1,2,0,0,0,0/);
  await page.locator(".readings-raw > summary").click();
  assert.match(await page.locator(".readings-raw").innerText(), /x\.conol\.env0-by-agent\s+1,2,0,0,0,0/);
  assert.equal(await page.locator(".readings-raw code").filter({ hasText: "x.conol.env2-" }).count(), 6);
  await page.locator("details.readings > summary").click();
  setConolMode("gaps");
  setConol([RFC_SLOTS[0], ["staging", "stale"], null]);
  await lead(tile, "Staging unavailable");
  console.log("Passed Conol session coverage, pinned gaps across scopes, headline fit, phone layout and named readings");
}
const lead = (root, text) => root.filter({ hasText: text }).waitFor();

async function runConol(browser) {
  fs.mkdirSync(out, { recursive: true });
  const page = await browser.newPage({ viewport: { width: 1440, height: 940 } });
  page.setDefaultTimeout(30000);
  const errors = [];
  page.on("pageerror", (err) => errors.push(err.message));
  let gateway = true;
  const api = (route) => {
    const { pathname, searchParams } = new URL(route.request().url());
    if (!gateway) return route.abort("failed");
    if (pathname.endsWith("/devices")) return route.fulfill({ json: { devices: [conolHost] } });
    if (pathname.endsWith("/telemetry")) return route.fulfill({ json: conolHistory(searchParams) });
    return route.abort();
  };
  await page.route("**/api/v1/**", api);
  await page.goto(process.env.PENATIA_FIXTURE_URL || "http://127.0.0.1:18080/");
  await page.locator("#token").fill("fixture");
  await page.getByRole("button", { name: "Connect to gateway" }).click();

  const cell = page.locator(".tile .cell-wide");
  const lead = (root, text) => root.filter({ hasText: text }).waitFor();
  const shot = async (name, width) => {
    await page.setViewportSize({ width, height: 900 });
    await page.waitForTimeout(650); // curves draw in
    assert(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), name + " overflow");
    await page.screenshot({ path: `${out}/${name}.png`, fullPage: true, animations: "disabled" });
  };

  // Overview, RFC example 1: production working, staging stopped.
  await lead(cell, "3 working · 1 waiting");
  assert.equal(await cell.locator("dd").innerText(), "3 working · 1 waiting");
  assert.match(await cell.innerText(), /Coding agents[\s\S]*Staging stopped[\s\S]*Codex 2 · Claude Code 1/);
  assert.doesNotMatch(await page.locator(".tile").innerText(), /idle|Agent CLIs/i);
  await shot("conol-overview", 1440);
  await shot("conol-overview-phone", 390);
  // R7-04 + Fable #11: Disk spans the phone row, and MiniTrend step sparklines stay inside [0, width].
  const phoneFit = await page.evaluate(() => {
    const disk = document.querySelector(".tile .cell-disk").getBoundingClientRect();
    const cells = document.querySelector(".tile .host-cells").getBoundingClientRect();
    const agents = [...document.querySelectorAll(".tile .cell-wide .cell-line")].pop().getBoundingClientRect();
    const spark = document.querySelector(".tile .cell-wide .minitrend svg");
    const line = spark?.querySelector("path.line");
    const bbox = line ? line.getBBox() : null;
    const svgW = spark ? Number(spark.getAttribute("width")) : 0;
    return {
      diskWidth: disk.width,
      cellsWidth: cells.width,
      agentsBottom: agents.bottom,
      sparkMinX: bbox ? bbox.x : 0,
      sparkMaxX: bbox ? bbox.x + bbox.width : 0,
      svgW,
    };
  });
  assert(phoneFit.diskWidth > phoneFit.cellsWidth - 2, "Disk spans both phone columns");
  assert(phoneFit.agentsBottom <= 844, `session breakdown below the phone fold: ${phoneFit.agentsBottom}`);
  assert(phoneFit.sparkMinX >= -0.5 && phoneFit.sparkMaxX <= phoneFit.svgW + 0.5, `sparkline escaped its baseline: ${JSON.stringify(phoneFit)}`);
  await page.setViewportSize({ width: 1440, height: 940 });

  // RFC example 2: a stale slot never yields a combined total.
  setConol([RFC_SLOTS[0], ["staging", "stale"], null]);
  await lead(cell, "Staging unavailable");
  // One line per environment; waiting stays in the headline; unknown is not styled as a count.
  assert.equal(await cell.locator("dd").innerText(), "Production 3 working · 1 waiting\nStaging unavailable");
  assert.equal(await cell.locator(".lead-unavailable").innerText(), "Staging unavailable");
  setConol([["prod", "missing"], ["staging", "offline"], null]);
  await lead(cell, "Production unavailable");
  assert.doesNotMatch(await cell.innerText(), /\d+ working/);
  setConol([["prod", "offline"], ["staging", "offline"], null]);
  await lead(cell, "All configured engines stopped");
  assert.equal(await cell.locator("dd").innerText(), "0 working");
  await shot("conol-stopped", 320);

  // Nothing configured, or an older agent: today's tile.
  setConol(null);
  await page.locator(".tile dt").getByText("Agent CLIs").waitFor();
  assert.deepEqual(await page.locator(".tile dd").allTextContents(), ["37%", "54%", "96% used", "5"]);

  // Detail page.
  setConol(RFC_SLOTS);
  await page.setViewportSize({ width: 1440, height: 940 });
  await page.evaluate((id) => (location.hash = `#/devices/${id}`), conolHost.id);
  const panel = page.locator("#chart-conol");
  const tile = page.locator(".summary-tile").last();
  await panel.locator(".line").first().waitFor({ state: "attached" }); // a flat line has no height
  await lead(tile, "3 working · 1 waiting");
  assert.equal(await page.locator(".summary-tile").count(), 5);
  assert.equal(await tile.locator(".summary-value").innerText(), "3 working · 1 waiting");
  assert.match(await tile.innerText(), /Coding agents[\s\S]*Staging stopped/);
  assert.equal(await page.locator(".endpoint").count(), 0, "every Conol reading is in the host view");
  assert.match(await page.locator("#chart-agents").innerText(), /Agent CLIs[\s\S]*Codex\s+3[\s\S]*Claude Code\s+2/, "CLI processes stay below with harmonised agent naming");
  const rows = await panel.locator("tbody tr").allInnerTexts();
  assert.match(rows[0], /Production\s+Codex 2 · Claude Code 1\s+3\s+1\s+4/);
  assert.match(rows[1], /Staging\s+Stopped\s+0\s+0\s+0/);
  assert.match(rows[2], /All\s+3\s+1\s+4/);

  // All: working stacked by agent from zero, waiting as a line of its own.
  const legend = panel.locator(".legend li");
  assert.deepEqual((await legend.allInnerTexts()).map((t) => t.replace(/\s+/g, " ").trim()), ["Claude Code 1", "Codex 2", "Waiting 1"]);
  assert.equal(await panel.locator(".legend-basis").innerText(), "Now");
  assert.equal(await panel.locator(".tick").first().textContent(), "0");
  assert.equal(await panel.locator(".rule, .rule-key").count(), 0, "session counts have no thresholds");
  // Two agents, each in two runs: the gap stays blank. Waiting has no fill.
  assert.equal(await panel.locator("path.stacked").count(), 4);
  assert.equal(await panel.locator("path.line").count(), 6);
  const baseline = await panel.locator(".grid-base").getAttribute("y1");
  const top = await panel.locator(".grid").last().getAttribute("y1");
  const waitingY = Number(/,([\d.]+)H/.exec(await panel.locator(".tone-waiting path.line").first().getAttribute("d"))[1]);
  const max = Number(await panel.locator("svg > g > .tick").nth((await panel.locator(".grid").count()) - 1).textContent());
  assert(Math.abs((baseline - waitingY) / (baseline - top) - 0.5 / max) < 0.01, "waiting is drawn from zero, not on the stack");
  assert.match(await panel.locator(".chart-summary").innerText(), /Sampled peak 4 working · 2 waiting/, "never the sum of the parts' peaks");
  await shot("conol-host", 1440);

  const coverage = () => panel.locator(".conol-coverage").innerText();
  assert.equal(await coverage(), "All engines · 100 of 120 intervals reported. Blank stretches had no report.");
  assert.match(await page.locator(".toolbar-coverage").innerText(), /CPU 120 of 120 intervals with data/);

  // Shared inspection: fractional averages, and the scope's own series.
  const hit = panel.locator("svg .hit");
  await hit.scrollIntoViewIfNeeded();
  let box = await hit.boundingBox();
  await page.mouse.click(box.x + box.width * 0.7, box.y + box.height / 2);
  const readout = page.locator(".toolbar-inspect-desktop");
  await readout.waitFor();
  assert.match(await readout.innerText(), /Working\s+2\.5\s*\(1–4\)[\s\S]*Waiting\s+0\.5\s*\(0–2\)[\s\S]*5 readings/);
  assert.equal(await panel.locator(".legend-basis").innerText(), "Avg");
  assert.match(await legend.nth(1).innerText(), /Codex\s+1\.5/);
  assert.equal(await page.locator("#chart-cpu .crosshair").count(), 2, "one moment across every chart");
  await page.locator(".toolbar-more").first().click();
  assert.match(await page.locator(".inspect-more").innerText(), /Sessions working \/ waiting\s+2\.5 \/ 0\.5/);
  await page.locator(".toolbar-live.desktop-live").click();
  box = await hit.boundingBox();
  await page.mouse.click(box.x + box.width * (45 / 120), box.y + box.height / 2);
  await readout.getByText(/No readings for \d/).waitFor();
  await page.locator(".toolbar-live.desktop-live").click();

  // One environment: its filled working step area and waiting line.
  await panel.getByRole("button", { name: "Production" }).click();
  assert.deepEqual((await legend.allInnerTexts()).map((t) => t.replace(/\s+/g, " ").trim()), ["Working 3", "Waiting 1"]);
  assert.equal(await panel.locator("path.stacked").count(), 0);
  assert.equal((await panel.locator("path.fill").count()) > 0, true, "single-environment working draws a filled step area");
  assert.match(await panel.locator(".chart-summary").innerText(), /total working \(per-agent split is under All\)\. Sampled peak 4 working · 2 waiting/);
  await panel.getByRole("button", { name: "Staging" }).click();
  await panel.getByText("No activity recorded in sampled intervals.").waitFor();
  assert.equal(await coverage(), "Staging · 100 of 120 intervals reported. No activity in those samples.");
  assert.deepEqual((await legend.allInnerTexts()).map((t) => t.replace(/\s+/g, " ").trim()), ["Working –", "Waiting –"]);
  await panel.getByRole("button", { name: "All" }).click();
  await shot("conol-host-phone", 390);
  await shot("conol-host-small", 320);
  await page.setViewportSize({ width: 1440, height: 940 });

  setConol([RFC_SLOTS[0], ["staging", "stale"], null]);
  await lead(tile, "Staging unavailable");
  assert.equal(await tile.locator(".summary-value").innerText(), "Production 3 working · 1 waiting\nStaging unavailable");
  await panel.getByText("Incomplete while an environment is unavailable").waitFor();
  assert.match((await panel.locator("tbody tr").allInnerTexts())[1], /Staging\s+Unavailable · Out of date/);

  await conolRound7(page, panel, tile, coverage, shot, api, browser);

  // Gateway lost: cached values are not current, so they go. History stays.
  gateway = false;
  await panel.getByText("No current session counts").waitFor();
  const offline = async () => {
    assert.match(await tile.innerText(), /Agent CLIs/);
    assert.equal(await panel.locator("tbody tr").count(), 0);
    assert.equal(await panel.locator(".legend-basis").innerText(), "Last avg");
    assert((await panel.locator("path.line").count()) > 0);
    assert.equal(await page.locator(".readings code").filter({ hasText: "x.conol." }).count(), 0);
  };
  await offline();
  gateway = true;
  await lead(tile, "Staging unavailable");
  // Computer lost: the guest has cleared the values.
  conolHost.availability = "unavailable";
  setConol(null);
  await panel.getByText("No current session counts").waitFor();
  await offline();
  await shot("conol-offline", 1440);
  assert.deepEqual(errors, []);
  await page.close();
  console.log("Passed Conol session totals, partial and stopped environments, chart scopes, inspection, gaps and disconnects");
}

async function run(browser) {
  fs.mkdirSync(out, { recursive: true });
  const page = await browser.newPage();
  page.setDefaultTimeout(12000);
  const errors = [],
    commands = [];
  page.on("pageerror", (err) => errors.push(err.message));
  let mode = "mixed";
  let failFixtureAudit = false;
  let stallHostId = null;
  const heldRoutes = [];
  const healthFetches = { [computer.id]: 0, [hotCpuHost.id]: 0 };
  const releaseHeld = async () => {
    while (heldRoutes.length) {
      const r = heldRoutes.pop();
      try {
        await r.abort("aborted");
      } catch {}
    }
  };
  await page.route("**/api/v1/**", async (route) => {
    const req = route.request();
    const { pathname, searchParams } = new URL(req.url());
    const reply = (json) => route.fulfill({ json });
    if (req.method() !== "GET") {
      const body = req.postDataJSON();
      commands.push(body);
      const c = fixture.endpoints
        .find((e) => e.number === body.endpoint)
        ?.capabilities.find((c) => c.id === body.capability);
      if (c && body.device === fixture.id) c.value = body.value;
      return reply({ command: 1, status: "succeeded", failure: null });
    }
    if (pathname.endsWith("/devices")) {
      if (mode === "empty") return reply({ devices: [] });
      if (mode === "many")
        return reply({
          devices: Array.from({ length: 36 }, (_, i) => ({ ...fixture, id: i + 100, name: `Studio outlets ${i + 1}` })),
        });
      const devices = owner ? (await (await route.fetch()).json()).devices : [];
      return reply({ devices: [...devices, fixture, computer, hotCpuHost] });
    }
    if (pathname.endsWith(`/${computer.id}/telemetry`)) {
      const isHealth = searchParams.get("capabilities") === "x.host.cpu-percent" && searchParams.get("buckets") === "30";
      if (isHealth) healthFetches[computer.id]++;
      if (isHealth && stallHostId === computer.id) {
        heldRoutes.push(route);
        return;
      }
      if (failComputerTelemetry) return route.abort("failed");
      return reply(history(searchParams, computer));
    }
    if (pathname.endsWith(`/${hotCpuHost.id}/telemetry`)) {
      const isHealth = searchParams.get("capabilities") === "x.host.cpu-percent" && searchParams.get("buckets") === "30";
      if (isHealth) healthFetches[hotCpuHost.id]++;
      if (isHealth && stallHostId === hotCpuHost.id) {
        heldRoutes.push(route);
        return;
      }
      return reply(history(searchParams, hotCpuHost));
    }
    if (pathname.endsWith(`/${fixture.id}/telemetry`)) return reply(history(searchParams));
    if (pathname.endsWith("/audit") && [fixture.id, computer.id, hotCpuHost.id].includes(Number(searchParams.get("device")))) {
      if (Number(searchParams.get("device")) === fixture.id && failFixtureAudit) return route.abort("failed");
      return reply({
        audit:
          Number(searchParams.get("device")) === fixture.id
            ? [
                {
                  seq: 10,
                  at: Date.now() - 120_000,
                  kind: "action_requested",
                  command: null,
                  detail: "set Bool(true)",
                  target: { device: fixture.id, endpoint: 4, capability: "0x0006/0x0000" },
                },
                {
                  seq: 11,
                  at: Date.now() - 119_000,
                  kind: "action_succeeded",
                  command: 10,
                  detail: "",
                  target: { device: fixture.id, endpoint: 4, capability: "0x0006/0x0000" },
                },
              ]
            : [],
      });
    }
    return owner ? route.continue() : route.abort();
  });

  const desktop = { width: 1440, height: 940 };
  const phone = { width: 390, height: 844 };
  async function capture(name, size) {
    await page.setViewportSize(size);
    await page.evaluate(() => window.scrollTo(0, 0));
    await page.waitForTimeout(650);
    assert(
      await page
        .locator(".stack .endpoint")
        .evaluateAll((panels) => panels.every((p) => p.clientWidth >= p.parentElement.clientWidth - 4)),
      name + " squeezed endpoint",
    );
    assert(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), name + " overflow");
    await page.screenshot({ path: `${out}/${name}.png`, fullPage: true, animations: "disabled" });
  }
  await page.goto(owner ? "http://127.0.0.1:18080/" : process.env.PENATIA_FIXTURE_URL || "http://127.0.0.1:18080/");
  await page.locator("#token").fill(owner || "fixture");
  await page.getByRole("button", { name: "Connect to gateway" }).click();
  await page.locator(".tile").first().waitFor();
  const open = async (name) => {
    const id = name === "Overview" ? null : await page.evaluate(async (name) => {
      const devices = await (await fetch("/api/v1/devices", {
        headers: { Authorization: "Bearer " + localStorage.getItem("penatia.token") },
      })).json();
      return devices.devices.find((d) => d.name.startsWith(name)).id;
    }, name);
    await page.evaluate((id) => (location.hash = id ? `#/devices/${id}` : "#/"), id);
    // The old device can still have matching trends until hashchange renders.
    await page.locator("main h1").filter({ hasText: name }).waitFor();
  };
  console.log(await page.locator("main").innerText());
  await capture("overview", desktop);
  await capture("overview-phone", phone);
  await page.setViewportSize(desktop); // hover tooltips do not exist at phone width
  if (owner) {
    await open("Daikin remote");
    await page.locator(".climate .line").first().waitFor();
    await page.locator(".ac").waitFor();
    assert.equal(await page.locator(".climate-strips .strip").count(), 2, "climate history uses two aligned strips");
    assert.match(await page.locator(".readouts").innerText(), /\d+\.\d/);
    assert.match(await page.locator(".status").first().innerText(), /Online/);
    assert.equal(await page.locator(".ac button:disabled").count(), 0);
    console.log((await page.locator("main").innerText()).slice(0, 420));
    await capture("phone", phone);
    await capture("dashboard", desktop);
    await page.locator(".climate .strip-plot svg .hit").first().hover();
    await page.locator(".climate .tooltip").getByText(/Average of/).waitFor();
    assert.match(await page.locator(".climate .tooltip-time").innerText(), /\d{2}:\d{2}:\d{2}–\d{2}:\d{2}:\d{2}/);
    await capture("dashboard-crosshair", desktop);
    await page.locator(".climate .strip-plot svg .hit").first().click();
    await page.locator(".toolbar-live.desktop-live").waitFor();
    await page.locator(".toolbar-live.desktop-live").click();
    // R2-05: Daikin phone taps at 10%, 50%, 90% keep scrollWidth <= innerWidth with in-flow panel.
    await page.setViewportSize(phone);
    await page.waitForTimeout(350);
    const ch = page.locator(".climate .strip-plot svg .hit").first();
    await ch.scrollIntoViewIfNeeded();
    const cb = await ch.boundingBox();
    for (const frac of [0.1, 0.5, 0.9]) {
      await page.mouse.click(cb.x + cb.width * frac, cb.y + cb.height / 2);
      await page.locator(".inspect-panel").waitFor();
      assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, `daikin phone overflow at ${frac}`);
      assert.equal(await page.locator(".tooltip:visible").count(), 0);
    }
    await page.locator(".inspect-panel .toolbar-live").click();
    await page.setViewportSize(desktop);
    await page.getByRole("button", { name: "24 hours" }).click();
    await page.locator(".climate .line").first().waitFor();
    await capture("dashboard-24h", desktop);
    await page.getByRole("button", { name: "1 hour" }).click();
  }
  if (owner) await open("Overview");
  const tile = page.locator(".tile").filter({ hasText: computer.name });
  await tile.waitFor();
  assert.deepEqual(await tile.locator("dd").allTextContents(), ["37%", "54%", "96% used", "5"]);
  assert.match(await tile.locator(".verdict").innerText(), /Disk 96% full[^·]*·[^·]*Swap 81% in use[^·]*·[^·]*5 min load 1\.0× cores/);
  // R2-01 controlled reproduction: Render node (10% -> exact 5m at 85%) shows 85% warning on Overview, rail, switcher & all range tabs.
  await page.locator(".attention").getByText(/Render node — CPU 85% over 5 min/).waitFor();
  assert.match(await page.locator(".page-title").innerText(), /needs? attention/);
  // Hysteresis: disk stepping from 96% (Critical) to 94.5% stays Critical until below 94%.
  const diskFreeCap = computer.endpoints[3].capabilities.find((c) => c.id === "x.host.disk-free");
  const diskUsedCap = computer.endpoints[3].capabilities.find((c) => c.id === "x.host.disk-used");
  diskFreeCap.value = 54.7e9; // 94.5% used (in 94..95% deadband)
  diskUsedCap.value = 939.9e9;
  await tile.locator(".verdict").getByText(/Disk 9[45]% full/).waitFor({ timeout: 9000 });
  assert.match(await tile.locator(".verdict").innerText(), /Under pressure[\s\S]*Disk 9[45]% full\s*\(Critical\)/);
  // Restore to 96% for the rest of the checks.
  diskFreeCap.value = 40e9;
  diskUsedCap.value = 954.6e9;
  await tile.locator(".verdict").getByText(/Disk 96% full/).waitFor({ timeout: 9000 });

  // R3-03: 9% now with 85% 5m avg keeps "9%" neutral and puts ▲ High on "5m avg 85%" on BOTH Overview and Detail.
  hotCpuHost.endpoints[0].capabilities[0].value = 9.0;
  const hotTile = page.locator(".tile").filter({ hasText: hotCpuHost.name });
  await hotTile.locator("dd").first().filter({ hasText: "9%" }).waitFor({ timeout: 7000 });
  assert.doesNotMatch(await hotTile.locator("dt").first().innerText(), /High/, "R3-03: Overview CPU header must not carry High badge for 5m avg");
  assert.match(await hotTile.locator(".host-cells > div").first().innerText(), /9%[\s\S]*5m avg 85%\s*▲ High/);

  // R3-01: Hold computer's 30-bucket CPU health request open; hotCpuHost must keep fetching ~every 10 s, stay High, and respond to changes.
  stallHostId = computer.id;
  const hotBefore = healthFetches[hotCpuHost.id];
  await page.waitForTimeout(22_000);
  assert(healthFetches[hotCpuHost.id] >= hotBefore + 2, `R3-01: healthy host must keep polling while sibling stalls (${hotBefore} -> ${healthFetches[hotCpuHost.id]})`);
  assert.match(await page.locator(".attention").innerText(), /Render node — CPU 85% over 5 min/);
  // Responsive host still reacts to CPU recovery while sibling remains stalled.
  setHotCpuMode("recovered20");
  await page.waitForTimeout(11_000);
  assert.doesNotMatch(await page.locator(".attention").innerText(), /Render node — CPU 85%/);
  setHotCpuMode("step85");
  await page.locator(".attention").getByText(/Render node — CPU 85% over 5 min/).waitFor({ timeout: 14_000 });
  // Release computer and reverse: stall hotCpuHost while computer keeps fetching, then verify recovery without navigation.
  stallHostId = null;
  await releaseHeld();
  stallHostId = hotCpuHost.id;
  const compBefore = healthFetches[computer.id];
  await page.waitForTimeout(12_000);
  assert(healthFetches[computer.id] >= compBefore + 1, "R3-01 reverse: computer must keep polling while hotCpuHost stalls");
  stallHostId = null;
  await releaseHeld();
  await page.locator(".attention").getByText(/Render node — CPU 85% over 5 min/).waitFor({ timeout: 14_000 });

  // R2-01 + R3-03: Render node keeps identical 85% warning across 15m, 1h, 24h tabs, and neutral "9% now" on Detail.
  await open(hotCpuHost.name);
  await page.locator(".verdict").getByText(/CPU 85% over 5 min/).waitFor();
  assert.doesNotMatch(await page.locator(".summary-tile").first().locator(".summary-head").innerText(), /High/);
  assert.equal(await page.locator(".summary-tile").first().locator(".summary-value.level-ok").count(), 1, "R3-03: 9% now must remain neutral");
  assert.match(await page.locator(".summary-tile").first().innerText(), /9%\s*now[\s\S]*5m avg 85%\s*▲ High/);
  assert.match(await page.locator(".page-title").innerText(), /Intel Core i5-13420H · 8 cores/);
  assert.doesNotMatch(await page.locator("#chart-disk").innerText(), /APFS/);
  for (const r of ["15 min", "24 hours", "1 hour"]) {
    await page.getByRole("button", { name: r }).click();
    await page.waitForTimeout(350);
    assert.match(await page.locator(".verdict").innerText(), /CPU 85% over 5 min \(High\)/, `R2-01 failed on ${r}`);
  }
  // R3-03 reverse: short 99% spike after a quiet 5 min keeps 99% neutral and triggers no alarm.
  setHotCpuMode("recovered20");
  hotCpuHost.endpoints[0].capabilities[0].value = 99.0;
  await page.locator(".healthy").getByText(/Healthy/).waitFor({ timeout: 14_000 });
  assert.equal(await page.locator(".verdict").count(), 0);
  assert.equal(await page.locator(".summary-tile").first().locator(".summary-value.level-ok").count(), 1);
  assert.match(await page.locator(".summary-tile").first().innerText(), /99%\s*now[\s\S]*5m avg 20%/);
  // R2-01: Partial 2-min coverage suppresses 5-min warning AND refuses "Healthy"; recovery clears warning & shows Healthy.
  setHotCpuMode("partial2m");
  await page.locator(".summary-tile").first().getByText(/Partial · 2 min/).waitFor({ timeout: 14000 });
  assert.equal(await page.locator(".verdict").count(), 0);
  assert.equal(await page.locator(".healthy").count(), 0, "partial CPU coverage must not claim Healthy");
  setHotCpuMode("recovered20");
  hotCpuHost.endpoints[0].capabilities[0].value = 20.0;
  await page.locator(".healthy").getByText(/Healthy/).waitFor({ timeout: 14000 });
  setHotCpuMode("step85");
  hotCpuHost.endpoints[0].capabilities[0].value = 85.0;

  await open(computer.name);
  await page.locator(".timechart .line").first().waitFor();
  const host = await page.locator("main").innerText();
  assert.equal(await page.locator(".summary-tile").count(), 5);
  assert.equal(await page.locator(".chart-panel").count(), 6);
  assert.equal(await page.locator(".generic-controls").count(), 0);
  assert.equal(await page.locator(".endpoint").count(), 0, "every host reading is in the host view");
  assert.match(await page.locator(".verdict").innerText(), /Under pressure[\s\S]*Disk 96% full \(Critical\)[\s\S]*Swap 81% in use \(Critical\)[\s\S]*5 min load 1\.0× cores \(High\)/);
  assert.match(host, /Example CPU · 8 cores · 32\sGiB RAM · 995\sGB disk · Linux \(Example 12\)/);
  assert.match(host, /17\.4\sGiB of 32\.0\sGiB/);
  assert.match(host, /5m load 1\.0× of 8 cores/);
  // R2-02: RAM tile header must NOT claim Critical (only Swap line is Critical).
  assert.doesNotMatch(await page.locator(".summary-tile").nth(1).locator(".summary-head").innerText(), /Critical/);
  assert.match(await page.locator(".summary-tile").nth(1).innerText(), /Swap 81%[\s\S]*Critical/);
  // R2-02: CPU tile header must NOT claim High (only 5m load line is High).
  assert.doesNotMatch(await page.locator(".summary-tile").first().locator(".summary-head").innerText(), /High/);
  assert.match(host, /↓ 1\.36\sMB\/s/);
  assert.match(host, /Disk read 1\.00\sMB\/s/, "the prefix is chosen after rounding");
  assert.match(host, /40\.0\sGB available/);
  assert.match(host, /Top-level coding CLIs/);
  assert.match(host, /Agent CLIs\s+5/);
  assert.match(host, /Codex\s+3/);
  assert.match(host, /Not running: Aider, Gemini/);
  assert.doesNotMatch(host, /Endpoint \d|Reported ·/);
  assert.equal(await page.locator("#chart-cpu .rule-key").textContent(), "8 cores");
  assert.equal(await page.locator("#chart-cpu .rule line").count(), 1);
  assert.equal(await page.locator("#chart-cpu .rule text").count(), 0, "R3-07: reference labels live in legend, never overlapping data");
  // R2-03: Chart legends show "Now" when live.
  assert.match(await page.locator("#chart-cpu .legend-basis").first().innerText(), /Now/);
  // R4-05: On transient desktop hover, show "Click to pin" and do not render unreachable "More readings" button until pinned.
  await page.locator("#chart-cpu .chart").first().hover();
  await page.locator(".tooltip").getByText(/Average of/).waitFor();
  assert.match(await page.locator(".toolbar").innerText(), /CPU\s+\d+\.\d%[\s\S]*Load 5m[\s\S]*reading/);
  assert.equal(await page.locator(".toolbar-more:visible").count(), 0, "R4-05: More readings must not appear on transient hover");
  assert.match(await page.locator(".toolbar-pin-hint").innerText(), /Click to pin/);
  assert.equal(await page.locator(".marker").count() >= 6, true, "one cursor across every chart");
  // R2-04: Pin survives refresh unchanged & paused banner stays visible while pinned; desktop tooltip hides on pin so plot stays clear.
  await page.locator("#chart-cpu .chart").first().click();
  await page.mouse.move(0, 0);
  await page.locator(".toolbar-live.desktop-live").waitFor();
  assert.equal(await page.locator(".tooltip").count(), 0, "pinned desktop chart must not obscure plot with floating tooltip");
  // R3-04: Desktop "More readings" button opens correlated readings tray with zero clipping.
  await page.locator(".toolbar-more").first().click();
  await page.locator(".inspect-more").getByText(/Agent CLIs/).waitFor();
  assert.match(await page.locator(".inspect-more").innerText(), /Disk \/ available/);
  await page.locator(".toolbar-more").first().click();
  const pinnedReadoutBefore = await page.locator(".toolbar-inspect-desktop").innerText();
  computerShift = 15;
  await page.waitForTimeout(10500);
  assert.equal(await page.locator(".toolbar-inspect-desktop").innerText(), pinnedReadoutBefore, "pinned interval must not drift on refresh");
  computerShift = 0;
  failComputerTelemetry = true;
  await page.locator(".toolbar-paused").getByText(/History paused/).waitFor({ timeout: 13000 });
  failComputerTelemetry = false;
  await page.keyboard.press("ArrowLeft");
  await page.locator(".toolbar-live.desktop-live").click();
  assert.equal(await page.locator(".tooltip").count(), 0);
  // R2-04: Clicking empty region at left edge shows "No readings" with visible Back to live exit.
  const cpuHit = page.locator("#chart-cpu .chart svg .hit").first();
  const cpuBox = await cpuHit.boundingBox();
  await page.mouse.click(cpuBox.x + 2, cpuBox.y + cpuBox.height / 2);
  await page.locator(".toolbar-inspect-desktop").getByText(/No readings for \d/).waitFor();
  await page.locator(".toolbar-live.desktop-live").click();

  // R3-04 + R4-03: Unequal sample counts (CPU n=5, Network RX n=2 / TX n=4, Disk R n=3 / W n=6, Disk free n=3) at 1440, 1024, and 390.
  unequalNetworkSamples = true;
  await page.getByRole("button", { name: "15 min" }).click();
  await page.waitForTimeout(450);
  // R4-03: Desktop hover tooltips report per-series counts when series disagree (never contradicting the toolbar).
  for (const [sel, expectedNote] of [
    ["#chart-network .chart", /Receive: 2 · Send: 4 readings/],
    ["#chart-io .chart", /Read: 3 · Write: 6 readings/],
  ]) {
    const ch = page.locator(sel).first();
    await ch.scrollIntoViewIfNeeded();
    await ch.hover();
    await page.locator(`${sel} .tooltip`).waitFor();
    assert.match(await page.locator(`${sel} .tooltip-note`).innerText(), expectedNote, `R4-03 tooltip mismatch on ${sel}`);
    await page.mouse.move(0, 0);
  }
  for (const vp of [desktop, { width: 1024, height: 768 }, phone]) {
    await page.setViewportSize(vp);
    await page.waitForTimeout(300);
    const netHit = page.locator("#chart-network .chart svg .hit").first();
    await netHit.scrollIntoViewIfNeeded();
    const nb = await netHit.boundingBox();
    await page.mouse.click(nb.x + nb.width * 0.5, nb.y + nb.height / 2);
    const readout = vp.width < 768 ? page.locator(".inspect-panel") : page.locator(".toolbar-inspect-desktop");
    await readout.waitFor();
    const netText = await readout.innerText();
    assert.match(netText, /Receive[\s\S]*2\.40\s*MB\/s[\s\S]*Send[\s\S]*95\.0\s*kB\/s/, `R3-04 network lead failed at ${vp.width}`);
    assert.match(netText, /↓ 2 · ↑ 4 readings/, `R3-04 must report paired network sample counts (2 / 4, not CPU's 5) at ${vp.width}`);
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
    const diskHit = page.locator("#chart-disk .chart svg .hit").first();
    await diskHit.scrollIntoViewIfNeeded();
    const db = await diskHit.boundingBox();
    await page.mouse.click(db.x + db.width * 0.5, db.y + db.height / 2);
    const diskText = await readout.innerText();
    assert.match(diskText, /Disk \/ available[\s\S]*40\.0\s*GB/, `R3-04 disk pin value failed at ${vp.width}: ${diskText}`);
    assert.match(diskText, /3 readings/, `R3-04 disk pin sample count failed at ${vp.width}: ${diskText}`);
    await page.locator(vp.width < 768 ? ".inspect-panel .toolbar-live" : ".toolbar-live.desktop-live").click();
  }
  unequalNetworkSamples = false;
  await page.setViewportSize(desktop);

  // R3-05: All-zero agent counts show inspectable baseline + "No Agent CLIs ran in this range." (not "No readings").
  zeroAgentsMode = true;
  const savedAgentVals = computer.endpoints[4].capabilities.map((c) => [c, c.value]);
  for (const [c] of savedAgentVals) c.value = 0;
  await page.getByRole("button", { name: "1 hour" }).click();
  await page.locator("#chart-agents").getByText("No Agent CLIs ran in this range.").waitFor({ timeout: 7000 });
  assert.equal(await page.locator("#chart-agents .chart-empty").count(), 0, "R3-05 must not show missing-history empty state for observed zeros");
  zeroAgentsMode = false;
  for (const [c, v] of savedAgentVals) c.value = v;

  // R3-06 & R3-07: Sparse 24h view shows readable "History starts", legend rule keys, and "Partial · through" on open rightmost bucket.
  setSparseDayMode(true);
  await page.getByRole("button", { name: "24 hours" }).click();
  await page.locator("#chart-memory .no-history text").first().waitFor({ timeout: 7000 });
  assert.match(await page.locator("#chart-memory .no-history text").first().textContent(), /History starts/);
  assert.equal(await page.locator("#chart-memory .rule text").count(), 0);
  const cpuHit24 = page.locator("#chart-cpu .chart svg .hit").first();
  await cpuHit24.scrollIntoViewIfNeeded();
  await page.waitForTimeout(200);
  const box24 = await cpuHit24.boundingBox();
  // On 24h (240 buckets across ~440px, ~1.8px/bucket), click the rightmost open bucket (-0.5px from right edge).
  await page.mouse.click(box24.x + box24.width - 0.5, box24.y + box24.height / 2);
  await page.locator(".toolbar-inspect-desktop").getByText(/Partial · through/).waitFor();
  await page.locator(".toolbar-live.desktop-live").click();
  setSparseDayMode(false);
  await page.getByRole("button", { name: "1 hour" }).click();
  await page.waitForTimeout(400);

  await capture("host", desktop);
  await capture("host-phone", phone);
  // R2-05: Phone taps at 10%, 50%, 90% keep scrollWidth <= innerWidth, use bottom dock, no floating tooltip, 44px Back to live.
  await page.setViewportSize(phone);
  await page.waitForTimeout(400);
  for (const sel of ["#chart-cpu .chart svg .hit", "#chart-network .chart svg .hit"]) {
    const hit = page.locator(sel).first();
    await hit.scrollIntoViewIfNeeded();
    const box = await hit.boundingBox();
    for (const frac of [0.1, 0.5, 0.9]) {
      await page.mouse.click(box.x + box.width * frac, box.y + box.height / 2);
      await page.locator(".inspect-panel").waitFor();
      assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, `phone overflow at ${sel} ${frac}`);
      assert.equal(await page.locator(".tooltip:visible").count(), 0, "no floating tooltip on phone");
      const liveBtn = await page.locator(".inspect-panel .toolbar-live").boundingBox();
      assert(liveBtn && liveBtn.height >= 44, "Back to live must be >= 44px on phone");
    }
    await page.locator(".inspect-panel .toolbar-live").click();
  }

  // R3-02: Real touch emulation at 390x844 — jump from CPU summary tile, tap all 5 y-positions (including former cancel band 252/260/270), verify pin holds & plot stays uncovered, swipe scrolls without pinning.
  {
    const touchCtx = await browser.newContext({ viewport: phone, hasTouch: true, isMobile: true });
    const tpage = await touchCtx.newPage();
    tpage.setDefaultTimeout(12000);
    await tpage.route("**/api/v1/**", async (route) => {
      const req = route.request();
      const { pathname, searchParams } = new URL(req.url());
      if (pathname.endsWith("/devices")) {
        const devices = owner ? (await (await route.fetch()).json()).devices : [];
        return route.fulfill({ json: { devices: [...devices, fixture, computer] } });
      }
      if (pathname.endsWith(`/${computer.id}/telemetry`)) return route.fulfill({ json: history(searchParams, computer) });
      return owner ? route.continue() : route.abort();
    });
    await tpage.goto(owner ? "http://127.0.0.1:18080/" : process.env.PENATIA_FIXTURE_URL || "http://127.0.0.1:18080/");
    await tpage.locator("#token").fill(owner || "fixture");
    await tpage.getByRole("button", { name: "Connect to gateway" }).click();
    await tpage.locator(".tile").filter({ hasText: computer.name }).click();
    await tpage.locator("#chart-cpu .line").first().waitFor();
    await tpage.locator(".summary-tile").first().tap();
    await tpage.waitForTimeout(700);
    const toolbarBefore = await tpage.locator(".toolbar-wrap").boundingBox();
    const hitBox = await tpage.locator("#chart-cpu .chart svg .hit").first().boundingBox();
    assert(hitBox && toolbarBefore, "CPU hit box and toolbar must exist on phone");
    const testYs = [215, 252, 260, 270, 315].filter((y) => y >= hitBox.y + 4 && y <= hitBox.y + hitBox.height - 4);
    if (testYs.length < 3) testYs.push(hitBox.y + 12, hitBox.y + hitBox.height / 2, hitBox.y + hitBox.height - 12);
    for (const y of testYs) {
      await tpage.touchscreen.tap(Math.round(hitBox.x + hitBox.width * 0.5), Math.round(y));
      await tpage.waitForTimeout(550);
      assert.equal(await tpage.locator(".inspect-panel").isVisible(), true, `R3-02: pin must hold after tap at y=${y}`);
      const toolbarAfter = await tpage.locator(".toolbar-wrap").boundingBox();
      assert(Math.abs(toolbarAfter.height - toolbarBefore.height) <= 4, `R3-02: sticky toolbar must not grow on tap (${toolbarBefore.height} -> ${toolbarAfter.height})`);
      const dockBox = await tpage.locator(".inspect-panel").boundingBox();
      assert(dockBox.y >= hitBox.y + hitBox.height, `R3-02: bottom dock (y=${dockBox.y}) must not cover CPU plot bottom (${hitBox.y + hitBox.height})`);
      await tpage.locator(".inspect-panel .toolbar-live").tap();
      await tpage.waitForTimeout(200);
      assert.equal(await tpage.locator(".inspect-panel").count(), 0, `R3-02: Back to live must unpin after y=${y}`);
    }
    // Vertical drag/swipe over the chart must scroll without pinning.
    const cdp = await touchCtx.newCDPSession(tpage);
    const sx = Math.round(hitBox.x + hitBox.width * 0.5);
    const sy = Math.round(hitBox.y + hitBox.height * 0.6);
    await cdp.send("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: [{ x: sx, y: sy, id: 1 }] });
    for (let step = 1; step <= 6; step++) {
      await cdp.send("Input.dispatchTouchEvent", { type: "touchMove", touchPoints: [{ x: sx, y: sy - step * 25, id: 1 }] });
      await tpage.waitForTimeout(20);
    }
    await cdp.send("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
    await tpage.waitForTimeout(250);
    assert.equal(await tpage.locator(".inspect-panel").count(), 0, "R3-02: vertical swipe must scroll without pinning");
    // R4-01: Single low tap over dock button positions ((138,805) = More readings, (270,810) = Back to live) must keep More collapsed, keep pin active, and scroll plot clear of dock.
    for (const chartId of ["network", "cpu", "io"]) {
      const plotEl = tpage.locator(`[data-chart-id="${chartId}"]`).first();
      await plotEl.evaluate((el) => {
        const rect = el.getBoundingClientRect();
        // Position the plot right at the bottom band (y ~ 695..831) matching Astra R4-01.
        window.scrollBy(0, rect.bottom - 830);
      });
      await tpage.waitForTimeout(200);
      const lowHit = tpage.locator(`[data-chart-id="${chartId}"] svg .hit`).first();
      const lb = await lowHit.boundingBox();
      assert(lb && lb.y + lb.height >= 760, `R4-01 setup failed to place ${chartId} in bottom band`);
      // Tap over More readings button x=138, y inside plot bottom band (805 clamped to hit box)
      const tapY = Math.min(Math.round(lb.y + lb.height - 8), 805);
      await tpage.touchscreen.tap(138, tapY);
      await tpage.waitForTimeout(550);
      assert.equal(await tpage.locator(".inspect-panel").isVisible(), true, `R4-01: ${chartId} low tap at (138,${tapY}) must pin`);
      assert.equal(await tpage.locator(".inspect-more-dock").count(), 0, `R4-01: ${chartId} single low tap must NOT open More readings`);
      const afterPlot = await tpage.locator(`[data-chart-id="${chartId}"]`).first().boundingBox();
      const afterDock = await tpage.locator(".inspect-panel").boundingBox();
      const afterTb = await tpage.locator(".toolbar-wrap").boundingBox();
      assert(afterPlot.y + afterPlot.height <= afterDock.y + 1, `R4-01: ${chartId} plot (${Math.round(afterPlot.y + afterPlot.height)}) must stay visible above dock (${Math.round(afterDock.y)})`);
      assert(afterPlot.y >= afterTb.y + afterTb.height - 1, `R4-01: ${chartId} plot top must stay below sticky toolbar`);
      // Deliberate second tap on More readings opens it, and Back to live exits cleanly.
      await tpage.locator(".inspect-panel .toolbar-more").tap();
      await tpage.locator(".inspect-more-dock").waitFor();
      await tpage.locator(".inspect-panel .toolbar-live").tap();
      await tpage.waitForTimeout(200);
      assert.equal(await tpage.locator(".inspect-panel").count(), 0);
      // Also test low tap over Back to live x=270.
      await plotEl.evaluate((el) => {
        const rect = el.getBoundingClientRect();
        window.scrollBy(0, rect.bottom - 830);
      });
      await tpage.waitForTimeout(200);
      const lb2 = await lowHit.boundingBox();
      const tapY2 = Math.min(Math.round(lb2.y + lb2.height - 8), 810);
      await tpage.touchscreen.tap(270, tapY2);
      await tpage.waitForTimeout(550);
      assert.equal(await tpage.locator(".inspect-panel").isVisible(), true, `R4-01: ${chartId} low tap at (270,${tapY2}) must not self-cancel`);
      assert.equal(await tpage.locator(".inspect-more-dock").count(), 0);
      await tpage.locator(".inspect-panel .toolbar-live").tap();
      await tpage.waitForTimeout(200);
    }

    // R5-01: Manual scrolling while pinned must stay where released across clock ticks (never snap back to pinned plot).
    {
      const netPlot = tpage.locator('[data-chart-id="network"]').first();
      await netPlot.scrollIntoViewIfNeeded();
      await tpage.waitForTimeout(200);
      const nb = await tpage.locator('[data-chart-id="network"] svg .hit').first().boundingBox();
      await tpage.touchscreen.tap(Math.round(nb.x + nb.width * 0.5), Math.round(nb.y + nb.height * 0.5));
      await tpage.locator(".inspect-panel").waitFor();
      const pinnedLabel = await tpage.locator(".inspect-panel .inspect-time").innerText();
      // Swipe up twice (matching Astra R5-01) and verify scroll advances and holds across >2 clock ticks.
      const swipeUp = async () => {
        await cdp.send("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: [{ x: 181, y: 620, id: 2 }] });
        for (let step = 1; step <= 8; step++) {
          await cdp.send("Input.dispatchTouchEvent", { type: "touchMove", touchPoints: [{ x: 181, y: 620 - step * 55, id: 2 }] });
          await tpage.waitForTimeout(18);
        }
        await cdp.send("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
        await tpage.waitForTimeout(250);
      };
      const startY = await tpage.evaluate(() => window.scrollY);
      await swipeUp();
      await swipeUp();
      const releasedY = await tpage.evaluate(() => window.scrollY);
      assert(releasedY > startY + 250, `R5-01: pinned swipe must advance scroll (${startY} -> ${releasedY})`);
      await tpage.waitForTimeout(2600);
      const heldY = await tpage.evaluate(() => window.scrollY);
      assert(Math.abs(heldY - releasedY) <= 4, `R5-01: scroll snapped back across clock ticks (${releasedY} -> ${heldY})`);
      assert.equal(await tpage.locator(".inspect-panel").isVisible(), true, "R5-01: dock must persist during manual scroll");
      assert.equal(await tpage.locator(".inspect-panel .inspect-time").innerText(), pinnedLabel, "R5-01: pinned interval must persist");
      // Scroll back up to CPU and confirm it also stays put across clock ticks.
      await tpage.locator("#chart-cpu").scrollIntoViewIfNeeded();
      await tpage.waitForTimeout(200);
      const cpuY = await tpage.evaluate(() => window.scrollY);
      await tpage.waitForTimeout(2200);
      assert(Math.abs((await tpage.evaluate(() => window.scrollY)) - cpuY) <= 4, "R5-01: scrolled-to CPU view must stay put while Network stays pinned");
      await tpage.locator(".inspect-panel .toolbar-live").tap();
      await tpage.waitForTimeout(200);
    }

    // R4-02: Phone device picker must never overlap device name with long status ("Online · CPU history unavailable") at 390px or 320px.
    for (const width of [390, 320]) {
      await tpage.setViewportSize({ width, height: 844 });
      await tpage.evaluate(() => window.scrollTo(0, 0));
      await tpage.locator(".switcher summary").tap();
      await tpage.locator(".switcher-list").waitFor();
      const overlaps = await tpage.locator(".switcher-list a").evaluateAll((links) =>
        links.filter((a) => {
          const name = a.querySelector(".switcher-item-name")?.getBoundingClientRect();
          const status = a.querySelector(".switcher-item-status")?.getBoundingClientRect();
          if (!name || !status) return true;
          const horizOverlap = name.left < status.right && status.left < name.right;
          const vertOverlap = name.top < status.bottom - 1 && status.top < name.bottom - 1;
          return horizOverlap && vertOverlap;
        }).length,
      );
      assert.equal(overlaps, 0, `R4-02: phone picker overlapped name and status at ${width}px`);
      await tpage.locator(".switcher summary").tap();
    }
    await tpage.setViewportSize(phone);

    if (owner) {
      await tpage.evaluate(() => (location.hash = "#/"));
      await tpage.locator(".tile").filter({ hasText: "Daikin remote" }).tap();
      await tpage.locator(".climate .line").first().waitFor();
      const chHit = tpage.locator(".climate .strip-plot svg .hit").first();
      await chHit.scrollIntoViewIfNeeded();
      await tpage.waitForTimeout(300);
      const chBox = await chHit.boundingBox();
      await tpage.touchscreen.tap(Math.round(chBox.x + chBox.width * 0.5), Math.round(chBox.y + chBox.height * 0.5));
      await tpage.waitForTimeout(550);
      assert.equal(await tpage.locator(".inspect-panel").isVisible(), true, "R3-02: Daikin touch tap must hold pin");
      // R5-01 on climate history: manual scroll while pinned stays where released across clock ticks.
      await tpage.evaluate(() => window.scrollBy(0, 260));
      await tpage.waitForTimeout(150);
      const climReleasedY = await tpage.evaluate(() => window.scrollY);
      await tpage.waitForTimeout(2300);
      assert(Math.abs((await tpage.evaluate(() => window.scrollY)) - climReleasedY) <= 4, "R5-01: Daikin pinned scroll must stay put across clock ticks");
      assert.equal(await tpage.locator(".inspect-panel").isVisible(), true);
      await tpage.locator(".inspect-panel .toolbar-live").tap();
      await tpage.waitForTimeout(200);
      assert.equal(await tpage.locator(".inspect-panel").count(), 0, "R3-02: Daikin Back to live must unpin");
    }
    await touchCtx.close();
  }
  await page.setViewportSize(desktop);
  await capture("host-small", { width: 320, height: 720 });
  for (const c of computer.endpoints[0].capabilities) if (c.nullable) c.value = null;
  await page.getByText(/this agent does not report its CPU count yet/).waitFor();
  assert.equal(await page.locator("#chart-cpu .rule").count(), 0);
  assert.doesNotMatch(await page.locator(".verdict").innerText(), /× cores/);
  assert.doesNotMatch(await page.locator(".summary-tile").first().innerText(), /× of \d+ cores/);
  assert.doesNotMatch(await page.locator(".page-title").innerText(), /Example CPU|Linux \(Example 12\)/);
  console.log("Passed R2-01..R2-08, host identity, core reference, legacy fallback, verdict, tiles, charts, cursor, units and processes");
  await open(fixture.name);
  await page.locator(".trend .line").first().waitFor();
  assert.match(await page.locator("main").innerText(), /Recent commands/);
  assert.match(await page.locator(".activity").innerText(), /Checked /);
  assert.match(await page.locator(".activity .event-time").first().innerText(), /\d{2}:\d{2} · /);
  // Stale command log shows paused banner while preserving cached rows.
  failFixtureAudit = true;
  await page.locator(".activity .paused").getByText(/Command log paused · updated .* · retrying/).waitFor({ timeout: 13000 });
  assert.equal(await page.locator(".activity .event").count(), 1);
  failFixtureAudit = false;
  const trends = page.locator(".trend");
  assert.equal(await trends.count(), 2);
  assert.notEqual(await trends.first().innerText(), await trends.last().innerText());
  await capture("outlets", desktop);
  await capture("outlets-phone", phone);
  await capture("outlets-small", { width: 320, height: 640 });
  const panel = page.locator(".endpoint").last();
  await panel.getByRole("button", { name: "Stay off" }).click();
  await panel.locator("[aria-pressed=true]").filter({ hasText: "Stay off" }).waitFor();
  await panel.getByRole("button", { name: "Off", exact: true }).click();
  await panel.getByLabel("New Limit").fill("56");
  await panel.getByRole("button", { name: "Set", exact: true }).click();
  await panel.getByText("Limit command sent.").waitFor();
  assert.deepEqual(
    commands.map((c) => [c.device, c.endpoint, c.capability, c.value]),
    [
      [fixture.id, 8, "x.test.restore", 2],
      [fixture.id, 8, "0x0006/0x0000", false],
      [fixture.id, 8, "x.test.limit", 56],
    ],
  );
  fixture.endpoints[1].capabilities.push({
    id: "x.test.protection",
    type: "text",
    label: "Protection",
    value: "tripped",
    reported_at: Date.now(),
    fidelity: "reported",
    choices: [{ value: "tripped", label: "Overload", warning: true }],
  });
  fixture.availability = "unavailable";
  await page.getByText(/Device offline.*Controls are disabled/).waitFor();
  assert.equal(await page.locator("fieldset button:enabled").count(), 0);
  await capture("offline", phone);
  await open("Overview");
  await page.locator(".tile").filter({ hasText: "Offline" }).waitFor();
  await page.locator(".tile").getByText("Protection · Overload").waitFor();
  await page.locator(".attention").getByText(/Offline since .*Protection · Overload/).waitFor();
  await capture("offline-overview", desktop);
  fixture.availability = "available";
  fixture.endpoints[1].capabilities.pop();
  await open(fixture.name);
  await page.locator(".endpoint button:enabled").first().waitFor();
  mode = "many";
  await page.reload();
  // Reload keeps the device hash, but the new registry omits that device.
  await page.getByRole("heading", { name: "Device no longer visible" }).waitFor();
  await page.getByRole("link", { name: "Return to overview" }).click();
  await page.locator(".tile").nth(35).waitFor();
  await capture("many", { width: 320, height: 640 });
  mode = "empty";
  await page.reload();
  await page.getByText("No devices yet").waitFor();
  await capture("empty", desktop);
  await capture("empty-phone", phone);
  assert.deepEqual(errors, []);
  console.log("Passed fixture histories, typed commands, offline transition, 36 devices and empty registry");
}

/**
 * Penatia #4 tail-polling, compact-v1 + legacy wire, hidden-tab zero-traffic,
 * stalled range switch, pause/recovery, mini-trend isolation, late correction,
 * outside-window pin, and 1440/390 captures.
 */
async function runTail(browser) {
  fs.mkdirSync(out, { recursive: true });
  const baseUrl = process.env.PENATIA_FIXTURE_URL || "http://127.0.0.1:18080/";
  const page = await browser.newPage({ viewport: { width: 1440, height: 900 } });
  page.setDefaultTimeout(30000);
  const errors = [];
  page.on("pageerror", (e) => errors.push(e.message));

  const startTime = 1_800_000_000_000;
  await page.clock.install({ time: startTime });

  const calls = [];
  let inFlightMain = 0;
  let maxInFlightMain = 0;
  let inFlightMini = 0;
  let maxInFlightMini = 0;
  let stallMain = null;
  let delayMainMs = 0;
  let failMain = false;
  let failMini = false;
  let lateCorrection = false;
  let tailUseLegacy = false;
  let tailConolGap = false;
  let conolGapFrom = null;
  let openBoost = 0;
  let liveCpuValue = 37.18;
  let dropDiskFromRegistry = false;
  let dropDiskInTelemetry = false;

  const currentHostDevice = () => {
    const dev = structuredClone(conolHost);
    const cpuCap = dev.endpoints[0].capabilities.find((c) => c.id === "x.host.cpu-percent");
    if (cpuCap) cpuCap.value = liveCpuValue;
    if (dropDiskFromRegistry) {
      dev.endpoints[3].capabilities = dev.endpoints[3].capabilities.filter((c) => c.id !== "x.host.disk-free");
    }
    return dev;
  };

  const classify = (url) => {
    const u = new URL(url);
    const caps = (u.searchParams.get("capabilities") || "").split(",").filter(Boolean);
    const buckets = Number(u.searchParams.get("buckets"));
    const from = Number(u.searchParams.get("from"));
    const to = Number(u.searchParams.get("to"));
    const bucketMs = (to - from) / buckets;
    const isCpu = caps.length === 1 && caps[0] === "x.host.cpu-percent" && buckets === 30;
    const isMini = !isCpu && bucketMs === 60_000 && (buckets === 60 || buckets === 2);
    return {
      stream: isCpu ? "cpu" : isMini ? "mini" : "main",
      device: Number(/\/devices\/(\d+)\/telemetry/.exec(u.pathname)?.[1]),
      caps,
      from,
      to,
      buckets,
      bucketMs,
      format: u.searchParams.get("format"),
    };
  };

  // Absolute-time deterministic generator anchored to fixed epochs (never moving bounds).
  const makeAbsTelemetry = (info) => {
    const dev = currentHostDevice();
    const series = dev.endpoints.flatMap((e) =>
      e.capabilities
        .filter((c) => {
          if (dropDiskInTelemetry && c.id === "x.host.disk-free") return false;
          return info.caps.includes(c.id) && !c.writable && (typeof c.value === "number" || c.id.startsWith("x.conol."));
        })
        .map((c) => {
          const pts = [];
          for (let i = 0; i < info.buckets; i++) {
            const bStart = info.from + info.bucketMs * i;
            const bEnd = bStart + info.bucketMs;
            const t = bStart + Math.round(info.bucketMs * 0.5);
            const bucketSlot = Math.floor(bStart / info.bucketMs);
            // Fixed-epoch gap in oldest 3 buckets of initial 1h window.
            if (bStart >= startTime - 3_600_000 && bStart < startTime - 3_600_000 + 3 * info.bucketMs) continue;
            // Fixed-epoch Conol cross-scope gap (anchored to conolGapFrom, NOT moving info.to!).
            if (
              tailConolGap &&
              conolGapFrom !== null &&
              c.id.startsWith("x.conol.") &&
              !c.id.startsWith("x.conol.env0-") &&
              bStart >= conolGapFrom
            ) {
              continue;
            }
            let v = typeof c.value === "number" ? c.value : 2;
            if (c.id === "x.host.cpu-percent") {
              v = 35 + (((bucketSlot % 7) + 7) % 7) * 4;
              // Fixed-epoch late correction (10 buckets before startTime).
              if (lateCorrection && Math.abs(bStart - (startTime - 10 * 30_000)) < 1) {
                pts.push({ t, v: 88, min: 88, max: 88, n: 3 });
                continue;
              }
              // Open bucket freshness boost (strictly for buckets after startTime).
              if (openBoost > 0 && bEnd > startTime && bStart >= info.to - info.bucketMs) {
                const bv = 40 + openBoost;
                pts.push({ t, v: bv, min: bv, max: bv, n: 3 });
                continue;
              }
            } else if (c.id.startsWith("x.conol.env0-working") || c.id === "x.conol.working") {
              v = 3;
            } else if (c.id.startsWith("x.conol.env0-waiting") || c.id === "x.conol.waiting") {
              v = 1;
            }
            pts.push({ t, v, min: Math.max(0, v - 1), max: v + 1, n: 3 });
          }
          return { endpoint: e.number, capability: c.id, unit: c.unit, fidelity: "reported", points: pts };
        }),
    );
    const raw = { device: info.device, from: info.from, to: info.to, bucket_ms: info.bucketMs, series };
    if (tailUseLegacy || info.format !== "compact-v1") return raw;
    return {
      format: "compact-v1",
      ...raw,
      series: raw.series.map((s) => ({
        ...s,
        points: s.points.map((p) => [Math.round((p.t - raw.from) / raw.bucket_ms - 0.5), p.v, p.min, p.max, p.n]),
      })),
    };
  };

  await page.route("**/api/v1/**", async (route) => {
    const url = route.request().url();
    const u = new URL(url);
    if (u.pathname === "/api/v1/provisioning") return await route.fulfill({ json: { discovered: [], paired: [] } });
    if (u.pathname === "/api/v1/devices") return await route.fulfill({ json: { devices: [currentHostDevice()] } });
    if (u.pathname.endsWith("/telemetry")) {
      const info = classify(url);
      calls.push(info);
      if (info.stream === "main") {
        inFlightMain++;
        maxInFlightMain = Math.max(maxInFlightMain, inFlightMain);
        try {
          if (delayMainMs > 0) {
            const d = delayMainMs;
            delayMainMs = 0;
            await new Promise((r) => setTimeout(r, d));
          }
          if (stallMain) {
            const p = stallMain;
            stallMain = null;
            await p;
          }
          if (failMain) return await route.fulfill({ status: 503, json: { error: "telemetry unavailable" } });
          return await route.fulfill({ json: makeAbsTelemetry(info) });
        } finally {
          inFlightMain--;
        }
      }
      if (info.stream === "mini") {
        inFlightMini++;
        maxInFlightMini = Math.max(maxInFlightMini, inFlightMini);
        try {
          if (failMini) return await route.fulfill({ status: 503, json: { error: "mini unavailable" } });
          return await route.fulfill({ json: makeAbsTelemetry(info) });
        } finally {
          inFlightMini--;
        }
      }
      return await route.fulfill({ json: makeAbsTelemetry(info) });
    }
    return await route.fulfill({ status: 404, json: { error: "not found" } });
  });

  await page.goto(baseUrl);
  await page.locator("#token").fill("fixture");
  await page.getByRole("button", { name: "Connect to gateway" }).click();
  await page.evaluate((id) => (location.hash = `#/devices/${id}`), conolHost.id);
  await page.locator("#chart-cpu .line").first().waitFor();
  await page.clock.runFor(50);

  // 1. Initial main fetch is full compact-v1 (120 buckets for 1h) WITHOUT x.host.memory-percent;
  //    mini-trend fetch is full compact-v1 (60 buckets) WITH x.host.memory-percent.
  const firstMain = calls.find((c) => c.stream === "main");
  const firstMini = calls.find((c) => c.stream === "mini");
  assert(firstMain && firstMain.buckets === 120 && firstMain.format === "compact-v1", "initial main must be 120-bucket compact-v1");
  assert(!firstMain.caps.includes("x.host.memory-percent"), "main history must exclude HOST.memory");
  assert(firstMini && firstMini.buckets === 60 && firstMini.caps.includes("x.host.memory-percent"), "mini-trend must keep HOST.memory");

  // The clock jumps, but replies take real time, and a poll that finds the last one unanswered is skipped.
  const unanswered = new Set();
  const isTelemetry = (r) => new URL(r.url()).pathname.endsWith("/telemetry");
  page.on("request", (r) => isTelemetry(r) && unanswered.add(r));
  for (const event of ["requestfinished", "requestfailed"]) page.on(event, (r) => unanswered.delete(r));
  // Two turns of the page before and after: a request it has decided on is sent, and a reply it has read is shown.
  const turns = async () => {
    for (let i = 0; i < 2; i++) {
      await page.evaluate(() => new Promise((done) => {
        const channel = new MessageChannel();
        channel.port1.onmessage = done;
        channel.port2.postMessage(0);
      }));
    }
  };
  const settled = async () => {
    await turns();
    while (unanswered.size + inFlightMain + inFlightMini > 0) await new Promise((r) => setTimeout(r, 5));
    await turns();
  };
  const nextPoll = async () => {
    await page.clock.runFor(10_000);
    await settled();
  };
  const chooseRange = async (name) => {
    await page.getByRole("button", { name }).click();
    await page.clock.runFor(50);
    await settled();
  };

  // 2. 4 s live reading refresh + <= 12 s healthy tail refresh with observed openBoost value across 2+ boundaries on 1h.
  liveCpuValue = 61;
  await page.clock.runFor(4_000);
  await page.locator(".summary-row").getByText(/61%\s*now/).waitFor();
  liveCpuValue = 37.18;

  const beforeTails = calls.length;
  openBoost = 35; // 40 + 35 = 75% > baseline max 59%
  await page.clock.runFor(6_000); // reaches t=10s (<= 12s healthy refresh!)
  await page.locator("#chart-cpu").getByText(/max 75%/).waitFor();
  for (let i = 0; i < 6; i++) await nextPoll(); // crosses 2+ 30s boundaries
  const tailSlice = calls.slice(beforeTails).filter((c) => c.stream === "main");
  assert(tailSlice.length >= 6 && tailSlice.every((c) => c.buckets === 2), `expected 2-bucket tails on 1h, got ${tailSlice.map((c) => c.buckets)}`);
  assert.equal(maxInFlightMain, 1, "no duplicate in-flight main requests");
  assert.equal(maxInFlightMini, 1, "no duplicate in-flight mini requests");
  openBoost = 0;

  // 3. Mini-trend disappearance & recovery without pausing main history!
  const miniSvgBefore = await page.locator(".summary-row svg").count();
  assert(miniSvgBefore >= 2, `expected mini-trend SVGs before failure, got ${miniSvgBefore}`);
  failMini = true;
  await page.clock.runFor(30_000);
  await page.waitForFunction(() => document.querySelectorAll(".summary-row svg").length === 0);
  assert.equal(await page.locator(".toolbar-paused, .toolbar .paused").count(), 0, "mini-trend failure must not pause main history");
  failMini = false;
  await page.clock.runFor(30_000);
  await page.waitForFunction(() => document.querySelectorAll(".summary-row svg").length >= 2);

  // 4. Late historical correction reconciles at the 300s full resync!
  lateCorrection = true;
  const beforeResync = calls.length;
  for (let i = 0; i < 20; i++) await nextPoll();
  const resyncMains = calls.slice(beforeResync).filter((c) => c.stream === "main");
  assert(resyncMains.some((c) => c.buckets === 120), "expected 300s full resync on 1h");
  assert.match(await page.locator("#chart-cpu").innerText(), /max 88%/, "late historical correction must appear after 300s resync");
  lateCorrection = false;

  // 5. Two boundaries per range including 15m, 6h, and 24h (with observed openBoost on 6h)!
  await chooseRange("15 min");
  const before15m = calls.length;
  for (let i = 0; i < 3; i++) await nextPoll();
  const tails15m = calls.slice(before15m).filter((c) => c.stream === "main");
  assert(tails15m.length === 3 && tails15m.every((c) => c.buckets === 2 && c.bucketMs === 10_000), "15m must cross 2+ boundaries via 2-bucket tails");

  // 6h (120s buckets -> 250s crosses 2+ boundaries; assert changed openBoost value!)
  await chooseRange("6 hours");
  const before6h = calls.length;
  openBoost = 38; // 78%
  for (let i = 0; i < 25; i++) await nextPoll();
  const tails6h = calls.slice(before6h).filter((c) => c.stream === "main");
  assert(tails6h.length === 25 && tails6h.every((c) => c.buckets === 2 && c.bucketMs === 120_000), "6h must cross 2+ boundaries via 2-bucket tails");
  assert.match(await page.locator("#chart-cpu").innerText(), /max 78%/, "6h must observe changed open value via tail");
  openBoost = 0;

  // 6. Pin a bucket near the left edge on 15m, advance window past it -> "Outside current window" with frozen values + hidden marker!
  await chooseRange("15 min");
  const cpuHit = page.locator("#chart-cpu .chart svg .hit").first();
  await settled();
  await cpuHit.scrollIntoViewIfNeeded();
  const cpuBox = await cpuHit.boundingBox();
  await page.mouse.click(cpuBox.x + cpuBox.width * 0.05, cpuBox.y + cpuBox.height / 2);
  await page.locator(".toolbar-inspect-desktop").waitFor();
  for (let i = 0; i < 9; i++) await nextPoll();
  const pinnedOutside = await page.locator(".toolbar-inspect-desktop").innerText();
  assert.match(pinnedOutside, /Outside current window/, `expected Outside current window, got: ${pinnedOutside}`);
  assert.equal(await page.locator("#chart-cpu .crosshair").count(), 0, "crosshair must hide when pin is outside window");
  await page.screenshot({ path: `${out}/tail-outside-window-1440.png`, animations: "disabled" });
  await page.locator(".toolbar-live.desktop-live").click();
  await chooseRange("1 hour");

  // 7. Pause + recovery + CPU independence: while main fails with 503, 5m CPU health poller keeps running!
  failMain = true;
  const beforeFail = calls.length;
  await page.clock.runFor(10_000);
  await page.locator(".toolbar").getByText(/History paused · updated .* · retrying/).waitFor();
  assert.equal((await page.locator("#chart-cpu .line").count()) > 0, true, "last good chart stays visible while paused");
  const cpuWhileMainFailed = calls.slice(beforeFail).filter((c) => c.stream === "cpu");
  assert(cpuWhileMainFailed.length >= 1 && cpuWhileMainFailed.every((c) => c.buckets === 30), "5m CPU health must stay independent while main fails");
  await page.screenshot({ path: `${out}/tail-paused-1440.png`, animations: "disabled" });
  failMain = false;
  const beforeRec = calls.length;
  await page.clock.runFor(10_000);
  // The clock has sent the request; its reply still needs a moment of real time.
  await page.locator(".toolbar .paused").first().waitFor({ state: "detached", timeout: 5_000 });
  assert.equal(await page.locator(".toolbar .paused").count(), 0, "recovery full must clear pause banner");
  const recMain = calls.slice(beforeRec).find((c) => c.stream === "main");
  assert(recMain && recMain.buckets === 120, "recovery after error must fetch full window");

  // 8. Item 1 pin clearing tests:
  //    (a) Unchanged-schema frozen-pin control across visibility return -> pin preserved!
  const cpuHit2 = page.locator("#chart-cpu .chart svg .hit").first();
  await settled();
  await cpuHit2.scrollIntoViewIfNeeded();
  const cpuBox2 = await cpuHit2.boundingBox();
  await page.mouse.click(cpuBox2.x + cpuBox2.width * 0.5, cpuBox2.y + cpuBox2.height / 2);
  await page.locator(".toolbar-inspect-desktop").waitFor();
  const pinnedBeforeVis = await page.locator(".toolbar-inspect-desktop").innerText();
  await page.evaluate(() => {
    window.__hidden = true;
    Object.defineProperty(document, "hidden", { configurable: true, get: () => window.__hidden });
    document.dispatchEvent(new Event("visibilitychange"));
  });
  await page.clock.fastForward(10_000);
  await page.evaluate(() => {
    window.__hidden = false;
    document.dispatchEvent(new Event("visibilitychange"));
  });
  await page.clock.runFor(50);
  assert.equal(
    await page.locator(".toolbar-inspect-desktop").innerText(),
    pinnedBeforeVis,
    "unchanged-schema visibility return must preserve frozen pin",
  );

  //    (b) Same-key full dropping a series on visibility return -> pin MUST clear synchronously!
  dropDiskInTelemetry = true;
  await page.evaluate(() => {
    window.__hidden = true;
    document.dispatchEvent(new Event("visibilitychange"));
  });
  await page.clock.fastForward(5_000);
  await page.evaluate(() => {
    window.__hidden = false;
    document.dispatchEvent(new Event("visibilitychange"));
  });
  await page.clock.runFor(50);
  await page.locator(".toolbar-inspect-desktop").waitFor({ state: "detached", timeout: 5000 });
  assert.equal(await page.locator(".toolbar-inspect-desktop").count(), 0, "same-key full dropping series must clear desktop inspector");
  assert.equal(await page.locator("#chart-cpu .crosshair").count(), 0, "same-key full dropping series must clear crosshair");
  assert.equal(await page.locator(".inspect-panel").count(), 0, "same-key full dropping series must clear dock");
  dropDiskInTelemetry = false;
  // Trigger a clean full so disk series returns before registry-change test.
  await page.evaluate(() => {
    window.__hidden = true;
    document.dispatchEvent(new Event("visibilitychange"));
  });
  await page.clock.fastForward(1_000);
  await page.evaluate(() => {
    window.__hidden = false;
    document.dispatchEvent(new Event("visibilitychange"));
  });
  await page.clock.runFor(50);

  //    (c) Pinned series disappearing on registry change (membershipKey changes while resetCount stays 0) -> pin MUST clear!
  const diskHit = page.locator("#chart-disk .chart svg .hit").first();
  await settled();
  await diskHit.scrollIntoViewIfNeeded();
  const diskBox = await diskHit.boundingBox();
  await page.mouse.click(diskBox.x + diskBox.width * 0.5, diskBox.y + diskBox.height / 2);
  await page.locator(".toolbar-inspect-desktop").waitFor();
  dropDiskFromRegistry = true;
  await page.clock.runFor(4_500); // registry poll updates membershipKey
  await page.locator(".toolbar-inspect-desktop").waitFor({ state: "detached", timeout: 5_000 });
  assert.equal(await page.locator(".toolbar-inspect-desktop").count(), 0, "registry membership change must clear obsolete pin");
  assert.equal(await page.locator("#chart-cpu .crosshair").count(), 0, "registry membership change must clear crosshair");
  dropDiskFromRegistry = false;
  await page.clock.runFor(4_500);

  // 9. Item 2 stale recovery in browser (pinned): stall tail > 30 s -> stale warning + recovery full while pinned!
  const cpuHit3 = page.locator("#chart-cpu .chart svg .hit").first();
  await settled();
  await cpuHit3.scrollIntoViewIfNeeded();
  const cpuBox3 = await cpuHit3.boundingBox();
  await page.mouse.click(cpuBox3.x + cpuBox3.width * 0.5, cpuBox3.y + cpuBox3.height / 2);
  await page.locator(".toolbar-inspect-desktop").waitFor();
  const pinBeforeStale = await page.locator(".toolbar-inspect-desktop").innerText();
  let releaseDelayedTail;
  stallMain = new Promise((r) => (releaseDelayedTail = r));
  const beforeStale = calls.length;
  await page.clock.runFor(10_000); // dispatches stalled tail
  await page.clock.runFor(25_000); // crosses 3 * 10s stale deadline -> aborts tail, marks paused, dispatches recovery full!
  const staleMainCalls = calls.slice(beforeStale).filter((c) => c.stream === "main");
  assert(staleMainCalls.some((c) => c.buckets === 2), "expected stalled tail dispatch");
  assert(staleMainCalls.some((c) => c.buckets === 120), "expected forced recovery full after 30 s stale deadline");
  releaseDelayedTail();
  await page.clock.runFor(50);
  assert.equal(await page.locator(".toolbar .paused").count(), 0, "recovery full must clear stale warning");
  assert.equal(await page.locator(".toolbar-inspect-desktop").innerText(), pinBeforeStale, "unchanged-schema stale recovery must keep frozen pin");
  await page.locator(".toolbar-live.desktop-live").click();

  // 10. Hidden tab over 30 simulated minutes -> ZERO new telemetry requests; return -> 1 recovery full per active window!
  await page.evaluate(() => {
    window.__hidden = true;
    document.dispatchEvent(new Event("visibilitychange"));
  });
  const countWhenHidden = calls.length;
  for (let i = 0; i < 30; i++) await page.clock.fastForward(60_000);
  assert.equal(calls.length, countWhenHidden, `expected 0 telemetry requests while hidden, got ${calls.length - countWhenHidden}`);
  await page.evaluate(() => {
    window.__hidden = false;
    document.dispatchEvent(new Event("visibilitychange"));
  });
  await page.clock.runFor(50);
  const afterReturn = calls.slice(countWhenHidden);
  const returnMainFulls = afterReturn.filter((c) => c.stream === "main" && c.buckets === 120);
  const returnMiniFulls = afterReturn.filter((c) => c.stream === "mini" && c.buckets === 60);
  assert.equal(returnMainFulls.length, 1, "expected exactly 1 main recovery full on visibility return");
  assert.equal(returnMiniFulls.length, 1, "expected exactly 1 mini recovery full on visibility return");

  // 11. Range switch during stalled fetch + legacy wire response + 24h two boundaries + partial cutoff!
  let releaseStall;
  stallMain = new Promise((r) => (releaseStall = r));
  await page.getByRole("button", { name: "15 min" }).click();
  await page.clock.runFor(20);
  tailUseLegacy = true;
  await page.getByRole("button", { name: "24 hours" }).click();
  await page.clock.runFor(50);
  releaseStall();
  await page.clock.runFor(50);
  await page.locator(".toolbar-coverage").getByText(/6 min averages/).waitFor();
  // Advance across 2+ 24h boundaries (2 * 360s = 720s, stepping 730s = 73 ticks -> scheduled fulls + 2-bucket tails).
  const before24h = calls.length;
  for (let i = 0; i < 73; i++) await nextPoll();
  const calls24h = calls.slice(before24h).filter((c) => c.stream === "main");
  assert(calls24h.some((c) => c.buckets === 2 && c.bucketMs === 360_000), "expected 2-bucket tails on 24h");
  assert(calls24h.some((c) => c.buckets === 240 && c.bucketMs === 360_000), "expected 300s full resyncs on 24h");
  const box24 = await page.locator("#chart-cpu .chart svg .hit").first().boundingBox();
  await page.mouse.click(box24.x + box24.width - 1, box24.y + box24.height / 2);
  await page.locator(".toolbar-inspect-desktop").getByText(/Partial · through/).waitFor();
  await page.screenshot({ path: `${out}/tail-partial-24h-1440.png`, animations: "disabled" });
  await page.locator(".toolbar-live.desktop-live").click();
  tailUseLegacy = false;

  // 12. Fixed-epoch cross-scope Conol gap pin + phone 390x844 touch capture!
  const currentNow = await page.evaluate(() => Date.now());
  conolGapFrom = Math.floor(currentNow / 30_000) * 30_000 - 14 * 30_000;
  tailConolGap = true;
  await page.getByRole("button", { name: "1 hour" }).click();
  await page.clock.runFor(50);
  const conolPanel = page.locator("#chart-conol");
  await settled();
  await conolPanel.scrollIntoViewIfNeeded();
  const cHit = conolPanel.locator("svg .hit");
  const cBox = await cHit.boundingBox();
  await page.mouse.click(cBox.x + cBox.width * 0.96, cBox.y + cBox.height / 2);
  await page.locator(".toolbar-inspect-desktop").getByText(/No readings for/).waitFor();
  await conolPanel.getByRole("button", { name: "Production", exact: true }).click();
  await page.locator(".toolbar-inspect-desktop").getByText(/Production Working/).waitFor();
  await page.clock.runFor(10_000);
  await page.locator(".toolbar-inspect-desktop").getByText(/Production Working/).waitFor();
  await page.screenshot({ path: `${out}/tail-cross-scope-1440.png`, animations: "disabled" });
  await page.locator(".toolbar-live.desktop-live").click();

  // Touch phone 390x844 capture on gap pin + recovered history.
  const tctx = await browser.newContext({ viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true });
  const tpage = await tctx.newPage();
  tpage.setDefaultTimeout(30000);
  await tpage.route("**/api/v1/**", async (route) => {
    const u = new URL(route.request().url());
    if (u.pathname === "/api/v1/provisioning") return await route.fulfill({ json: { discovered: [], paired: [] } });
    if (u.pathname === "/api/v1/devices") return await route.fulfill({ json: { devices: [currentHostDevice()] } });
    if (u.pathname.endsWith("/telemetry")) return await route.fulfill({ json: makeAbsTelemetry(classify(route.request().url())) });
    return await route.fulfill({ status: 404, json: { error: "not found" } });
  });
  await tpage.goto(baseUrl);
  await tpage.locator("#token").fill("fixture");
  await tpage.getByRole("button", { name: "Connect to gateway" }).click();
  await tpage.evaluate((id) => (location.hash = `#/devices/${id}`), conolHost.id);
  await tpage.locator("#chart-cpu .line").first().waitFor();
  const pHit = tpage.locator("#chart-cpu .chart svg .hit").first();
  await settled();
  await pHit.scrollIntoViewIfNeeded();
  const pb = await pHit.boundingBox();
  await tpage.touchscreen.tap(Math.round(pb.x + pb.width * 0.5), Math.round(pb.y + pb.height / 2));
  await tpage.locator(".inspect-panel").waitFor();
  assert.equal(await tpage.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
  await tpage.screenshot({ path: `${out}/tail-phone-390.png`, animations: "disabled" });
  await tctx.close();

  assert.deepEqual(errors, []);
  await page.close();
  console.log(`Passed tail suite (${calls.length} telemetry requests, maxInFlight main=${maxInFlightMain} mini=${maxInFlightMini}, schema-pin-reset, stale-recovery, 15m/1h/6h/24h boundaries, 4s live, mini recovery, CPU independence, 1440+390)`);
}

/**
 * Penatia #4 Item 3: Measure the ACTUAL built UI's serialized UTF-8 telemetry bytes over [0, 1800 s)
 * on a paused fake clock with 2 online hosts (device 5 with real 20+14 membership, device 7 online),
 * plus climate detail (device 4 with both hosts' CPUs), dense gateway-precision absolute-time payloads,
 * strict request classification, and <= 4,500,000 B (150,000 B/min) gate on every case.
 */
async function runMountedByteBudget(browser) {
  const baseUrl = process.env.PENATIA_FIXTURE_URL || "http://127.0.0.1:18080/";
  const BUDGET_30M = 4_500_000;
  const RANGE_SPECS = [
    { key: "15m", buckets: 90, bucketMs: 10_000 },
    { key: "1h", buckets: 120, bucketMs: 30_000 },
    { key: "6h", buckets: 180, bucketMs: 120_000 },
    { key: "24h", buckets: 240, bucketMs: 360_000 },
  ];

  // Build host 5 with the EXACT 20 host + 14 Conol = 34 series membership.
  const makeHost5 = (withConol) => {
    const dev = structuredClone(conolHost);
    dev.id = 5;
    dev.name = "MacBook Pro";
    const extraAgents = ["cursor", "copilot", "opencode", "windsurf"].map((k) => ({
      ...fixture.endpoints[0].capabilities[0],
      id: `x.host.agents-${k}`,
      label: k[0].toUpperCase() + k.slice(1),
      value: 1,
      type: "int",
      unit: null,
    }));
    const ep5 = dev.endpoints[4];
    const baseHostAgents = ep5.capabilities.filter((c) => c.id.startsWith("x.host."));
    const conolCaps = withConol ? ep5.capabilities.filter((c) => c.id.startsWith("x.conol.")) : [];
    ep5.capabilities = [...baseHostAgents, ...extraAgents, ...conolCaps];
    // Include 16 drives (176 dynamic caps + static drive-scan) on endpoint 4 to verify
    // collapsed drive rows add zero automatic telemetry requests and stay within the 30-min budget.
    const ep4 = dev.endpoints[3];
    const nowMs = Date.now();
    const mkDriveCap = (id, type, value, unit = null) => ({
      ...fixture.endpoints[0].capabilities[0],
      id,
      label: null,
      type,
      unit,
      writable: false,
      nullable: true,
      can_set: false,
      value,
      reported: value,
      reported_at: nowMs,
    });
    ep4.capabilities.push(
      mkDriveCap("x.host.drive-scan", "text", JSON.stringify({ v: 1, state: "ok", n: 16, more: false })),
    );
    for (let i = 0; i < 16; i++) {
      const id = i.toString(16).padStart(12, "0");
      ep4.capabilities.push(
        mkDriveCap(
          `x.host.drive-${id}-info`,
          "text",
          JSON.stringify({
            v: 1,
            node: `sd${String.fromCharCode(97 + i)}`,
            model: `Storage HDD ${i}`,
            sn: `D0${i.toString(16).padStart(2, "0")}`,
            bus: "sata",
            kind: "hdd",
            cap: 8_001_563_222_016,
            state: "ok",
            src: "export",
            age: 3,
            mounts: [`/mnt/d${i}`],
          }),
        ),
        mkDriveCap(`x.host.drive-${id}-health`, "bool", true),
        mkDriveCap(`x.host.drive-${id}-temperature`, "float", 36 + (i % 6), "°C"),
        mkDriveCap(`x.host.drive-${id}-wear`, "int", i, "%"),
        mkDriveCap(`x.host.drive-${id}-reallocated`, "int", 0),
        mkDriveCap(`x.host.drive-${id}-pending`, "int", 0),
        mkDriveCap(`x.host.drive-${id}-uncorrectable`, "int", 0),
        mkDriveCap(`x.host.drive-${id}-media-errors`, "int", 0),
        mkDriveCap(`x.host.drive-${id}-critical-warning`, "int", 0),
        mkDriveCap(`x.host.drive-${id}-power-on-hours`, "int", 5000 + i * 100, "h"),
        mkDriveCap(`x.host.drive-${id}-written`, "float", 1_000_000_000_000, "B"),
      );
    }
    return dev;
  };
  const host7 = structuredClone(hotCpuHost);
  host7.id = 7;
  host7.name = "tony-minipc";
  const climate4 = {
    ...structuredClone(fixture),
    id: 4,
    name: "Daikin remote",
    plugin: "dev.conol.daikin-remote",
    endpoints: [
      {
        number: 2,
        label: "Room sensor",
        device_type: 0x0302,
        capabilities: [
          ["0x0402/0x0000", "Temperature", 24.6, "°C"],
          ["0x0405/0x0000", "Humidity", 52.4, "%"],
          ["0x0403/0x0000", "Pressure", 1013.2, "hPa"],
        ].map(([id, label, value, unit]) => ({
          ...fixture.endpoints[0].capabilities[0],
          id,
          label,
          value,
          unit,
          type: "float",
          writable: false,
          can_set: false,
        })),
      },
    ],
  };

  const makeDenseGatewayPayload = (dev, from, to, buckets, requestedCaps, format) => {
    const bucketMs = (to - from) / buckets;
    const capSet = new Set(requestedCaps);
    const series = dev.endpoints.flatMap((e) =>
      e.capabilities
        .filter((c) => capSet.has(c.id) && !c.writable && (typeof c.value === "number" || c.id.startsWith("x.conol.")))
        .map((c, sIdx) => {
          const isConol = c.id.startsWith("x.conol.");
          const isCount = isConol || c.id.startsWith("x.host.agents");
          const isBytes = c.id.includes("memory-used") || c.id.includes("swap-used") || c.id.includes("disk-free");
          const points = [];
          for (let i = 0; i < buckets; i++) {
            const bStart = from + i * bucketMs;
            const slot = Math.abs(Math.floor(bStart / bucketMs));
            let s1, s2, s3;
            if (isCount) {
              const b = (slot + sIdx) % 4;
              s1 = b;
              s2 = b + ((slot + sIdx) % 2);
              s3 = b + ((slot + sIdx) % 3 === 0 ? 1 : 0);
            } else if (isBytes) {
              const b = 18_660_120_000 + (slot % 1000) * 4096 + sIdx * 1024;
              s1 = b;
              s2 = b + 8192;
              s3 = b + 16384;
            } else if (c.id.includes("network") || c.id.includes("disk-")) {
              const b = 1_360_120 + ((slot + sIdx) % 17) * 1234.5;
              s1 = b - 312.5;
              s2 = b + 17.25;
              s3 = b + 418.75;
            } else {
              const b = 37.2 + ((slot + sIdx) % 19) * 0.4;
              s1 = Math.round((b - 1.3) * 10) / 10;
              s2 = Math.round((b + 0.2) * 10) / 10;
              s3 = Math.round((b + 1.7) * 10) / 10;
            }
            const v = (s1 + s2 + s3) / 3;
            const min = Math.min(s1, s2, s3);
            const max = Math.max(s1, s2, s3);
            const n = c.id.includes("cpu") ? 2 : 3;
            if (format === "compact-v1") points.push([i, v, min, max, n]);
            else points.push({ t: from + Math.round((i + 0.5) * bucketMs), v, min, max, n });
          }
          return { endpoint: e.number, capability: c.id, unit: c.unit, fidelity: "reported", points };
        }),
    );
    const env = { device: dev.id, from, to, bucket_ms: bucketMs, series };
    if (format === "compact-v1") env.format = "compact-v1";
    return env;
  };

  const cases = [
    ...RANGE_SPECS.map((r) => ({ mode: "host", withConol: true, range: r })),
    ...RANGE_SPECS.map((r) => ({ mode: "host", withConol: false, range: r })),
    ...RANGE_SPECS.map((r) => ({ mode: "climate", withConol: true, range: r })),
  ];

  console.log("\nMounted-UI 30-visible-minute telemetry byte gate (real serialized UTF-8 responses, limit <= 4,500,000 B):");
  for (const tc of cases) {
    const startTime = 1_800_000_000_000;
    const h5 = makeHost5(tc.withConol);
    const devMap = new Map([[4, climate4], [5, h5], [7, host7]]);
    const targetId = tc.mode === "host" ? 5 : 4;
    const expectedMainCount = tc.mode === "host" ? (tc.withConol ? 34 : 20) : 3;
    const expectedMiniCount = tc.mode === "host" ? (tc.withConol ? 4 : 3) : 0;

    const ctx = await browser.newContext({ viewport: { width: 1440, height: 900 } });
    const page = await ctx.newPage();
    page.setDefaultTimeout(30000);
    const errors = [];
    page.on("pageerror", (e) => errors.push(e.message));
    await page.addInitScript(
      ({ id, rangeKey }) => {
        localStorage.setItem("penatia.token", "fixture");
        localStorage.setItem(`penatia.range.${id}`, rangeKey);
      },
      { id: targetId, rangeKey: tc.range.key },
    );
    await page.clock.install({ time: startTime });

    const records = [];
    let legacyMainBytes = 0;

    await page.route("**/api/v1/**", async (route) => {
      const u = new URL(route.request().url());
      if (u.pathname === "/api/v1/provisioning") return await route.fulfill({ json: { discovered: [], paired: [] } });
      if (u.pathname === "/api/v1/devices") return await route.fulfill({ json: { devices: [climate4, h5, host7] } });
      if (u.pathname === "/api/v1/audit") return await route.fulfill({ json: { audit: [] } });
      if (u.pathname.endsWith("/telemetry")) {
        const device = Number(/\/devices\/(\d+)\/telemetry/.exec(u.pathname)?.[1]);
        const dev = devMap.get(device);
        assert(dev, `unexpected telemetry device ${device}`);
        const caps = (u.searchParams.get("capabilities") || "").split(",").filter(Boolean);
        const from = Number(u.searchParams.get("from"));
        const to = Number(u.searchParams.get("to"));
        const buckets = Number(u.searchParams.get("buckets"));
        const format = u.searchParams.get("format");
        const bucketMs = (to - from) / buckets;
        const payload = makeDenseGatewayPayload(dev, from, to, buckets, caps, format);
        const body = JSON.stringify(payload);
        const bytes = Buffer.byteLength(body, "utf8");
        records.push({
          device,
          caps,
          from,
          to,
          buckets,
          bucketMs,
          format,
          bytes,
          seriesCount: payload.series.length,
        });
        // Compute legacy baseline for every main request on the exact same aligned full window.
        if (device === targetId && bucketMs === tc.range.bucketMs && caps.length === expectedMainCount) {
          const fullFrom = to - tc.range.buckets * tc.range.bucketMs;
          const legacyBody = JSON.stringify(
            makeDenseGatewayPayload(dev, fullFrom, to, tc.range.buckets, caps, null),
          );
          legacyMainBytes += Buffer.byteLength(legacyBody, "utf8");
        }
        return await route.fulfill({ status: 200, contentType: "application/json", body });
      }
      return await route.fulfill({ status: 404, json: { error: "not found" } });
    });

    await page.goto(`${baseUrl}#/devices/${targetId}`);
    if (tc.mode === "host") await page.locator("#chart-cpu .line").first().waitFor();
    else await page.locator(".climate-charts svg, .panel").first().waitFor();

    // Advance cleanly through [0, 1800 s): t=0 already fired on mount; step 179 x 10,000 ms to t=1790 s.
    for (let i = 0; i < 179; i++) {
      await page.clock.runFor(10_000);
    }

    // The CPU polls start when the device list has arrived, about 0.1 s after the first main request, so the last
    // ones are still on their way when the clock has stopped. The exact counts below are not relaxed.
    const expectedCalls = 180 + 2 * 180 + (tc.mode === "host" ? 60 : 0);
    for (let i = 0; i < 500 && records.length < expectedCalls; i++) await new Promise((r) => setTimeout(r, 10));

    assert.deepEqual(errors, [], `page errors in ${tc.mode} ${tc.range.key}`);

    let mainFull = 0, mainTail = 0, miniFull = 0, miniTail = 0, cpu5 = 0, cpu7 = 0;
    let totalBytes = 0, mainBytes = 0;
    for (const r of records) {
      totalBytes += r.bytes;
      assert.equal(r.format, "compact-v1", `wrong encoding on device ${r.device}: ${r.format}`);
      const isCpu =
        (r.device === 5 || r.device === 7) &&
        r.caps.length === 1 &&
        r.caps[0] === "x.host.cpu-percent" &&
        r.buckets === 30 &&
        r.to - r.from === 300_000;
      const isMini =
        tc.mode === "host" &&
        r.device === 5 &&
        r.caps.length === expectedMiniCount &&
        r.bucketMs === 60_000 &&
        (r.buckets === 60 || r.buckets === 2);
      const isMain =
        r.device === targetId &&
        r.caps.length === expectedMainCount &&
        r.bucketMs === tc.range.bucketMs &&
        (r.buckets === tc.range.buckets || r.buckets === 2);

      if (isCpu) {
        assert.equal(r.seriesCount, 1);
        if (r.device === 5) cpu5++;
        else cpu7++;
      } else if (isMini) {
        assert.equal(r.seriesCount, expectedMiniCount, `mini missing series: ${r.seriesCount} vs ${expectedMiniCount}`);
        if (r.buckets === 60) miniFull++;
        else miniTail++;
      } else if (isMain) {
        assert.equal(r.seriesCount, expectedMainCount, `main missing series: ${r.seriesCount} vs ${expectedMainCount}`);
        mainBytes += r.bytes;
        if (r.buckets === tc.range.buckets) mainFull++;
        else mainTail++;
      } else {
        throw new Error(`Unexpected telemetry call in ${tc.mode}/${tc.range.key}: ${JSON.stringify(r)}`);
      }
    }

    if (tc.mode === "host") {
      assert.deepEqual(
        { mainFull, mainTail, miniFull, miniTail, cpu5, cpu7 },
        { mainFull: 6, mainTail: 174, miniFull: 6, miniTail: 54, cpu5: 180, cpu7: 180 },
        `exact counts mismatch on host ${tc.range.key} conol=${tc.withConol}`,
      );
    } else {
      assert.deepEqual(
        { mainFull, mainTail, miniFull, miniTail, cpu5, cpu7 },
        { mainFull: 6, mainTail: 174, miniFull: 0, miniTail: 0, cpu5: 180, cpu7: 180 },
        `exact counts mismatch on climate ${tc.range.key}`,
      );
    }

    const perMin = Math.round(totalBytes / 30);
    const mainReduction = ((1 - mainBytes / legacyMainBytes) * 100).toFixed(2);
    const label = tc.mode === "host" ? `host ${tc.range.key.padEnd(3)} (conol=${tc.withConol ? "pop " : "none"})` : `climate ${tc.range.key.padEnd(3)}          `;
    console.log(
      `  ${label}: total=${totalBytes.toLocaleString().padStart(9)} B (${perMin.toLocaleString().padStart(6)} B/min) | main=${mainBytes.toLocaleString().padStart(9)} B vs legacy=${legacyMainBytes.toLocaleString().padStart(10)} B (-${mainReduction}% main)`,
    );
    assert(totalBytes <= BUDGET_30M, `Budget exceeded on ${label}: ${totalBytes} > ${BUDGET_30M}`);
    await ctx.close();
  }
  console.log("Mounted-UI 30-visible-minute byte gate: ALL 12 CASES PASS");
}

async function runDrives(browser) {
  const baseUrl = process.env.PENATIA_FIXTURE_URL || "http://127.0.0.1:18080/";
  const now = Date.now();
  const mkCap = (id, type, value, unit = null) => ({
    id,
    label: null,
    type,
    unit,
    min: null,
    max: null,
    writable: false,
    nullable: true,
    can_set: false,
    choices: [],
    pending: false,
    fidelity: "reported",
    value,
    reported: value,
    reported_at: now,
    desired: null,
  });

  // Build a QUIET host (low CPU, RAM, swap, disk) so the drive alone raises Critical.
  const quietHost = (id, name) => {
    const dev = structuredClone(computer);
    dev.id = id;
    dev.name = name;
    for (const e of dev.endpoints) {
      for (const c of e.capabilities) {
        if (c.id === "x.host.cpu-percent") c.value = 12;
        if (c.id === "x.host.load-1" || c.id === "x.host.load-5" || c.id === "x.host.load-15") c.value = 1.0;
        if (c.id === "x.host.memory-percent") c.value = 32;
        if (c.id === "x.host.memory-used") c.value = 10e9;
        if (c.id === "x.host.swap-used") c.value = 0;
        if (c.id === "x.host.disk-free") c.value = 600e9;
        if (c.id === "x.host.disk-used") c.value = 400e9;
        if (c.id === "x.host.disk-total") c.value = 1000e9;
        c.reported = c.value;
        c.reported_at = now;
      }
    }
    return dev;
  };

  const longMount = "/mnt/legacy/" + "a".repeat(110);
  const driveHost = quietHost(99020, "NAS storage host");
  const ep4 = driveHost.endpoints.find((e) => e.number === 4);
  ep4.capabilities.push(
    mkCap("x.host.drive-scan", "text", JSON.stringify({ v: 1, state: "ok", n: 3, more: false })),
    // 1. Healthy NVMe (also used to test wear hysteresis 100 -> 99)
    mkCap(
      "x.host.drive-76d4f8102b90-info",
      "text",
      JSON.stringify({
        v: 1,
        node: "nvme0n1",
        model: "Example SSD 1TB",
        sn: "4B81",
        bus: "nvme",
        kind: "ssd",
        cap: 1_000_204_886_016,
        state: "ok",
        src: "smartctl",
        age: 2,
        root: true,
        mounts: ["/boot"],
      }),
    ),
    mkCap("x.host.drive-76d4f8102b90-health", "bool", true),
    mkCap("x.host.drive-76d4f8102b90-temperature", "float", 42, "°C"),
    mkCap("x.host.drive-76d4f8102b90-wear", "int", 7, "%"),
    // 2. Failing HDD with 128-byte mount path & temp 60 °C
    mkCap(
      "x.host.drive-0a1b2c3d4e5f-info",
      "text",
      JSON.stringify({
        v: 1,
        node: "sdb",
        model: "Example HDD 4TB",
        sn: "7BAD",
        bus: "sata",
        kind: "hdd",
        cap: 4_000_787_030_016,
        state: "ok",
        src: "smartctl",
        flags: 24,
        age: 2,
        mounts: [longMount],
      }),
    ),
    mkCap("x.host.drive-0a1b2c3d4e5f-health", "bool", false),
    mkCap("x.host.drive-0a1b2c3d4e5f-temperature", "float", 60, "°C"),
    mkCap("x.host.drive-0a1b2c3d4e5f-reallocated", "int", 142),
    // 3. Permission-denied drive
    mkCap(
      "x.host.drive-112233445566-info",
      "text",
      JSON.stringify({
        v: 1,
        node: "sdc",
        model: "Archive HDD 8TB",
        sn: "9XYZ",
        bus: "sata",
        kind: "hdd",
        cap: 8_001_563_222_016,
        state: "partial",
        reason: "permission",
        src: "sysfs",
        age: 2,
        mounts: [],
      }),
    ),
  );

  const oldAgentHost = quietHost(99021, "Legacy host");
  let currentDevices = [driveHost, oldAgentHost];
  const driveTelemRequests = [];

  const ctx = await browser.newContext({ viewport: { width: 1280, height: 900 } });
  const page = await ctx.newPage();
  const errors = [];
  page.on("pageerror", (e) => errors.push(e.message));
  await page.addInitScript(() => window.localStorage.setItem("penatia.token", "fixture"));
  await page.route("**/api/**", async (route) => {
    const url = new URL(route.request().url());
    if (url.pathname === "/api/v1/devices") {
      return route.fulfill({ status: 200, json: { devices: currentDevices } });
    }
    if (url.pathname === "/api/v1/provisioning") {
      return route.fulfill({ status: 200, json: { discovered: [], paired: [] } });
    }
    if (url.pathname === "/api/v1/locations") {
      return route.fulfill({
        status: 200,
        json: { revision: 0, can_manage: false, sites: [], rooms: [], placements: [] },
      });
    }
    if (url.pathname === "/api/v1/audit") {
      return route.fulfill({ status: 200, json: { audit: [] } });
    }
    if (url.pathname.endsWith("/telemetry")) {
      const from = Number(url.searchParams.get("from"));
      const to = Number(url.searchParams.get("to"));
      const buckets = Number(url.searchParams.get("buckets")) || 60;
      const bucket_ms = (to - from) / buckets;
      const caps = (url.searchParams.get("capabilities") || "").split(",").filter(Boolean);
      for (const c of caps) {
        if (c.startsWith("x.host.drive-")) {
          driveTelemRequests.push({ cap: c, buckets, bucket_ms });
        }
      }
      const compact = url.searchParams.get("format") === "compact-v1";
      const series = caps.map((c) => ({
        endpoint: c.startsWith("x.host.drive-") ? 4 : 1,
        capability: c,
        unit: c.endsWith("-temperature") ? "°C" : null,
        fidelity: "reported",
        points: compact
          ? [
              [0, c === "x.host.cpu-percent" ? 12 : 41, 10, 42, 1],
              [Math.max(1, buckets - 1), c === "x.host.cpu-percent" ? 12 : 58, 12, 58, 1],
            ]
          : [{ t: from + bucket_ms / 2, v: 42, min: 42, max: 42, n: 1 }],
      }));
      return route.fulfill({
        status: 200,
        json: {
          ...(compact ? { format: "compact-v1" } : {}),
          device: Number(url.pathname.split("/")[4]),
          from,
          to,
          bucket_ms,
          series,
        },
      });
    }
    return route.fulfill({ status: 200, json: {} });
  });

  // 1. Overview shows critical drive ALONE on a quiet host.
  await page.goto(`${baseUrl}#/`);
  await page.locator(".attention").waitFor();
  const attentionText = await page.locator(".attention").innerText();
  assert.match(attentionText, /Drive …7BAD failed SMART/);
  assert.ok(!attentionText.includes("Disk 9"), "quiet host must not have disk-full alert");

  // 2. Device page renders Disk health with 3 rows (crit, unavailable, ok), zero generic panels,
  // and ZERO automatic drive telemetry requests while collapsed.
  await page.goto(`${baseUrl}#/devices/${driveHost.id}`);
  await page.locator(".drive-health").waitFor();
  const rows = page.locator(".drive-row");
  assert.equal(await rows.count(), 3);
  assert.deepEqual(
    [
      await rows.nth(0).getAttribute("data-drive-id"),
      await rows.nth(1).getAttribute("data-drive-id"),
      await rows.nth(2).getAttribute("data-drive-id"),
    ],
    ["0a1b2c3d4e5f", "112233445566", "76d4f8102b90"],
  );
  assert.equal(await page.locator("section.endpoint").count(), 0);
  assert.equal(driveTelemRequests.length, 0, "collapsed rows must not fetch drive history");

  // 3. Keyboard Enter on Trend toggle fires 168-bucket hourly request and draws SVG points,
  // and accessible naming includes the node while omitting aria-controls when collapsed.
  const firstToggle = rows.nth(0).locator(".drive-row-toggle");
  assert.equal(await firstToggle.getAttribute("aria-controls"), null);
  assert.match(await firstToggle.getAttribute("aria-label"), /\(sdb\)$/);
  await firstToggle.focus();
  await page.keyboard.press("Enter");
  assert.equal(await firstToggle.getAttribute("aria-expanded"), "true");
  assert.equal(await firstToggle.getAttribute("aria-controls"), "drive-trend-0a1b2c3d4e5f");
  await page.locator(".drive-trend-svg circle").first().waitFor();
  assert.ok(
    driveTelemRequests.some(
      (r) => r.cap === "x.host.drive-0a1b2c3d4e5f-temperature" && r.buckets === 168 && r.bucket_ms === 3_600_000,
    ),
    `expected 168-bucket hourly trend request, got ${JSON.stringify(driveTelemRequests)}`,
  );
  await firstToggle.focus();
  await page.keyboard.press("Enter");
  assert.equal(await firstToggle.getAttribute("aria-expanded"), "false");
  assert.equal(await firstToggle.getAttribute("aria-controls"), null);

  // 4. Mounted hysteresis (temp 60->58 stays crit, wear 100->99 stays crit) and offline badge.
  const stepA = structuredClone(driveHost);
  const ep4A = stepA.endpoints.find((e) => e.number === 4);
  ep4A.capabilities.find((c) => c.id === "x.host.drive-0a1b2c3d4e5f-health").value = true;
  ep4A.capabilities.find((c) => c.id === "x.host.drive-0a1b2c3d4e5f-info").value = JSON.stringify({
    v: 1,
    node: "sdb",
    model: "Example HDD 4TB",
    sn: "7BAD",
    bus: "sata",
    kind: "hdd",
    cap: 4_000_787_030_016,
    state: "ok",
    src: "smartctl",
    age: 2,
    mounts: [longMount],
  });
  ep4A.capabilities.find((c) => c.id === "x.host.drive-0a1b2c3d4e5f-temperature").value = 60;
  ep4A.capabilities.find((c) => c.id === "x.host.drive-76d4f8102b90-wear").value = 100;
  currentDevices = [stepA, oldAgentHost];
  await page.waitForTimeout(4500);

  const stepB = structuredClone(stepA);
  const ep4B = stepB.endpoints.find((e) => e.number === 4);
  ep4B.capabilities.find((c) => c.id === "x.host.drive-0a1b2c3d4e5f-temperature").value = 58;
  ep4B.capabilities.find((c) => c.id === "x.host.drive-76d4f8102b90-wear").value = 99;
  currentDevices = [stepB, oldAgentHost];
  await page.waitForTimeout(4500);
  assert.equal(
    await page.locator('[data-drive-id="0a1b2c3d4e5f"]').getAttribute("data-drive-status"),
    "crit",
    "HDD 60->58 C must stay crit via shared hysteresis",
  );
  assert.equal(
    await page.locator('[data-drive-id="76d4f8102b90"]').getAttribute("data-drive-status"),
    "crit",
    "wear 100->99% must stay crit via shared hysteresis",
  );

  // Offline host switches row badges to offline (never Healthy).
  const stepOff = structuredClone(driveHost);
  stepOff.availability = "unavailable";
  currentDevices = [stepOff, oldAgentHost];
  await page.waitForTimeout(4500);
  assert.equal(
    await page.locator('[data-drive-id="0a1b2c3d4e5f"]').getAttribute("data-drive-status"),
    "offline",
  );

  // 4b. Concurrent faults alongside SMART passed & dated retained warnings on asleep drives.
  const faultHost = quietHost(99020, "NAS storage host");
  const ep4Fault = faultHost.endpoints.find((e) => e.number === 4);
  const dayAgo = now - 24 * 3_600_000;
  ep4Fault.capabilities.push(
    mkCap("x.host.drive-scan", "text", JSON.stringify({ v: 1, state: "ok", n: 3, more: false })),
    // A: SMART passed + NVMe warning byte 2 (temperature warning)
    mkCap(
      "x.host.drive-aaaa00000001-info",
      "text",
      JSON.stringify({
        v: 1,
        node: "nvme0n1",
        model: "Fast NVMe 2TB",
        sn: "A001",
        bus: "nvme",
        kind: "ssd",
        state: "ok",
        src: "smartctl",
        age: 2,
        mounts: [],
      }),
    ),
    mkCap("x.host.drive-aaaa00000001-health", "bool", true),
    mkCap("x.host.drive-aaaa00000001-critical-warning", "int", 2),
    // B: SMART passed + macOS Failing
    mkCap(
      "x.host.drive-bbbb00000002-info",
      "text",
      JSON.stringify({
        v: 1,
        node: "disk0",
        model: "Apple SSD 1TB",
        sn: "B002",
        bus: "nvme",
        kind: "ssd",
        state: "ok",
        src: "smartctl",
        os: "failing",
        age: 2,
        mounts: [],
      }),
    ),
    mkCap("x.host.drive-bbbb00000002-health", "bool", true),
    // C: Asleep drive with fresh poll (3 s ago) + day-old NVMe critical warning 0x4
    mkCap(
      "x.host.drive-cccc00000003-info",
      "text",
      JSON.stringify({
        v: 1,
        node: "nvme1n1",
        model: "Cold NVMe 4TB",
        sn: "C003",
        bus: "nvme",
        kind: "ssd",
        state: "asleep",
        src: "smartctl",
        age: 3,
        mounts: [],
      }),
    ),
    {
      ...mkCap("x.host.drive-cccc00000003-critical-warning", "int", 4),
      reported_at: dayAgo,
    },
  );
  currentDevices = [faultHost, oldAgentHost];
  await page.locator('[data-drive-id="aaaa00000001"]').waitFor({ timeout: 10000 });
  const rowA = page.locator('[data-drive-id="aaaa00000001"]');
  assert.equal(await rowA.getAttribute("data-drive-status"), "warn");
  const textA = await rowA.innerText();
  assert.match(textA, /SMART passed/);
  assert.match(textA, /NVMe temperature warning/);

  const rowB = page.locator('[data-drive-id="bbbb00000002"]');
  assert.equal(await rowB.getAttribute("data-drive-status"), "crit");
  const textB = await rowB.innerText();
  assert.match(textB, /SMART passed/);
  assert.match(textB, /macOS reports Failing/);

  const rowC = page.locator('[data-drive-id="cccc00000003"]');
  assert.equal(await rowC.getAttribute("data-drive-status"), "crit");
  const textC = await rowC.innerText();
  assert.match(textC, /NVMe critical warning 0x4/);
  assert.match(textC, /last read 24 h ago/);

  // 5. Mobile width (390px) stacks cleanly with zero horizontal overflow even with 128-byte mount.
  currentDevices = [driveHost, oldAgentHost];
  await page.setViewportSize({ width: 390, height: 844 });
  await page.waitForTimeout(200);
  const overflow = await page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth);
  assert.ok(overflow <= 0, `mobile layout overflowed by ${overflow}px`);

  // 6. Old-agent fixture shows no Disk health section.
  await page.goto(`${baseUrl}#/devices/${oldAgentHost.id}`);
  await page.locator("#chart-cpu").waitFor();
  assert.equal(await page.locator(".drive-health").count(), 0);
  assert.deepEqual(errors, []);
  await ctx.close();
  console.log("Drive health dashboard fixture suite: PASS");
}

async function runGpu(browser) {
  const gpuOut = `${out}/gpu`;
  fs.mkdirSync(gpuOut, { recursive: true });
  const baseUrl = process.env.PENATIA_FIXTURE_URL || process.env.PENATIA_UI || "http://127.0.0.1:18080/";
  const now = Date.now();
  const makeCap = (id, value, reported_at = now) => ({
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
  });
  const gpuGroup = (id, info, nums, at = now) => [
    makeCap(`x.host.gpu-${id}-info`, JSON.stringify({ v: 1, ...info }), at),
    makeCap(`x.host.gpu-${id}-utilization`, nums.util ?? null, at),
    makeCap(`x.host.gpu-${id}-awake`, nums.awake ?? null, at),
    makeCap(`x.host.gpu-${id}-vram-used`, nums.vramUsed ?? null, at),
    makeCap(`x.host.gpu-${id}-shared-used`, nums.sharedUsed ?? null, at),
    makeCap(`x.host.gpu-${id}-temperature`, nums.temp ?? null, at),
    makeCap(`x.host.gpu-${id}-power`, nums.power ?? null, at),
    makeCap(`x.host.gpu-${id}-clock`, nums.clock ?? null, at),
  ];
  // Neutralize competing host alerts (CPU/RAM/swap/disk/load) so GPU temperature alerts
  // can be verified cleanly on both the host verdict banner and the GPU card badge.
  const healthyEndpoints = computer.endpoints.map((ep) => ({
    ...ep,
    capabilities: ep.capabilities.map((c) => {
      if (c.id === "x.host.cpu-percent") return { ...c, value: 12 };
      if (c.id === "x.host.load-1m" || c.id === "x.host.load-5m" || c.id === "x.host.load-15m") return { ...c, value: 0.4 };
      if (c.id === "x.host.memory-percent") return { ...c, value: 35 };
      if (c.id === "x.host.memory-used") return { ...c, value: 12e9 };
      if (c.id === "x.host.swap-used") return { ...c, value: 0 };
      if (c.id === "x.host.disk-used") return { ...c, value: 450e9 };
      if (c.id === "x.host.disk-free") return { ...c, value: 544.6e9 };
      return { ...c };
    }),
  }));
  const makeHost = (id, name, gpuCaps, availability = "available") => ({
    ...computer,
    id,
    name,
    availability,
    endpoints: healthyEndpoints.map((ep) =>
      ep.number === 1
        ? { ...ep, capabilities: [...ep.capabilities, ...gpuCaps] }
        : { ...ep, capabilities: ep.capabilities.map((c) => ({ ...c })) },
    ),
  });

  let discreteTemp = 100.0;
  let pdhDriver = "dxgi";
  let pdhState = "ok";
  let pdhSrc = "pdh-engine";
  let pdhUtil = 64;
  const buildHosts = (at) => [
    makeHost(99101, "Discrete GPU host", [
      makeCap("x.host.gpu-scan", JSON.stringify({ v: 1, n: 1, more: 0 }), at),
      ...gpuGroup(
        "000000000001",
        {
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
        },
        { util: 47, vramUsed: 5 * 1024 ** 3, temp: discreteTemp, power: 182, clock: 2100 },
        at,
      ),
    ]),
    makeHost(99102, "Mali SBC host", [
      makeCap("x.host.gpu-scan", JSON.stringify({ v: 1, n: 1, more: 0 }), at),
      ...gpuGroup(
        "3f9c0a17b2e4",
        {
          model: "Mali-G52",
          vendor: "arm",
          driver: "mali",
          kind: "integrated",
          mem: "shared",
          state: "ok",
          src: "mali-devfreq",
          clock_max: 800,
        },
        { util: 32, temp: 47.8, clock: 200 },
        at,
      ),
    ]),
    makeHost(99103, "Intel i915 host", [
      makeCap("x.host.gpu-scan", JSON.stringify({ v: 1, n: 1, more: 0 }), at),
      ...gpuGroup(
        "8d21e6f04c7a",
        {
          model: "Intel UHD Graphics",
          vendor: "intel",
          driver: "i915",
          kind: "integrated",
          mem: "shared",
          state: "partial",
          src: "none",
          clock_max: 1400,
        },
        { awake: 12, clock: 0 },
        at,
      ),
    ]),
    makeHost(99104, "Apple M5 host", [
      makeCap("x.host.gpu-scan", JSON.stringify({ v: 1, n: 1, more: 0 }), at),
      ...gpuGroup(
        "aabbccddeeff",
        {
          model: "Apple M5",
          vendor: "apple",
          driver: "AGXAcceleratorG17G",
          kind: "integrated",
          mem: "shared",
          state: "ok",
          src: "apple-agx",
        },
        { util: 47, sharedUsed: 2021539840 },
        at,
      ),
    ]),
    makeHost(99105, "Dual GPU host", [
      makeCap("x.host.gpu-scan", JSON.stringify({ v: 1, n: 2, more: 1 }), at),
      ...gpuGroup(
        "ab1200000001",
        {
          model: "NVIDIA GeForce RTX 4090",
          vendor: "nvidia",
          driver: "nvidia 560.35.03",
          kind: "discrete",
          mem: "dedicated",
          state: "ok",
          src: "nvidia-smi",
          vram_total: 24 * 1024 ** 3,
        },
        { util: 78, vramUsed: 8 * 1024 ** 3, temp: 71 },
        at,
      ),
      ...gpuGroup(
        "ab3400000002",
        {
          model: "NVIDIA GeForce RTX 4090",
          vendor: "nvidia",
          driver: "nvidia 560.35.03",
          kind: "discrete",
          mem: "dedicated",
          state: "ok",
          src: "nvidia-smi",
          vram_total: 24 * 1024 ** 3,
        },
        { util: 22, vramUsed: 2 * 1024 ** 3, temp: 55 },
        at,
      ),
    ]),
    makeHost(99106, "No GPU host", [
      makeCap("x.host.gpu-scan", JSON.stringify({ v: 1, n: 0, more: 0 }), at),
    ]),
    makeHost(99107, "Old agent host", []),
    makeHost(99108, "Asleep GPU host", [
      makeCap("x.host.gpu-scan", JSON.stringify({ v: 1, n: 1, more: 0 }), at),
      ...gpuGroup(
        "000000000008",
        {
          model: "NVIDIA GeForce RTX 4060",
          vendor: "nvidia",
          driver: "nvidia",
          kind: "discrete",
          mem: "dedicated",
          state: "asleep",
          src: "none",
        },
        {},
        at,
      ),
    ]),
    makeHost(
      99109,
      "Offline GPU host",
      [
        makeCap("x.host.gpu-scan", JSON.stringify({ v: 1, n: 1, more: 0 }), at - 60_000),
        ...gpuGroup(
          "000000000009",
          {
            model: "Mali-G52",
            vendor: "arm",
            driver: "mali",
            kind: "integrated",
            mem: "shared",
            state: "ok",
            src: "mali-devfreq",
          },
          { util: 15, temp: 45 },
          at - 60_000,
        ),
      ],
      "unavailable",
    ),
    makeHost(99110, "Intel Windows PDH host", [
      makeCap("x.host.gpu-scan", JSON.stringify({ v: 1, n: 1, more: 0 }), at),
      ...gpuGroup(
        "998877665544",
        {
          model: "Intel Iris Xe Graphics",
          vendor: "intel",
          ...(pdhDriver ? { driver: pdhDriver } : {}),
          kind: "integrated",
          mem: "shared",
          state: pdhState,
          src: pdhSrc,
        },
        { util: pdhUtil },
        at,
      ),
    ]),
    makeHost(99111, "Quad GPU host", [
      makeCap("x.host.gpu-scan", JSON.stringify({ v: 1, n: 4, more: 0 }), at),
      ...[1, 2, 3, 4].flatMap((n) =>
        gpuGroup(
          `f0000000000${n}`,
          {
            model: `NVIDIA RTX 4090 #${n}`,
            vendor: "nvidia",
            driver: "nvidia 560.35.03",
            kind: "discrete",
            mem: "dedicated",
            state: "ok",
            src: "nvidia-smi",
            vram_total: 24 * 1024 ** 3,
            power_limit: 450,
            clock_max: 2520,
          },
          { util: 20 + n * 15, vramUsed: n * 3 * 1024 ** 3, temp: 55 + n * 4, power: 150 + n * 40, clock: 2100 },
          at,
        ),
      ),
    ]),
  ];

  // Wait for rendered GPU charts robustly even when a series is flat (zero-height SVG path).
  const assertGpuChartsRendered = async (page, expectedCount) => {
    await page.locator(".gpu-charts .chart").nth(expectedCount - 1).waitFor({ state: "visible" });
    await page.locator(".gpu-charts .line").nth(expectedCount - 1).waitFor({ state: "attached" });
    const paths = await page
      .locator(".gpu-charts .line")
      .evaluateAll((els) => els.map((el) => el.getAttribute("d") || ""));
    assert(paths.length >= expectedCount, `expected >= ${expectedCount} rendered chart lines, got ${paths.length}`);
    assert(paths.every((d) => d.startsWith("M") && d.length > 2), `empty chart path data: ${JSON.stringify(paths)}`);
  };

  const ctx = await browser.newContext({ viewport: { width: 1280, height: 900 } });
  const page = await ctx.newPage();
  const errors = [];
  const telemetryRequests = [];
  page.on("pageerror", (e) => errors.push(e.message));
  await page.addInitScript(() => localStorage.setItem("penatia.token", "gpu-fixture-token"));
  let batchTs = now;
  await page.route("**/api/v1/**", async (route) => {
    const url = new URL(route.request().url());
    const hosts = buildHosts(batchTs);
    if (url.pathname === "/api/v1/devices") {
      return route.fulfill({ json: { devices: hosts } });
    }
    if (url.pathname === "/api/v1/provisioning") {
      return route.fulfill({ json: { discovered: [], paired: [] } });
    }
    const tm = /^\/api\/v1\/devices\/(\d+)\/telemetry$/.exec(url.pathname);
    if (tm) {
      const from = Number(url.searchParams.get("from")) || batchTs - 3600_000;
      const to = Number(url.searchParams.get("to")) || batchTs;
      const buckets = Number(url.searchParams.get("buckets")) || 120;
      const bucketMs = (to - from) / buckets;
      const caps = (url.searchParams.get("capabilities") || "").split(",").filter(Boolean);
      const compact = url.searchParams.get("format") === "compact-v1";
      telemetryRequests.push({ device: Number(tm[1]), caps, compact, buckets });
      const series = caps.map((c) => {
        const base = c.endsWith("-vram-used")
          ? 5 * 1024 ** 3
          : c.endsWith("-temperature")
            ? 65
            : c === "x.host.cpu-percent"
              ? 12
              : 42;
        const delta = c.endsWith("-vram-used") ? 256 * 1024 ** 2 : 3;
        const mid = Math.max(1, Math.floor(buckets / 2));
        const pts = compact
          ? [
              [0, base - delta, base - delta, base, 2],
              [mid, base + delta, base, base + delta, 2],
              [buckets - 1, base, base - delta, base + delta, 2],
            ]
          : [
              { t: Math.round(from + 0.5 * bucketMs), v: base - delta, min: base - delta, max: base, n: 2 },
              { t: Math.round(from + (mid + 0.5) * bucketMs), v: base + delta, min: base, max: base + delta, n: 2 },
              { t: Math.round(from + (buckets - 0.5) * bucketMs), v: base, min: base - delta, max: base + delta, n: 2 },
            ];
        return { endpoint: 1, capability: c, unit: null, fidelity: "reported", points: pts };
      });
      return route.fulfill({
        json: compact
          ? { format: "compact-v1", device: Number(tm[1]), from, to, bucket_ms: bucketMs, series }
          : { device: Number(tm[1]), from, to, bucket_ms: bucketMs, series },
      });
    }
    return route.fulfill({ status: 404, json: { error: "not found" } });
  });

  // Overview checks across all GPU fixture hosts.
  await page.goto(`${baseUrl}#/`);
  await page.locator(".tile").first().waitFor();
  const overviewText = await page.locator("main").innerText();
  assert.match(overviewText, /GPU 47% · 5\.0 \/ 24\sGiB/);
  assert.match(overviewText, /GPU · powered up 12%/);
  assert.match(overviewText, /2 GPUs · busiest 78%/);
  assert.match(overviewText, /GPU 64%/);
  await page.screenshot({ path: `${gpuOut}/overview.png`, fullPage: true });

  // Discrete host: meters with aria-label, rendered charts, no duplicate generic panel, hysteresis 100->98 & 90->88 °C.
  await page.goto(`${baseUrl}#/devices/99101`);
  await page.locator(".gpu-card").first().waitFor();
  await assertGpuChartsRendered(page, 3);
  assert.equal(await page.locator('.gpu-card [role="meter"]').count(), 2);
  const meterLabel = await page.locator('.gpu-card [role="meter"]').first().getAttribute("aria-label");
  assert.match(meterLabel || "", /utilization is 47%/);
  assert.equal(await page.locator(".endpoint").count(), 0, "no duplicate generic endpoint panel");
  assert.equal(await page.locator(".gpu-card .mark-crit").count(), 1, "100 °C is Critical on card");
  const tempMetric = page.locator(".gpu-card .gpu-metrics div").filter({ hasText: "Temperature" }).locator("dd");
  // Cool to 98 °C -> wait until Temperature metric cell shows 98.0 °C, then assert Critical holds on BOTH GPU verdict entry and card.
  discreteTemp = 98.0;
  batchTs += 4000;
  await tempMetric.filter({ hasText: /98\.0\s*°C/ }).waitFor({ timeout: 9000 });
  assert.match(await page.locator(".verdict").innerText(), /NVIDIA GeForce RTX 4090 98\s*°C\s*\(Critical\)/);
  assert.equal(await page.locator(".verdict-crit").count(), 1);
  assert.equal(await page.locator(".gpu-card .mark-crit").count(), 1);
  // Step down to 85 °C (clears), then 90 °C (warn), then 88 °C -> High holds on BOTH GPU verdict entry and card.
  discreteTemp = 85.0;
  batchTs += 4000;
  await tempMetric.filter({ hasText: /85\.0\s*°C/ }).waitFor({ timeout: 9000 });
  assert.equal(await page.locator(".gpu-card .mark-crit").count(), 0);
  assert.equal(await page.locator(".gpu-card .mark-warn").count(), 0);
  discreteTemp = 90.0;
  batchTs += 4000;
  await tempMetric.filter({ hasText: /90\.0\s*°C/ }).waitFor({ timeout: 9000 });
  assert.equal(await page.locator(".gpu-card .mark-warn").count(), 1);
  discreteTemp = 88.0;
  batchTs += 4000;
  await tempMetric.filter({ hasText: /88\.0\s*°C/ }).waitFor({ timeout: 9000 });
  assert.match(await page.locator(".verdict").innerText(), /NVIDIA GeForce RTX 4090 88\s*°C\s*\(High\)/);
  assert.equal(await page.locator(".verdict-warn").count(), 1);
  assert.equal(await page.locator(".gpu-card .mark-warn").count(), 1);
  // Keyboard reachability: Tab from help link lands inside .gpu-charts and ArrowLeft activates chart inspection.
  await page.locator(".gpu-help").focus();
  await page.keyboard.press("Tab");
  const focusedChart = await page.evaluate(() => Boolean(document.activeElement?.closest(".gpu-charts")));
  assert.equal(focusedChart, true, "Tab from .gpu-help must move focus into .gpu-charts");
  await page.keyboard.press("ArrowLeft");
  await page.locator(".gpu-charts .marker").first().waitFor({ timeout: 3000 });
  await page.screenshot({ path: `${gpuOut}/discrete.png`, fullPage: true });

  // Mali SBC, Intel i915, Intel Windows PDH, Apple M5, Dual, No GPU, Old agent, Asleep, Offline checks.
  for (const [id, pattern, absent] of [
    [99102, /Mali-G52[\s\S]*Utilization[\s\S]*32%[\s\S]*47\.8\s*°C[\s\S]*200 \/ 800\sMHz/, null],
    [99103, /Powered up[\s\S]*0\sMHz · idle/, null],
    [99110, /Intel Iris Xe Graphics[\s\S]*Utilization[\s\S]*64%/, null],
    [99104, /shared system memory/, null],
    [99105, /1 more GPU not shown\./, null],
    [99106, /No GPU detected\./, null],
    [99107, null, ".gpu-section"],
    [99108, /Asleep/, null],
    [99109, /Mali-G52/, null],
  ]) {
    await page.goto(`${baseUrl}#/devices/${id}`);
    await page.locator("h1").waitFor();
    if (absent) {
      assert.equal(await page.locator(absent).count(), 0, `expected ${absent} hidden on ${id}`);
    } else {
      await page.locator(".gpu-section").waitFor();
      assert.match(await page.locator(".gpu-section").innerText(), pattern, `host ${id}`);
    }
  }
  // Verify Intel Windows PDH keeps `-utilization` even through a degraded driverless unavailable gap!
  await page.goto(`${baseUrl}#/devices/99110`);
  await page.locator(".gpu-card").first().waitFor();
  pdhDriver = null;
  pdhState = "unavailable";
  pdhSrc = "none";
  pdhUtil = null;
  batchTs += 4000;
  await page.locator(".gpu-state-note").getByText("Readings unavailable").waitFor({ timeout: 9000 });
  const pdhGpuReqs = telemetryRequests.filter(
    (r) => r.device === 99110 && r.caps.some((c) => c.startsWith("x.host.gpu-")),
  );
  assert(pdhGpuReqs.length > 0, "Intel Windows PDH host must request GPU telemetry");
  assert(
    pdhGpuReqs.every(
      (r) =>
        r.caps.includes("x.host.gpu-998877665544-utilization") &&
        !r.caps.includes("x.host.gpu-998877665544-awake"),
    ),
    `Intel PDH must stay on -utilization across degraded gaps: ${JSON.stringify(pdhGpuReqs)}`,
  );

  // Quad-GPU host: 4 cards, 12 rendered charts, single compact-v1 12-series GPU stream, zero overflow.
  await page.goto(`${baseUrl}#/devices/99111`);
  await page.locator(".gpu-card").nth(3).waitFor();
  await assertGpuChartsRendered(page, 12);
  assert.equal(await page.locator(".gpu-card").count(), 4);
  assert.equal(await page.locator(".gpu-charts .chart").count(), 12);
  const quadGpuReqs = telemetryRequests.filter(
    (r) => r.device === 99111 && r.caps.some((c) => c.startsWith("x.host.gpu-")),
  );
  assert(quadGpuReqs.length > 0, "4-GPU host must fetch GPU history");
  assert(
    quadGpuReqs.every((r) => r.compact && r.caps.length === 12),
    `4-GPU host must batch 12 series via compact-v1: ${JSON.stringify(quadGpuReqs)}`,
  );
  assert.equal(await page.locator(".endpoint").count(), 0, "no generic endpoint panels on 4-GPU host");

  // Narrow viewport 360 px: zero horizontal overflow on dual GPU host and 4-GPU host.
  await page.setViewportSize({ width: 360, height: 800 });
  for (const id of [99105, 99111]) {
    await page.goto(`${baseUrl}#/devices/${id}`);
    await page.locator(".gpu-card").first().waitFor();
    const overflow = await page.evaluate(() => document.documentElement.scrollWidth > window.innerWidth);
    assert.equal(overflow, false, `360 px viewport must not overflow horizontally on host ${id}`);
  }
  await page.screenshot({ path: `${gpuOut}/quad-360px.png`, fullPage: true });
  assert.deepEqual(errors, [], `GPU dashboard page errors: ${errors.join("; ")}`);
  await ctx.close();

  // Measured 30-visible-minute 4-GPU mounted-UI byte, request-count, and real JS heap gate.
  {
    const soakStart = 1_800_000_000_000;
    const soakHost = buildHosts(soakStart).find((h) => h.id === 99111);
    const soakCtx = await browser.newContext({ viewport: { width: 1440, height: 900 } });
    const soakPage = await soakCtx.newPage();
    soakPage.setDefaultTimeout(30000);
    const soakErrors = [];
    soakPage.on("pageerror", (e) => soakErrors.push(e.message));
    await soakPage.addInitScript(() => {
      localStorage.setItem("penatia.token", "gpu-soak-token");
      localStorage.setItem("penatia.range.99111", "1h");
    });
    await soakPage.clock.install({ time: soakStart });
    const cdp = await soakCtx.newCDPSession(soakPage);
    await cdp.send("Performance.enable");
    const sampleJsHeapMiB = async () => {
      await cdp.send("HeapProfiler.collectGarbage");
      const { metrics } = await cdp.send("Performance.getMetrics");
      const used = metrics.find((m) => m.name === "JSHeapUsedSize")?.value ?? 0;
      return used / (1024 * 1024);
    };

    const soakRecs = [];
    await soakPage.route("**/api/v1/**", async (route) => {
      const u = new URL(route.request().url());
      if (u.pathname === "/api/v1/provisioning") return route.fulfill({ json: { discovered: [], paired: [] } });
      if (u.pathname === "/api/v1/devices") return route.fulfill({ json: { devices: [soakHost] } });
      if (u.pathname === "/api/v1/audit") return route.fulfill({ json: { audit: [] } });
      if (u.pathname === "/api/v1/devices/99111/telemetry") {
        const caps = (u.searchParams.get("capabilities") || "").split(",").filter(Boolean);
        const from = Number(u.searchParams.get("from"));
        const to = Number(u.searchParams.get("to"));
        const buckets = Number(u.searchParams.get("buckets"));
        const format = u.searchParams.get("format");
        const bucketMs = (to - from) / buckets;
        const series = caps.map((c, sIdx) => {
          const points = [];
          for (let i = 0; i < buckets; i++) {
            const v = c.endsWith("-vram-used")
              ? 6 * 1024 ** 3 + ((i + sIdx) % 7) * 128 * 1024 ** 2
              : 30 + ((i + sIdx) % 35);
            points.push(format === "compact-v1" ? [i, v, v - 1, v + 1, 2] : { t: Math.round(from + (i + 0.5) * bucketMs), v, min: v - 1, max: v + 1, n: 2 });
          }
          return { endpoint: 1, capability: c, unit: null, fidelity: "reported", points };
        });
        const body = JSON.stringify({
          ...(format === "compact-v1" ? { format: "compact-v1" } : {}),
          device: 99111,
          from,
          to,
          bucket_ms: bucketMs,
          series,
        });
        soakRecs.push({
          caps,
          buckets,
          bucketMs,
          from,
          to,
          format,
          bytes: Buffer.byteLength(body, "utf8"),
        });
        return route.fulfill({ status: 200, contentType: "application/json", body });
      }
      return route.fulfill({ status: 404, json: { error: "not found" } });
    });

    await soakPage.goto(`${baseUrl}#/devices/99111`);
    await soakPage.locator(".gpu-card").nth(3).waitFor();
    await assertGpuChartsRendered(soakPage, 12);
    const heapSamples = [await sampleJsHeapMiB()];
    for (let i = 0; i < 179; i++) {
      await soakPage.clock.runFor(10_000);
      if (i === 59 || i === 119 || i === 178) {
        heapSamples.push(await sampleJsHeapMiB());
      }
    }
    assert.deepEqual(soakErrors, [], `4-GPU soak page errors: ${soakErrors.join("; ")}`);

    let gpuFull = 0, gpuTail = 0, mainFull = 0, mainTail = 0, totalBytes = 0;
    for (const r of soakRecs) {
      totalBytes += r.bytes;
      assert.equal(r.format, "compact-v1");
      if (r.caps.every((c) => c.startsWith("x.host.gpu-"))) {
        assert.equal(r.caps.length, 12);
        if (r.buckets === 120) gpuFull++;
        else if (r.buckets === 2) gpuTail++;
      } else if (r.bucketMs === 30_000 && r.caps.length >= 15) {
        if (r.buckets === 120) mainFull++;
        else if (r.buckets === 2) mainTail++;
      }
    }
    assert.deepEqual({ mainFull, mainTail, gpuFull, gpuTail }, { mainFull: 6, mainTail: 174, gpuFull: 6, gpuTail: 174 });
    assert(totalBytes <= 4_500_000, `4-GPU 30m bytes exceeded budget: ${totalBytes}`);
    const heapGrowthMiB = heapSamples[heapSamples.length - 1] - heapSamples[0];
    assert(heapGrowthMiB <= 15, `4-GPU JS heap grew too much over 30 simulated min: ${heapSamples.map((n) => n.toFixed(2)).join(" -> ")} MiB`);
    console.log(
      `  4-GPU 30m mounted soak: total=${totalBytes.toLocaleString()} B | gpuReqs=${gpuFull} full + ${gpuTail} tail | JSHeap=${heapSamples.map((n) => n.toFixed(2)).join(" -> ")} MiB`,
    );
    await soakCtx.close();
  }

  console.log("GPU browser fixture suite (11 hosts, PDH degraded gap, 4-GPU 12-chart soak, hysteresis, a11y, 360px): PASS");
}

async function launchBrowser() {
  const channel = process.env.PLAYWRIGHT_CHANNEL;
  if (channel) return [channel, await chromium.launch({ channel, headless: true })];
  try {
    return ["Chrome", await chromium.launch({ channel: "chrome", headless: true })];
  } catch {
    return ["bundled Chromium", await chromium.launch({ headless: true })];
  }
}

(async () => {
  assertAnchoredFixtures();
  const [browserName, browser] = await launchBrowser();
  try {
    console.log(`Browser: ${browserName} ${browser.version()}`);
    // PENATIA_FIXTURE_SUITE=conol, =dashboard, =tail, =bytes, =drives, or =gpu runs one suite; unset runs all.
    const suite = process.env.PENATIA_FIXTURE_SUITE;
    if (!suite || suite === "tail") await runTail(browser);
    if (!suite || suite === "bytes") await runMountedByteBudget(browser);
    if (!suite || suite === "conol") await runConol(browser);
    if (!suite || suite === "drives") await runDrives(browser);
    if (!suite || suite === "gpu") await runGpu(browser);
    if (!suite || suite === "dashboard") await run(browser);
  } finally {
    await browser.close();
  }
})().catch((error) => {
  console.error(error.message.replaceAll(owner || "fixture", "[redacted]"));
  process.exitCode = 1;
});
