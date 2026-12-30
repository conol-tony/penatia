import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";

import {
  claimsForState,
  isValidShellModule,
  ModuleSession,
  parseModuleDescriptor,
  DISCOVERY_TIMEOUT_MS,
  retryDelayMs,
} from "../src/shell/loader.ts";
import { firstHashSegment, pendingClaimsHash } from "../src/shell/routes.ts";

const ORIGIN = "http://127.0.0.1:18120";
const TICKET = "a".repeat(64);
const OTHER_TICKET = "b".repeat(64);
const VALID_SCRIPT = `/api/v1/modules/a/${TICKET}/module.js`;
const VALID_STYLE = `/api/v1/modules/a/${TICKET}/module.css`;

function makeValidModule(overrides = {}) {
  let disposed = 0;
  return {
    id: "mod-a",
    home: "#/private",
    claims: (hash) => hash === "#/private" || hash.startsWith("#/private/"),
    dispose: () => {
      disposed++;
    },
    slots: { page: () => null },
    get disposedCount() {
      return disposed;
    },
    ...overrides,
  };
}

function makeResponse({ status = 200, body = "", url = `${ORIGIN}/api/v1/modules` } = {}) {
  return {
    status,
    ok: status >= 200 && status < 300,
    url,
    text: async () => (typeof body === "string" ? body : JSON.stringify(body)),
  };
}

/** Wait for a condition instead of a fixed pause, which is too short on a busy computer. The assertions follow it. */
async function until(condition) {
  for (let i = 0; i < 400 && !condition(); i++) await new Promise((r) => setTimeout(r, 5));
}

test("shell/routes: pendingClaimsHash claims empty and unknown segments, never shell segments", () => {
  assert.equal(firstHashSegment("#/devices/1"), "devices");
  assert.equal(firstHashSegment("#/locations?manage=1"), "locations");
  assert.equal(firstHashSegment("#/updates"), "updates");
  assert.equal(firstHashSegment("#/"), "");

  assert.equal(pendingClaimsHash(""), true);
  assert.equal(pendingClaimsHash("#"), true);
  assert.equal(pendingClaimsHash("#/"), false);
  assert.equal(pendingClaimsHash("#/devices"), false);
  assert.equal(pendingClaimsHash("#/devices/1"), false);
  assert.equal(pendingClaimsHash("#/locations"), false);
  assert.equal(pendingClaimsHash("#/locations/1/2"), false);
  assert.equal(pendingClaimsHash("#/updates"), false);
  assert.equal(pendingClaimsHash("#/other"), true);
  assert.equal(pendingClaimsHash("#/other/sub?x=1"), true);
});

test("shell/loader: parseModuleDescriptor accepts valid M2 paths and rejects malformed or cross-origin", () => {
  assert.deepEqual(
    parseModuleDescriptor({ modules: [{ id: "m1", script: VALID_SCRIPT, style: VALID_STYLE }] }, ORIGIN),
    { id: "m1", script: VALID_SCRIPT, style: VALID_STYLE },
  );
  assert.deepEqual(
    parseModuleDescriptor({ modules: [{ id: "m1", script: VALID_SCRIPT, style: null }] }, ORIGIN),
    { id: "m1", script: VALID_SCRIPT, style: null },
  );

  // Reject empty, missing, non-M2, wrong ticket, query, fragment, other origin, dot segments
  assert.equal(parseModuleDescriptor({}, ORIGIN), null);
  assert.equal(parseModuleDescriptor({ modules: [] }, ORIGIN), null);
  assert.equal(parseModuleDescriptor({ modules: [{ id: "m1", script: "/assets/app.js", style: null }] }, ORIGIN), null);
  assert.equal(parseModuleDescriptor({ modules: [{ id: "m1", script: `${VALID_SCRIPT}?x=1`, style: null }] }, ORIGIN), null);
  assert.equal(parseModuleDescriptor({ modules: [{ id: "m1", script: `${VALID_SCRIPT}#x`, style: null }] }, ORIGIN), null);
  assert.equal(parseModuleDescriptor({ modules: [{ id: "m1", script: `https://evil.test${VALID_SCRIPT}`, style: null }] }, ORIGIN), null);
  assert.equal(
    parseModuleDescriptor({ modules: [{ id: "m1", script: VALID_SCRIPT, style: `/api/v1/modules/a/${OTHER_TICKET}/module.css` }] }, ORIGIN),
    null,
  );
  assert.equal(
    parseModuleDescriptor({ modules: [{ id: "m1", script: VALID_SCRIPT, style: `${VALID_STYLE}?v=1` }] }, ORIGIN),
    null,
  );
  assert.equal(
    parseModuleDescriptor({ modules: [{ id: "m1", script: `/api/v1/modules/a/${"A".repeat(64)}/module.js`, style: null }] }, ORIGIN),
    null,
  );
});

test("shell/loader: every answer that there is no module resolves to none with zero asset imports", async () => {
  const cases = [
    ["404", async () => makeResponse({ status: 404, body: { error: "not found" } })],
    ["404 with the code of an outage", async () => makeResponse({ status: 404, body: { error: "not found", code: "unavailable" } })],
    ["200 empty modules", async () => makeResponse({ status: 200, body: { modules: [] } })],
  ];

  for (const [label, fetchImpl] of cases) {
    let imported = 0;
    let hostPublished = 0;
    let unauthCalls = 0;
    const session = new ModuleSession(
      "tok",
      () => { unauthCalls++; },
      {
        origin: ORIGIN,
        fetchImpl,
        importModule: async () => { imported++; return { default: makeValidModule() }; },
        loadStyle: async () => () => {},
        publishHost: () => { hostPublished++; },
        discoveryTimeoutMs: 40,
        assetTimeoutMs: 80,
      },
    );
    const snap = await session.start();
    assert.equal(snap.state, "none", `case ${label} should end in none`);
    assert.equal(snap.module, null, `case ${label} should have null module`);
    assert.equal(imported, 0, `case ${label} must not import script`);
    assert.equal(hostPublished, 0, `case ${label} must not publish host`);
    assert.equal(unauthCalls, 0, `case ${label} must not call onUnauthorized`);
    assert.equal(claimsForState(snap.state, snap.module, "#/private"), false);
  }
});

test("shell/loader: a discovery that fails is unavailable, claims the pages and imports nothing", async () => {
  const cases = [
    ["network error", async () => { throw new TypeError("Failed to fetch"); }],
    ["timeout", (_url, init) => new Promise((_res, rej) => init.signal.addEventListener("abort", () => rej(new Error("timeout"))))],
    ["connection lost in the body", async () => ({ ...makeResponse(), text: async () => { throw new TypeError("network error"); } })],
    ["503 of the gateway", async () => makeResponse({ status: 503, body: { error: "The database cannot be reached.", code: "unavailable" } })],
    ["503 HTML", async () => makeResponse({ status: 503, body: "<!doctype html><html></html>" })],
    ["503 without a code", async () => makeResponse({ status: 503, body: { error: "busy" } })],
    ["500", async () => makeResponse({ status: 500, body: { error: "boom" } })],
    ["502", async () => makeResponse({ status: 502, body: "<!doctype html><html></html>" })],
    ["429", async () => makeResponse({ status: 429 })],
    // A usable status with a body that is no list of modules: something between the gateway and the page answered.
    ["200 HTML", async () => makeResponse({ body: "<!doctype html><html></html>" })],
    ["200 without a body", async () => makeResponse({ body: "" })],
    ["200 cut off", async () => makeResponse({ body: '{"modules":[' })],
    ["200 empty object", async () => makeResponse({ body: {} })],
    ["200 null", async () => makeResponse({ body: "null" })],
    ["200 empty list without its name", async () => makeResponse({ body: [] })],
    ["200 modules that are no list", async () => makeResponse({ body: { modules: {} } })],
    ["200 module without a script", async () => makeResponse({ body: { modules: [{}] } })],
    ["script outside /api/v1/modules/", async () => makeResponse({ body: { modules: [{ id: "x", script: "/evil.js", style: null }] } })],
    ["cross-origin redirect", async () => makeResponse({ url: "https://other.example/api/v1/modules", body: { modules: [{ id: "x", script: VALID_SCRIPT, style: null }] } })],
    ["cross-origin redirect to an empty list", async () => makeResponse({ url: "https://other.example/api/v1/modules", body: { modules: [] } })],
  ];
  for (const [label, fetchImpl] of cases) {
    let imported = 0;
    let hostPublished = 0;
    let unauth = 0;
    const seen = [];
    const session = new ModuleSession("tok", () => { unauth++; }, {
      origin: ORIGIN,
      fetchImpl,
      importModule: async () => { imported++; return { default: makeValidModule() }; },
      loadStyle: async () => () => {},
      publishHost: () => { hostPublished++; },
      discoveryTimeoutMs: 40,
    });
    session.subscribe((snap) => seen.push(snap.state));
    const snap = await session.start();
    assert.deepEqual([snap.state, snap.module, imported, unauth, seen], ["unavailable", null, 0, 0, ["unavailable"]], label);
    assert.equal(hostPublished, 0, `case ${label} must not publish host`);
    for (const [hash, claimed] of [["", false], ["#", false], ["#/private", true], ["#/", false], ["#/devices/1", false], ["#/locations", false], ["#/updates", false]]) {
      assert.equal(claimsForState(snap.state, snap.module, hash), claimed, `${label} ${hash}`);
    }
  }
});

test("shell/loader: an announced module that does not load is unavailable", async () => {
  const cases = [
    ["script", { importModule: async () => { throw new TypeError("Failed to fetch dynamically imported module"); } }],
    ["invalid module", { importModule: async () => ({ default: {} }) }],
    ["host", { publishHost: () => { throw new Error("no host"); } }],
  ];
  for (const [label, overrides] of cases) {
    let styleRemoved = 0;
    const session = new ModuleSession("tok", () => {}, {
      origin: ORIGIN,
      fetchImpl: async () => makeResponse({ body: { modules: [{ id: "m1", script: VALID_SCRIPT, style: VALID_STYLE }] } }),
      publishHost: () => {},
      importModule: async () => ({ default: makeValidModule() }),
      loadStyle: async () => () => { styleRemoved++; },
      ...overrides,
    });
    assert.equal((await session.start()).state, "unavailable", label);
    assert.equal(styleRemoved, label === "host" ? 0 : 1, label);
  }
});

test("shell/loader: waits longer than the gateway's 4 s and repeats at growing intervals", () => {
  assert.ok(DISCOVERY_TIMEOUT_MS > 5_000);
  assert.deepEqual([0, 1, 2, 3, 50].map(retryDelayMs), [15_000, 30_000, 60_000, 60_000, 60_000]);
});

test("shell/loader: 401 calls onUnauthorized and settles to none", async () => {
  let unauth = 0;
  const session = new ModuleSession(
    "tok",
    () => { unauth++; },
    {
      origin: ORIGIN,
      fetchImpl: async () => makeResponse({ status: 401, body: { error: "unauthorized" } }),
      importModule: async () => ({ default: makeValidModule() }),
      loadStyle: async () => () => {},
      publishHost: () => {},
    },
  );
  const snap = await session.start();
  assert.equal(snap.state, "none");
  assert.equal(unauth, 1);
});

test("shell/loader: valid descriptor publishes host before import, waits for CSS, and disposes cleanly", async () => {
  const order = [];
  let styleRemoved = 0;
  const mod = makeValidModule();
  const session = new ModuleSession(
    "tok",
    () => {},
    {
      origin: ORIGIN,
      fetchImpl: async (_url, init) => {
        assert.equal(init.headers.Authorization, "Bearer tok");
        order.push("fetch");
        return makeResponse({ status: 200, body: { modules: [{ id: "m1", script: VALID_SCRIPT, style: VALID_STYLE }] } });
      },
      publishHost: () => { order.push("host"); },
      importModule: async (url) => {
        assert.equal(url, VALID_SCRIPT);
        order.push("import");
        return { default: mod };
      },
      loadStyle: async (url) => {
        assert.equal(url, VALID_STYLE);
        order.push("style");
        return () => { styleRemoved++; };
      },
    },
  );

  // Pending state claims unknown routes
  assert.equal(claimsForState("pending", null, ""), true);
  assert.equal(claimsForState("pending", null, "#/private"), true);
  assert.equal(claimsForState("pending", null, "#/devices"), false);

  const snap = await session.start();
  assert.equal(snap.state, "loaded");
  assert.equal(snap.module, mod);
  assert.deepEqual(order.slice(0, 3), ["fetch", "host", "import"]);
  assert.equal(claimsForState(snap.state, snap.module, "#/private"), true);
  assert.equal(claimsForState(snap.state, snap.module, "#/other"), false);

  // Disposal is idempotent and removes CSS
  session.invalidate();
  session.invalidate();
  assert.equal(session.snapshot().state, "none");
  assert.equal(mod.disposedCount, 1);
  assert.equal(styleRemoved, 1);
});

test("shell/loader: CSS failure or late JS import disposes module without mounting", async () => {
  // Case 1: CSS fails after JS succeeds -> module disposed, state unavailable
  const mod1 = makeValidModule();
  const s1 = new ModuleSession("tok", () => {}, {
    origin: ORIGIN,
    fetchImpl: async () => makeResponse({ status: 200, body: { modules: [{ id: "m1", script: VALID_SCRIPT, style: VALID_STYLE }] } }),
    publishHost: () => {},
    importModule: async () => ({ default: mod1 }),
    loadStyle: async () => { throw new Error("css 404"); },
  });
  const snap1 = await s1.start();
  assert.equal(snap1.state, "unavailable");
  assert.equal(mod1.disposedCount, 1);

  // Case 2: Session invalidated while JS import is still in flight -> late module disposed immediately
  let resolveImport;
  const mod2 = makeValidModule();
  let styleRemoved = 0;
  const s2 = new ModuleSession("tok", () => {}, {
    origin: ORIGIN,
    fetchImpl: async () => makeResponse({ status: 200, body: { modules: [{ id: "m1", script: VALID_SCRIPT, style: VALID_STYLE }] } }),
    publishHost: () => {},
    importModule: () => new Promise((r) => { resolveImport = r; }),
    loadStyle: async () => () => { styleRemoved++; },
  });
  const pending = s2.start();
  await until(() => resolveImport);
  s2.invalidate();
  assert.equal(s2.snapshot().state, "none");
  resolveImport({ default: mod2 });
  await pending;
  assert.equal(s2.snapshot().state, "none");
  assert.equal(mod2.disposedCount, 1);
  assert.equal(styleRemoved, 1);

  // Case 3: Asset timeout (both JS + CSS exceed 10 s budget)
  const mod3 = makeValidModule();
  let resolveSlow;
  const s3 = new ModuleSession("tok", () => {}, {
    origin: ORIGIN,
    fetchImpl: async () => makeResponse({ status: 200, body: { modules: [{ id: "m1", script: VALID_SCRIPT, style: null }] } }),
    publishHost: () => {},
    importModule: () => new Promise((r) => { resolveSlow = r; }),
    loadStyle: async () => () => {},
    assetTimeoutMs: 30,
  });
  const p3 = s3.start();
  await until(() => s3.snapshot().state !== "pending");
  assert.equal(s3.snapshot().state, "unavailable");
  resolveSlow({ default: mod3 });
  await p3;
  assert.equal(mod3.disposedCount, 1);
});

test("shell/loader: isValidShellModule rejects missing dispose, missing slots.page, or non-function optional slots", () => {
  assert.equal(isValidShellModule(makeValidModule()), true);
  assert.equal(
    isValidShellModule(makeValidModule({ slots: { page: () => null, topBar: () => null, rail: () => null, tabs: () => null } })),
    true,
  );
  assert.equal(isValidShellModule({ id: "x", home: "#/x", claims: () => false, slots: { page: () => null } }), false);
  assert.equal(isValidShellModule({ id: "x", home: "#/x", claims: () => false, dispose: () => {}, slots: {} }), false);
  assert.equal(isValidShellModule(makeValidModule({ slots: { page: () => null, topBar: "bad" } })), false);
  assert.equal(isValidShellModule(makeValidModule({ slots: { page: () => null, rail: 42 } })), false);
  assert.equal(isValidShellModule(makeValidModule({ slots: { page: () => null, tabs: {} } })), false);
});

test("shell source files contain no forbidden Insights words or private imports", () => {
  const shellDir = path.resolve(import.meta.dirname, "../src/shell");
  const files = fs.readdirSync(shellDir);
  const forbidden = /\b(insights|ledger|wealth|spending|budget|ins-[a-z])\b|Money & work|Hide amounts|\/api\/v1\/insights/i;
  for (const name of files) {
    const content = fs.readFileSync(path.join(shellDir, name), "utf8");
    assert.equal(forbidden.test(content), false, `${name} must contain no private feature word`);
    assert.equal(content.includes("../insights"), false, `${name} must not reference ../insights`);
  }
});
