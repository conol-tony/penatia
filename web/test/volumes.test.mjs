// Run with node --test test/volumes.test.mjs from web/.
import assert from "node:assert/strict";
import { after, test } from "node:test";
import { createServer } from "vite";

const server = await createServer({
  configFile: false,
  optimizeDeps: { noDiscovery: true },
  server: { middlewareMode: true, hmr: false, watch: null },
});
after(() => server.close());
const host = await server.ssrLoadModule("/src/host.ts");
const model = await server.ssrLoadModule("/src/model.ts");
const { HOST, evaluateHostHealth, hostCapabilities, hostVolumes, identity, isHost, offenders, signals } = host;
const { display, numeric, presentation, warnings } = model;

const cap = (id, value, at = 10, extra = {}) => ({
  id,
  value,
  reported_at: at,
  type: typeof value === "string" ? "text" : "float",
  unit: id.endsWith("-mount") ? null : "B",
  min: null,
  max: null,
  writable: false,
  can_set: false,
  nullable: true,
  label: null,
  choices: [],
  fidelity: "reported",
  pending: false,
  ...extra,
});

const volumeGroup = (slug, mount, free, total, at = 10) => [
  cap(`x.host.disk-${slug}-mount`, mount, at, { type: "text" }),
  cap(`x.host.disk-${slug}-free`, free, at),
  cap(`x.host.disk-${slug}-used`, free === null ? null : total - free, at),
  cap(`x.host.disk-${slug}-total`, total, at),
];

const rootCaps = (at = 10, free = 60, total = 100) => [
  cap(HOST.diskFree, free, at),
  cap(HOST.diskUsed, total - free, at),
  cap(HOST.diskTotal, total, at),
];

const storageDevice = (caps, id = 5) => ({
  id,
  name: "mac",
  availability: "available",
  lifecycle: "ready",
  endpoints: [{ number: 4, device_type: 0, label: "Storage", capabilities: caps }],
});

// Mirrors DevicePage telemetry id derivation in web/src/App.tsx.
function polledIds(device) {
  const { host: isHostPage, other } = presentation(device);
  const caps = hostCapabilities(device);
  const series = other.flatMap((e) => e.capabilities).filter(numeric).map((c) => c.id);
  if (isHostPage) {
    series.push(
      HOST.cpu,
      HOST.load1,
      HOST.load5,
      HOST.load15,
      HOST.memoryUsed,
      HOST.swapUsed,
      HOST.rx,
      HOST.tx,
      HOST.read,
      HOST.write,
      HOST.diskFree,
      HOST.agents,
    );
  }
  return [...new Set(series)].filter((id) => !isHostPage || caps.has(id) || !id.startsWith("x.host."));
}

function fixture() {
  const caps = new Map();
  const set = (name, value) => caps.set("x.host.disk-" + name, { value, reported_at: 10 });
  set("free", 60);
  set("total", 100);
  set("data-mount", "/data");
  set("data-free", 5);
  set("data-total", 100);
  set("backup-mount", "/Volumes/My Drive");
  set("backup-free", 15);
  set("backup-total", 100);
  return caps;
}

test("mounts are sorted after root, with independent thresholds and no capacity sum", () => {
  const caps = fixture();
  assert.deepEqual(hostVolumes(caps).map(v => [v.mount, v.used, v.total, v.percentUsed]), [
    ["/", 40, 100, 40],
    ["/Volumes/My Drive", 85, 100, 85],
    ["/data", 95, 100, 95],
  ]);
  assert.equal(identity(caps), "3 volumes");
  assert.deepEqual(offenders(signals(caps)).map(s => [s.phrase, s.level]), [
    ["Disk /data 95% full", "crit"],
    ["Disk /Volumes/My Drive 85% full", "warn"],
  ]);
  caps.get("x.host.disk-data-free").value = 5.5;
  assert.equal(signals(caps, null, { "disk-data": "crit" }).find(s => s.key === "disk-data").level, "crit");
  assert.equal(signals(caps).find(s => s.key === "disk-data").level, "warn");
});

test("removed, stale or incomplete volumes do not alert and legacy root stays visible", () => {
  const caps = fixture();
  caps.get("x.host.disk-data-mount").value = null;
  caps.get("x.host.disk-backup-mount").reported_at = 9;
  assert.deepEqual(hostVolumes(caps).map(v => v.mount), ["/"]);
  assert.deepEqual(offenders(signals(caps)), []);
  caps.get("x.host.disk-backup-mount").reported_at = 10;
  caps.delete("x.host.disk-backup-free");
  assert.equal(hostVolumes(caps).length, 1);
  assert.equal(signals(caps)[0].phrase, "Disk 40% full");
});

test("storage is owned by the volume renderer even for retired or partial groups", () => {
  const caps = fixture();
  caps.set("x.host.cpu-percent", { value: 10 });
  caps.set("x.host.disk-_53ystem_2fxarts-mount", { value: null, reported_at: 10 });
  caps.set("x.host.disk-_53ystem_2fxarts-free", { value: null, reported_at: 10 });
  caps.set("x.host.disk-orphan-used", { value: 9, reported_at: 8 });
  caps.set("x.host.other", { value: 12 });
  const device = { endpoints: [{ number: 4, capabilities: [...caps].map(([id, c]) => ({ id, ...c })) }] };
  assert.deepEqual(presentation(device).other.flatMap(e => e.capabilities.map(c => c.id)), ["x.host.other"]);
  caps.get("x.host.disk-backup-total").reported_at = 9;
  assert.deepEqual(hostVolumes(caps).map(v => v.label), ["Root volume · /", "Volume /data"]);
  caps.get("x.host.disk-backup-total").reported_at = 10;
  assert.equal(hostVolumes(caps).length, 3);
  caps.set("x.host.os-version", { value: "Windows 11" });
  assert.equal(hostVolumes(caps)[0].label, "System drive");
});

test("storage-only grants (endpoint 4) own retired volumes, avoid polling them, and alert", () => {
  const d = storageDevice([
    ...rootCaps(),
    ...volumeGroup("data", "/data", 5, 100),
    ...volumeGroup("_53ystem_2f_56olumes_2fxarts", null, null, null),
  ]);
  assert.equal(isHost(d), true);
  const view = presentation(d);
  assert.equal(view.host, true);
  assert.deepEqual(view.other, []);
  const unavailable = view.other.flatMap((e) => e.capabilities).filter((c) => display(c) === "Unavailable");
  assert.deepEqual(unavailable, []);
  assert.deepEqual(polledIds(d), [HOST.diskFree]);
  assert.deepEqual(warnings(d), ["Disk /data 95% full"]);

  const cpu = { status: "collecting", mean: null, coveredMs: 0, lastSampleAt: null, fetchedAt: null, samples: 0 };
  const badHealth = evaluateHostHealth(hostCapabilities(d), cpu, undefined, 0).health;
  assert.equal(badHealth.canClaimHealthy, false);
  assert.deepEqual(offenders(badHealth.signals).map((s) => [s.key, s.level]), [["disk-data", "crit"]]);

  const healthy = storageDevice([...rootCaps(), ...volumeGroup("data", "/data", 50, 100)]);
  assert.equal(evaluateHostHealth(hostCapabilities(healthy), cpu, undefined, 0).health.canClaimHealthy, true);

  // Non-root-only storage grant (no root disk-free capability at all).
  const nonRootOnly = storageDevice([
    ...volumeGroup("data", "/data", 5, 100),
    ...volumeGroup("_53ystem_2f_56olumes_2fxarts", null, null, null),
  ]);
  assert.equal(isHost(nonRootOnly), true);
  assert.deepEqual(presentation(nonRootOnly).other, []);
  assert.deepEqual(polledIds(nonRootOnly), []);
  assert.deepEqual(hostVolumes(hostCapabilities(nonRootOnly)).map((v) => v.label), ["Volume /data"]);
  assert.deepEqual(warnings(nonRootOnly), ["Disk /data 95% full"]);
});

test("hysteresis memory is pruned when a volume leaves so returning paths evaluate fresh", () => {
  const caps = (free) => hostCapabilities(storageDevice([...rootCaps(), ...volumeGroup("data", "/data", free, 100)]));
  const cpu = { status: "collecting", mean: null, coveredMs: 0, lastSampleAt: null, fetchedAt: null, samples: 0 };

  let res = evaluateHostHealth(caps(4), cpu, undefined, 0);
  assert.equal(res.nextLevels["disk-data"], "crit");

  // While continuously present, hysteresis keeps 94.5% critical.
  res = evaluateHostHealth(caps(5.5), cpu, res.nextLevels, 1);
  assert.equal(res.health.signals.find((s) => s.key === "disk-data")?.level, "crit");

  // Once the volume is removed, its hysteresis memory is pruned.
  const removed = hostCapabilities(storageDevice([...rootCaps(), ...volumeGroup("data", null, null, null)]));
  res = evaluateHostHealth(removed, cpu, res.nextLevels, 2);
  assert.equal(res.nextLevels["disk-data"], undefined);
  assert.deepEqual(
    Object.keys(res.nextLevels).sort(),
    res.health.signals.map((s) => s.key).sort(),
  );

  // A returning path at 94.5% starts fresh and reports warning rather than stale critical.
  const back = evaluateHostHealth(caps(5.5), cpu, res.nextLevels, 3);
  assert.equal(back.health.signals.find((s) => s.key === "disk-data")?.level, "warn");
  assert.equal(back.nextLevels["disk-data"], "warn");
});

test("grouping, storage ownership, polling and hysteresis pruning hold over randomized inputs", () => {
  let seed = 7;
  const rnd = (n) => (seed = (seed * 1103515245 + 12345) >>> 0) % n;
  const slugs = ["data", "a-b", "_2f", "free", "used", "mount", "total", "data-used", "x_20y", "-", "a--b"];
  const values = [null, 0, 5, 100, 101, -1, "/m", "C:\\", "rel", "", NaN];
  const cpu = { status: "collecting", mean: null, coveredMs: 0, lastSampleAt: null, fetchedAt: null, samples: 0 };
  let memory;

  for (let i = 0; i < 5000; i++) {
    const list = [];
    if (rnd(4)) list.push(...rootCaps([10, 20, null][rnd(3)]).filter(() => rnd(5)));
    for (const s of slugs) {
      if (rnd(2)) {
        for (const suffix of ["mount", "free", "used", "total"]) {
          if (rnd(6)) list.push(cap(`x.host.disk-${s}-${suffix}`, values[rnd(values.length)], [10, 20, null][rnd(3)]));
        }
      }
    }
    if (rnd(2)) list.push(cap(HOST.cpu, 1));
    const d = storageDevice(list);
    const caps = hostCapabilities(d);
    const vols = hostVolumes(caps);
    const rootAt = caps.get(HOST.diskFree)?.reported_at;

    for (const v of vols) {
      assert.ok(v.label && Number.isFinite(v.percentUsed) && v.percentUsed >= 0 && v.percentUsed <= 100);
      if (v.key === "disk") continue;
      const m = caps.get(`x.host.${v.key}-mount`);
      const f = caps.get(`x.host.${v.key}-free`);
      const t = caps.get(`x.host.${v.key}-total`);
      assert.ok(m && f && t && typeof m.value === "string" && f.value !== null && t.value !== null);
      assert.ok(m.reported_at === f.reported_at && f.reported_at === t.reported_at && (rootAt == null || m.reported_at === rootAt));
    }
    assert.equal(new Set(vols.map((v) => v.key)).size, vols.length);

    const hasAnyDisk = list.some((c) => /^x\.host\.disk-/.test(c.id));
    if (hasAnyDisk) {
      assert.equal(isHost(d), true);
      const leaked = presentation(d).other.flatMap((e) => e.capabilities).filter((c) => /^x\.host\.disk-/.test(c.id));
      assert.deepEqual(leaked, []);
      assert.ok(polledIds(d).every((id) => id === HOST.diskFree || id === HOST.cpu));
    }

    const res = evaluateHostHealth(caps, cpu, memory, i);
    memory = res.nextLevels;
    const signalKeys = new Set(res.health.signals.map((s) => s.key));
    for (const key of Object.keys(memory)) assert.ok(signalKeys.has(key));
  }
});
