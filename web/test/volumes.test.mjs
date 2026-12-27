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
const { hostVolumes, signals, offenders, identity } = await server.ssrLoadModule("/src/host.ts");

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

test("storage is owned by the volume renderer even for retired or partial groups", async () => {
  const { presentation } = await server.ssrLoadModule("/src/model.ts");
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
