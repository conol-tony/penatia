// Hook-level and DOM verification for dynamic volume health caching, hysteresis pruning,
// and storage-only host rendering.
// Run with `node --test test/host-health.test.mjs` from web/ (requires jsdom).
import assert from "node:assert/strict";
import { after, test } from "node:test";
import { JSDOM } from "jsdom";
import { createServer } from "vite";

const dom = new JSDOM("<!doctype html><div id=root></div>", { url: "http://localhost/" });
globalThis.window = dom.window;
globalThis.document = dom.window.document;
globalThis.HTMLElement = dom.window.HTMLElement;
globalThis.SVGElement = dom.window.SVGElement;
globalThis.ResizeObserver ??= class {
  observe() {}
  unobserve() {}
  disconnect() {}
};
globalThis.IS_REACT_ACT_ENVIRONMENT = true;

const server = await createServer({
  configFile: false,
  optimizeDeps: { noDiscovery: true },
  server: { middlewareMode: true, hmr: false, watch: null },
});
after(() => server.close());

const host = await server.ssrLoadModule("/src/host.ts");
const { useHostHealth } = await server.ssrLoadModule("/src/hostHealth.ts");
const { AllReadings, HostView } = await server.ssrLoadModule("/src/HostView.tsx");
const { RANGES } = await server.ssrLoadModule("/src/Toolbar.tsx");
const React = (await import("react")).default;
const { createRoot } = await import("react-dom/client");
const { act } = await import("react");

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
  cap(host.HOST.diskFree, free, at),
  cap(host.HOST.diskUsed, total - free, at),
  cap(host.HOST.diskTotal, total, at),
];

const makeDevice = (caps, id = 5) => ({
  id,
  name: "mac",
  vendor: null,
  model: null,
  plugin: "dev.conol.host",
  availability: "available",
  lifecycle: "ready",
  endpoints: [{ number: 4, device_type: 0, label: "Storage", capabilities: caps }],
});

async function mountHealthHook(initialDevices) {
  let latest;
  function Probe({ devices }) {
    latest = useHostHealth("token", devices, true, Date.now());
    return null;
  }
  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);
  const render = async (devices) => {
    await act(async () => {
      root.render(React.createElement(Probe, { devices }));
    });
    await act(async () => {});
  };
  await render(initialDevices);
  return {
    render,
    health: () => latest,
    unmount: async () => {
      await act(async () => {
        root.unmount();
      });
      container.remove();
    },
  };
}

const offenderPhrases = (healthMap, id = 5) =>
  host.offenders(healthMap[id]?.signals ?? []).map((s) => `${s.phrase} (${s.level})`);

for (const [label, extra] of [
  ["storage-only host (no CPU or memory)", []],
  ["host without x.host.cpu-percent (no poller)", [cap(host.HOST.memory, 20)]],
  ["host whose CPU telemetry poll keeps failing", [cap(host.HOST.cpu, 3), cap(host.HOST.memory, 20)]],
]) {
  test(`useHostHealth clears critical warning immediately when a volume is removed — ${label}`, async () => {
    globalThis.fetch = async () => {
      throw new Error("offline");
    };
    const h = await mountHealthHook([makeDevice([...extra, ...rootCaps(10), ...volumeGroup("data", "/data", 5, 100, 10)])]);
    assert.deepEqual(offenderPhrases(h.health()), ["Disk /data 95% full (crit)"]);

    // /data is unmounted and cleared while root and extra readings are byte-identical.
    const nextCaps = [
      ...extra.map((c) => ({ ...c, reported_at: 20 })),
      ...rootCaps(20),
      ...volumeGroup("data", null, null, null, 20),
    ];
    await h.render([makeDevice(nextCaps)]);
    assert.deepEqual(offenderPhrases(h.health()), []);
    await h.unmount();
  });
}

test("useHostHealth detects newly appearing critical volumes and fill-level transitions", async () => {
  globalThis.fetch = async () => {
    throw new Error("offline");
  };
  const h = await mountHealthHook([makeDevice([...rootCaps(10)])]);
  assert.deepEqual(offenderPhrases(h.health()), []);
  assert.equal(h.health()[5].canClaimHealthy, true);

  // Volume appears already critical while root is unchanged.
  await h.render([makeDevice([...rootCaps(20), ...volumeGroup("data", "/data", 2, 100, 20)])]);
  assert.deepEqual(offenderPhrases(h.health()), ["Disk /data 98% full (crit)"]);
  assert.equal(h.health()[5].canClaimHealthy, false);

  // Hysteresis holds critical at 94.5% while volume stays present.
  await h.render([makeDevice([...rootCaps(30), ...volumeGroup("data", "/data", 5.5, 100, 30)])]);
  assert.equal(h.health()[5].signals.find((s) => s.key === "disk-data")?.level, "crit");

  // Drops below critClear (94%) -> steps down to warn, then below warnClear (84%) -> ok.
  await h.render([makeDevice([...rootCaps(40), ...volumeGroup("data", "/data", 7, 100, 40)])]);
  assert.equal(h.health()[5].signals.find((s) => s.key === "disk-data")?.level, "warn");

  await h.render([makeDevice([...rootCaps(50), ...volumeGroup("data", "/data", 20, 100, 50)])]);
  assert.deepEqual(offenderPhrases(h.health()), []);
  assert.equal(h.health()[5].canClaimHealthy, true);

  await h.unmount();
});

test("useHostHealth prunes hysteresis state when a volume leaves and returns at 94.5%", async () => {
  globalThis.fetch = async () => {
    throw new Error("offline");
  };
  const h = await mountHealthHook([makeDevice([...rootCaps(10), ...volumeGroup("data", "/data", 4, 100, 10)])]);
  assert.equal(h.health()[5].signals.find((s) => s.key === "disk-data")?.level, "crit");

  // Volume removed.
  await h.render([makeDevice([...rootCaps(20), ...volumeGroup("data", null, null, null, 20)])]);
  assert.deepEqual(offenderPhrases(h.health()), []);

  // Same path returns at 94.5% -> must evaluate fresh as warn, not stale crit.
  await h.render([makeDevice([...rootCaps(30), ...volumeGroup("data", "/data", 5.5, 100, 30)])]);
  assert.equal(h.health()[5].signals.find((s) => s.key === "disk-data")?.level, "warn");
  await h.unmount();
});

test("HostView and AllReadings render storage-only grants without CPU charts or Unavailable retired series", async () => {
  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);

  const now = 1_700_000_000_000;
  const cpu = { status: "collecting", mean: null, coveredMs: 0, lastSampleAt: null, fetchedAt: null, samples: 0 };

  // Case 1: endpoint 4 with root + live /data + retired group.
  const deviceWithRoot = makeDevice([
    ...rootCaps(now),
    ...volumeGroup("data", "/data", 5, 100, now),
    ...volumeGroup("_53ystem_2f_56olumes_2fxarts", null, null, null, now),
  ]);
  const healthWithRoot = host.evaluateHostHealth(host.hostCapabilities(deviceWithRoot), cpu, undefined, now).health;
  const history = {
    device: 5,
    from: now - 3_600_000,
    to: now,
    bucket_ms: 60_000,
    series: [{ endpoint: 4, capability: host.HOST.diskFree, unit: "B", fidelity: "reported", points: [] }],
  };

  await act(async () => {
    root.render(
      React.createElement(
        React.Fragment,
        null,
        React.createElement(HostView, {
          device: deviceWithRoot,
          history,
          hasHistory: true,
          tileHistory: undefined,
          historyFailed: false,
          historyAt: now,
          range: RANGES[1],
          onRange: () => {},
          live: true,
          health: healthWithRoot,
        }),
        React.createElement(AllReadings, { device: deviceWithRoot, now, live: true }),
      ),
    );
  });

  const text = container.textContent ?? "";
  assert.match(text, /Root volume · \//);
  assert.match(text, /Volume \/data/);
  assert.match(text, /Disk \/data 95% full/);
  assert.doesNotMatch(text, /Unavailable/);
  assert.doesNotMatch(text, /_53ystem/);
  assert.equal(container.querySelector("#chart-cpu"), null);
  assert.notEqual(container.querySelector("#chart-disk"), null);

  // Case 2: endpoint 4 with ONLY non-root /data (no root disk-free capability, no history).
  const nonRootDevice = makeDevice([
    ...volumeGroup("data", "/data", 5, 100, now),
    ...volumeGroup("_53ystem_2f_56olumes_2fxarts", null, null, null, now),
  ]);
  const nonRootHealth = host.evaluateHostHealth(host.hostCapabilities(nonRootDevice), cpu, undefined, now).health;

  await act(async () => {
    root.render(
      React.createElement(HostView, {
        device: nonRootDevice,
        history: undefined,
        hasHistory: false,
        tileHistory: undefined,
        historyFailed: false,
        historyAt: undefined,
        range: RANGES[1],
        onRange: () => {},
        live: true,
        health: nonRootHealth,
      }),
    );
  });

  const nonRootText = container.textContent ?? "";
  assert.match(nonRootText, /Volume \/data/);
  assert.doesNotMatch(nonRootText, /Loading history/);
  assert.notEqual(container.querySelector("#chart-disk"), null);
  assert.equal(container.querySelector('[data-chart-id="disk"]'), null);

  await act(async () => {
    root.unmount();
  });
  container.remove();
});
