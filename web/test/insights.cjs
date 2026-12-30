// Browser end-to-end suite for Penatia Insights (CONTRACT.md §§5.1–5.4, §6.3, §§8.1–8.9).
// Run after `npm run build` with Playwright available (NODE_PATH set; never a project dependency).
// Optional argv[2]: directory to write screenshots across widths and colour schemes.

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { AsyncLocalStorage } = require("node:async_hooks");
const { chromium } = require("playwright");
const { canonicalQuery, loadManifest } = require("./fixtures/insights/manifest.cjs");

const ORIGIN = "http://127.0.0.1";
const CLOCK_T = new Date("2026-12-28T01:12:00Z");
// INSIGHTS_BUILD_ROOT points the suite at another build (a folder with dist/ and dist-private/).
const BUILD_ROOT = process.env.INSIGHTS_BUILD_ROOT ? path.resolve(process.env.INSIGHTS_BUILD_ROOT) : path.join(__dirname, "..");
const DIST_DIR = path.join(BUILD_ROOT, "dist");
const PRIVATE_DIR = path.join(BUILD_ROOT, "dist-private");
const FIXTURE_DIR = path.join(__dirname, "fixtures/insights");
const SHOTS_DIR = process.argv[2] ? path.resolve(process.argv[2]) : null;
const UUID_V4_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i;

const manifestLoader = loadManifest(FIXTURE_DIR);
/** The fixtures a regression case opened, so that its report can name the requests they could not answer. */
const caseFixtures = new AsyncLocalStorage();

async function launchBrowser() {
  const channel = process.env.PLAYWRIGHT_CHANNEL;
  if (channel) return chromium.launch({ channel, headless: true });
  try {
    return await chromium.launch({ channel: "chrome", headless: true });
  } catch {
    return chromium.launch({ headless: true });
  }
}

function makeCap(id, value, reportedAt, extra = {}) {
  return {
    id,
    type: "float",
    unit: extra.unit ?? null,
    min: null,
    max: null,
    writable: false,
    can_set: false,
    nullable: true,
    label: extra.label ?? null,
    choices: [],
    fidelity: "reported",
    value,
    reported_at: reportedAt,
    pending: false,
  };
}

function makeBaseDevices(opts = {}) {
  const nowMs = CLOCK_T.getTime();
  const recent = nowMs - 30_000;
  const climateAt = opts.staleClimate ? nowMs - 3_600_000 * 2 : recent;
  return [
    {
      id: 1,
      name: "Workstation",
      plugin: "host",
      model: null,
      vendor: null,
      lifecycle: "ready",
      availability: "available",
      endpoints: [
        {
          number: 1,
          device_type: null,
          label: "Host",
          capabilities: [
            makeCap("x.host.cpu-percent", 18, opts.noDataOnFirst ? null : recent, { unit: "%" }),
            makeCap("x.host.memory-percent", 42, opts.noDataOnFirst ? null : recent, { unit: "%" }),
          ],
        },
      ],
    },
    {
      id: 2,
      name: "Home server",
      plugin: "host",
      model: null,
      vendor: null,
      lifecycle: "ready",
      availability: "available",
      endpoints: [
        {
          number: 1,
          device_type: null,
          label: "Host",
          capabilities: [makeCap("x.host.cpu-percent", 12, recent, { unit: "%" })],
        },
      ],
    },
    {
      id: 3,
      name: "Living room sensor",
      plugin: "climate",
      model: "TH-1",
      vendor: "Acme",
      lifecycle: "ready",
      availability: "available",
      endpoints: [
        {
          number: 1,
          device_type: null,
          label: "Climate",
          capabilities: [
            makeCap("0x0402/0x0000", 24.5, climateAt, { unit: "°C" }),
            makeCap("0x0405/0x0000", 55, climateAt, { unit: "%" }),
          ],
        },
      ],
    },
    {
      id: 4,
      name: "Spare node",
      plugin: "host",
      model: null,
      vendor: null,
      lifecycle: "ready",
      availability: "available",
      endpoints: [],
    },
  ];
}

function makeBaseCatalog() {
  return {
    can_manage: true,
    revision: 3,
    sites: [
      { id: 10, name: "Home" },
      { id: 11, name: "Studio" },
    ],
    rooms: [
      { id: 20, site_id: 10, name: "Desk" },
      { id: 21, site_id: 10, name: "Living room" },
    ],
    placements: [
      { device_id: 1, site_id: 10, room_id: 20 }, // room
      { device_id: 2, site_id: 11, room_id: null }, // site-only
      { device_id: 3, site_id: 10, room_id: 21 }, // room
      { device_id: 4, site_id: null, room_id: null }, // unassigned
    ],
  };
}

function makeHealthyTelemetry(deviceId, searchParams, staleClimate = false) {
  const from = Number(searchParams.get("from")) || CLOCK_T.getTime() - 3_600_000;
  const to = Number(searchParams.get("to")) || CLOCK_T.getTime();
  const buckets = Number(searchParams.get("buckets")) || 60;
  const bucketMs = Math.round((to - from) / buckets);
  const caps = (searchParams.get("capabilities") || "").split(",").filter(Boolean);
  const mid = (idx) => from + Math.floor((idx + 0.5) * bucketMs);
  const series = [];
  for (const cap of caps.length ? caps : ["x.host.cpu-percent"]) {
    if (deviceId === 3 && staleClimate) {
      series.push({ endpoint: 1, capability: cap, unit: cap === "temperature" ? "°C" : "%", points: [] });
      continue;
    }
    const val = cap === "x.host.memory-percent" ? 42 : cap === "temperature" ? 24.5 : cap === "humidity" ? 55 : 18;
    const pts = [];
    for (let i = Math.max(0, buckets - 12); i < buckets; i++) {
      pts.push({ t: mid(i), v: val, min: val - 1, max: val + 1, n: 6 });
    }
    series.push({ endpoint: 1, capability: cap, unit: "%", points: pts });
  }
  return { device: deviceId, from, to, bucket_ms: bucketMs, series };
}

const VALID_TICKET = "a".repeat(64);

function validateStepRequest(stepSpec, hit, rec, rawBuf) {
  const reqSpec = hit.entry.request;
  if (!reqSpec) return;

  if (reqSpec.content_type) {
    if (reqSpec.content_type === "text/csv") {
      assert.equal(
        rec.contentType,
        "text/csv",
        `step ${stepSpec.step}: expected exact Content-Type "text/csv", got "${rec.contentType}"`,
      );
    } else {
      const actualCt = rec.contentType.split(";")[0].trim().toLowerCase();
      assert.equal(
        actualCt,
        reqSpec.content_type,
        `step ${stepSpec.step}: expected Content-Type "${reqSpec.content_type}", got "${rec.contentType}"`,
      );
    }
  }

  if (reqSpec.body !== null) {
    const actual = JSON.parse(rec.postText || "null");
    const expected = { ...reqSpec.body };
    const comparableActual = { ...actual };
    for (const f of stepSpec.ignoreFields ?? []) {
      if (f === "client_id") {
        assert.match(String(actual.client_id ?? ""), UUID_V4_RE, `step ${stepSpec.step}: client_id must be UUID v4`);
      }
      delete expected[f];
      delete comparableActual[f];
    }
    assert.deepEqual(
      comparableActual,
      expected,
      `step ${stepSpec.step}: JSON request body mismatch`,
    );
  }

  if (reqSpec.body_file !== null) {
    const expectedBuf = manifestLoader.readRequestFile(reqSpec.body_file);
    assert.ok(Buffer.isBuffer(rawBuf), `step ${stepSpec.step}: expected raw binary request body`);
    assert.equal(
      Buffer.compare(rawBuf, expectedBuf),
      0,
      `step ${stepSpec.step}: raw CSV bytes did not match ${reqSpec.body_file} (got ${rawBuf.length}B vs ${expectedBuf.length}B)`,
    );
  }
}

function makeFixture(opts = {}) {
  const state = {
    overlay: opts.overlay ?? "base",
    role: opts.role ?? "owner",
    moduleMode: opts.moduleMode ?? "owner", // owner | abort | hang | 500 | 502 | 503 | 503-proxy | 503-slow | 404 | empty-obj | html-200 | empty-modules | malformed | 401
    ticket: opts.ticket ?? VALID_TICKET,
    cssStatus: opts.cssStatus ?? 200,
    cssDelayMs: opts.cssDelayMs ?? 0,
    jsStatus: opts.jsStatus ?? 200,
    holdJsTickets: new Set(opts.holdJsTickets ?? []),
    devices: opts.devices !== undefined ? opts.devices : makeBaseDevices({ staleClimate: opts.staleClimate, noDataOnFirst: opts.noDataOnFirst }),
    devicesStatus: opts.devicesStatus ?? 200,
    catalog: opts.catalog !== undefined ? opts.catalog : makeBaseCatalog(),
    catalogStatus: opts.catalogStatus ?? 200,
    staleClimate: opts.staleClimate ?? false,
    emptyTelemetry: opts.emptyTelemetry ?? false,
    updatesEnabled: opts.updatesEnabled ?? true,
    gone: opts.gone ?? false,
    holdToday: opts.holdToday ?? false,
    // Strictly ordered script queue for writes (and explicitly queued GETs).
    stepQueue: [...(opts.stepQueue ?? [])],
    // Sticky response overrides keyed by "METHOD path?canonQ"
    stickyGets: new Map(),
    // Optional custom handler for non-standard payloads (interop, edge errors): (info) => { status, body, delayMs?, hold?, abort? } | null
    customInsightsHandler: opts.customInsightsHandler ?? null,
    expectedFailPaths: new Set(opts.expectedFailPaths ?? []),
    requests: [],
    externalRequests: [],
    protocolErrors: [],
    orderLog: [],
    heldByTag: new Map(),
    heldCallbacks: [],
  };
  caseFixtures.getStore()?.push(state);

  function releaseHeld(tag) {
    if (tag !== undefined) {
      const list = state.heldByTag.get(tag) ?? [];
      state.heldByTag.delete(tag);
      for (const fn of list) fn();
      return;
    }
    const cbs = state.heldCallbacks.splice(0);
    state.heldByTag.clear();
    for (const fn of cbs) fn();
  }

  async function waitIfHeld(tag) {
    await new Promise((resolve) => {
      const done = () => {
        state.orderLog.push(`released:${tag}`);
        resolve();
      };
      state.heldCallbacks.push(done);
      const bucket = state.heldByTag.get(tag) ?? [];
      bucket.push(done);
      state.heldByTag.set(tag, bucket);
    });
  }

  /** From now on every read answers with one generated state (step `browser-state-<name>`), never with a mix of two. */
  function enterState(name, overlay = state.overlay) {
    const step = `browser-state-${name}`;
    const entries = manifestLoader.manifest.entries.filter((e) => e.step === step && e.overlay === overlay && e.role === state.role);
    assert.ok(entries.length >= 3, `no fixture state ${name} in ${overlay}`);
    for (const e of entries) {
      const hit = manifestLoader.lookup({ overlay, role: state.role, method: "GET", path: e.path, query: e.query, step });
      state.stickyGets.set(`GET ${e.path}?${e.query}`, { status: hit.entry.status, body: hit.body });
    }
  }

  /** A request the fixtures cannot answer fails its own case (assertClean); thrown from here it would end the whole suite. */
  async function handleRoute(routeObj) {
    try {
      await answer(routeObj);
    } catch (err) {
      const error = String(err?.message ?? err);
      state.protocolErrors.push(error);
      await routeObj.fulfill({ status: 500, json: { error } }).catch(() => {});
    }
  }

  async function answer(routeObj) {
    const req = routeObj.request();
    const urlStr = req.url();
    let parsed;
    try {
      parsed = new URL(urlStr);
    } catch {
      state.externalRequests.push(urlStr);
      return routeObj.abort();
    }

    if (parsed.origin !== ORIGIN) {
      state.externalRequests.push(urlStr);
      return routeObj.abort();
    }

    const pathname = parsed.pathname;
    const method = req.method();
    const rawQuery = parsed.search.startsWith("?") ? parsed.search.slice(1) : "";
    const headers = req.headers();
    let postText = null;
    let postBuf = null;
    try {
      postText = req.postData();
      postBuf = req.postDataBuffer();
    } catch {
      postText = null;
      postBuf = null;
    }

    const rec = {
      method,
      pathname,
      rawQuery,
      auth: headers.authorization || "",
      contentType: headers["content-type"] || "",
      postText,
    };
    state.requests.push(rec);

    // Public static assets from web/dist
    if (!pathname.startsWith("/api/")) {
      if (pathname === "/" || pathname === "/index.html") {
        return routeObj.fulfill({
          status: 200,
          contentType: "text/html; charset=utf-8",
          body: fs.readFileSync(path.join(DIST_DIR, "index.html")),
        });
      }
      if (pathname === "/favicon.svg") {
        const iconPath = path.join(DIST_DIR, "favicon.svg");
        if (fs.existsSync(iconPath)) {
          return routeObj.fulfill({
            status: 200,
            contentType: "image/svg+xml",
            body: fs.readFileSync(iconPath),
          });
        }
      }
      if (/^\/assets\/[\w.-]+$/.test(pathname)) {
        const assetPath = path.join(DIST_DIR, pathname.slice(1));
        if (!fs.existsSync(assetPath)) return routeObj.fulfill({ status: 404, body: "not found" });
        const ext = path.extname(assetPath);
        const ct =
          ext === ".js"
            ? "application/javascript; charset=utf-8"
            : ext === ".css"
              ? "text/css; charset=utf-8"
              : "application/octet-stream";
        return routeObj.fulfill({ status: 200, contentType: ct, body: fs.readFileSync(assetPath) });
      }
      return routeObj.abort();
    }

    // M1 discovery: /api/v1/modules
    if (pathname === "/api/v1/modules") {
      state.orderLog.push(`m1:${state.moduleMode}`);
      if (state.moduleMode === "abort") return routeObj.abort("failed");
      if (state.moduleMode === "503") return routeObj.fulfill({ status: 503, json: { error: "The database cannot be reached.", code: "unavailable" } });
      if (state.moduleMode === "hang") return; // never answered; the page gives up by itself
      if (state.moduleMode === "503-slow") {
        // What the gateway does with a database that hangs: its 503 comes after 4 s (CONTRACT.md §2.1).
        await new Promise((r) => setTimeout(r, 4_100));
        return routeObj.fulfill({ status: 503, json: { error: "The database cannot be reached.", code: "unavailable" } }).catch(() => {});
      }
      if (state.moduleMode === "500") return routeObj.fulfill({ status: 500, json: { error: "internal error" } });
      if (state.moduleMode === "502" || state.moduleMode === "503-proxy") {
        return routeObj.fulfill({
          status: Number(state.moduleMode.slice(0, 3)),
          contentType: "text/html; charset=utf-8",
          body: "<!doctype html><html><body>The upstream server did not answer</body></html>",
        });
      }
      if (state.moduleMode === "404") return routeObj.fulfill({ status: 404, json: { error: "not found" } });
      if (state.moduleMode === "401") return routeObj.fulfill({ status: 401, json: { error: "unauthorized" } });
      if (state.moduleMode === "empty-obj") return routeObj.fulfill({ status: 200, json: {} });
      if (state.moduleMode === "html-200") {
        return routeObj.fulfill({
          status: 200,
          contentType: "text/html; charset=utf-8",
          body: "<!doctype html><html><body>SPA fallback</body></html>",
        });
      }
      if (state.moduleMode === "empty-modules") {
        return routeObj.fulfill({ status: 200, json: { modules: [] } });
      }
      if (state.moduleMode === "malformed") {
        return routeObj.fulfill({
          status: 200,
          json: {
            modules: [
              {
                id: "insights",
                home: "#/insights",
                script: "https://evil.example/module.js",
                style: "/api/v1/modules/a/bad/module.css",
              },
            ],
          },
        });
      }
      return routeObj.fulfill({
        status: 200,
        json: {
          modules: [
            {
              id: "insights",
              home: "#/insights",
              script: `/api/v1/modules/a/${state.ticket}/module.js`,
              style: `/api/v1/modules/a/${state.ticket}/module.css`,
            },
          ],
        },
      });
    }

    // M2 private assets
    if (pathname.startsWith("/api/v1/modules/a/")) {
      const m = /^\/api\/v1\/modules\/a\/([0-9a-f]{64})\/(module\.(?:js|css))$/.exec(pathname);
      const reqTicket = m ? m[1] : "";
      if (pathname.endsWith("/module.js")) {
        state.orderLog.push(`m2:js:start:${reqTicket.slice(0, 4)}`);
        if (state.holdJsTickets.has(reqTicket)) {
          state.holdJsTickets.delete(reqTicket);
          await waitIfHeld(`js:${reqTicket}`);
        }
        if (state.jsStatus === "abort") return routeObj.abort("failed");
        if (state.jsStatus === "hang") return;
        if (state.jsStatus !== 200) {
          state.orderLog.push(`m2:js:${state.jsStatus}`);
          return routeObj.fulfill({ status: state.jsStatus, body: "missing" });
        }
        state.orderLog.push("m2:js:200");
        return routeObj.fulfill({
          status: 200,
          contentType: "application/javascript; charset=utf-8",
          body: fs.readFileSync(path.join(PRIVATE_DIR, "module.js")),
        });
      }
      if (pathname.endsWith("/module.css")) {
        state.orderLog.push("m2:css:start");
        if (state.cssDelayMs > 0) await new Promise((r) => setTimeout(r, state.cssDelayMs));
        if (state.cssStatus === "abort") return routeObj.abort("failed");
        if (state.cssStatus !== 200) {
          state.orderLog.push(`m2:css:${state.cssStatus}`);
          return routeObj.fulfill({ status: state.cssStatus, body: "missing" });
        }
        state.orderLog.push("m2:css:200");
        return routeObj.fulfill({
          status: 200,
          contentType: "text/css; charset=utf-8",
          body: fs.readFileSync(path.join(PRIVATE_DIR, "module.css")),
        });
      }
      return routeObj.fulfill({ status: 404, body: "not found" });
    }

    // Standard shell endpoints
    if (pathname === "/api/v1/devices") {
      if (state.devicesStatus !== 200) {
        return routeObj.fulfill({ status: state.devicesStatus, json: { error: "unavailable" } });
      }
      return routeObj.fulfill({ status: 200, json: { devices: state.devices } });
    }
    if (pathname === "/api/v1/provisioning") {
      return routeObj.fulfill({ status: 200, json: { discovered: [], paired: [], agent_updates: state.updatesEnabled } });
    }
    if (pathname === "/api/v1/locations") {
      if (state.catalogStatus !== 200) {
        return routeObj.fulfill({ status: state.catalogStatus, json: { error: "catalog error" } });
      }
      return routeObj.fulfill({ status: 200, json: state.catalog });
    }
    if (pathname === "/api/v1/updates" || pathname.startsWith("/api/v1/agent-updates")) {
      if (!state.updatesEnabled) return routeObj.fulfill({ status: 404, json: { error: "not found" } });
      return routeObj.fulfill({ status: 200, json: { enabled: true, agents: [] } });
    }
    const telMatch = /^\/api\/v1\/devices\/(\d+)\/telemetry$/.exec(pathname);
    if (telMatch) {
      const devId = Number(telMatch[1]);
      if (state.emptyTelemetry) {
        const from = Number(parsed.searchParams.get("from")) || CLOCK_T.getTime() - 3_600_000;
        const to = Number(parsed.searchParams.get("to")) || CLOCK_T.getTime();
        const buckets = Number(parsed.searchParams.get("buckets")) || 60;
        return routeObj.fulfill({
          status: 200,
          json: { device: devId, from, to, bucket_ms: Math.round((to - from) / buckets), series: [] },
        });
      }
      return routeObj.fulfill({ status: 200, json: makeHealthyTelemetry(devId, parsed.searchParams, state.staleClimate) });
    }

    // Insights API endpoints (strictly via manifest.cjs or customInsightsHandler)
    if (pathname.startsWith("/api/v1/insights/")) {
      state.orderLog.push(`insights:${method}:${pathname}`);
      if (state.gone) {
        return routeObj.fulfill({ status: 404, json: { error: "not found" } });
      }
      if (pathname === "/api/v1/insights/today" && state.holdToday) {
        state.holdToday = false;
        await waitIfHeld("today");
      }

      const canonQ = canonicalQuery(pathname, rawQuery, { materialiseDefaults: method === "GET" });

      if (state.customInsightsHandler) {
        const custom = await state.customInsightsHandler({
          method,
          pathname,
          rawQuery,
          canonQ,
          rec,
          postBuf,
          waitIfHeld,
          state,
        });
        if (custom) {
          if (custom.hold) await waitIfHeld(custom.hold);
          if (custom.delayMs) await new Promise((r) => setTimeout(r, custom.delayMs));
          if (custom.abort) return routeObj.abort("failed");
          return routeObj.fulfill({ status: custom.status ?? 200, json: custom.body });
        }
      }

      const isWrite = method !== "GET" && method !== "HEAD";
      const head = state.stepQueue[0];
      const matchesHead =
        head &&
        head.method === method &&
        head.path === pathname &&
        (head.query === undefined || head.query === canonQ);

      if (isWrite || matchesHead) {
        if (!matchesHead) {
          const msg = `Unexpected or out-of-order request ${method} ${pathname}?${canonQ}; expected head=${head ? `${head.method} ${head.path}?${head.query ?? "*"} (${head.step ?? "custom"})` : "<empty queue>"}`;
          state.protocolErrors.push(msg);
          return routeObj.fulfill({ status: 500, json: { error: msg } });
        }
        const stepSpec = state.stepQueue.shift();
        if (stepSpec.hold) await waitIfHeld(stepSpec.hold === true ? stepSpec.step || pathname : stepSpec.hold);
        if (stepSpec.delayMs) await new Promise((r) => setTimeout(r, stepSpec.delayMs));

        if (stepSpec.validateRequest) {
          try {
            stepSpec.validateRequest(rec, postBuf);
          } catch (err) {
            state.protocolErrors.push(String(err));
          }
        }

        if (stepSpec.statusOverride !== undefined) {
          return routeObj.fulfill({
            status: stepSpec.statusOverride,
            json: stepSpec.bodyOverride ?? { error: "simulated error" },
          });
        }

        const hit = manifestLoader.lookup({
          overlay: stepSpec.overlay ?? state.overlay,
          role: state.role,
          method,
          path: pathname,
          query: canonQ,
          step: stepSpec.step,
        });
        try {
          validateStepRequest(stepSpec, hit, rec, postBuf);
        } catch (err) {
          state.protocolErrors.push(String(err));
        }

        if (stepSpec.after) enterState(stepSpec.after, stepSpec.overlay);
        return routeObj.fulfill({ status: hit.entry.status, json: hit.body });
      }

      const stickyKey = `${method} ${pathname}?${canonQ}`;
      if (state.stickyGets.has(stickyKey)) {
        const s = state.stickyGets.get(stickyKey);
        return routeObj.fulfill({ status: s.status, json: s.body });
      }

      const hit = manifestLoader.lookup({
        overlay: state.overlay,
        role: state.role,
        method,
        path: pathname,
        query: canonQ,
        step: "",
      });
      return routeObj.fulfill({ status: hit.entry.status, json: hit.body });
    }

    return routeObj.fulfill({ status: 404, json: { error: `unhandled ${pathname}` } });
  }

  return { state, handleRoute, releaseHeld, enterState };
}

async function openApp(browser, fixture, opts = {}) {
  const width = opts.width ?? 1440;
  const height = opts.height ?? 900;
  const colorScheme = opts.colorScheme ?? "dark";
  const reducedMotion = opts.reducedMotion ?? "reduce";
  const hash = opts.hash ?? "";
  const token = opts.token !== undefined ? opts.token : "owner-token-123";
  const preStorage = opts.preStorage ?? {};
  const preSession = opts.preSession ?? {};

  const context = await browser.newContext({
    viewport: { width, height },
    colorScheme,
    reducedMotion,
    hasTouch: Boolean(opts.hasTouch),
  });

  await context.addInitScript(
    ({ tok, extra, sess }) => {
      try {
        if (tok !== null) localStorage.setItem("penatia.token", tok);
        for (const [k, v] of Object.entries(extra)) {
          localStorage.setItem(k, v);
        }
        for (const [k, v] of Object.entries(sess)) {
          sessionStorage.setItem(k, v);
        }
      } catch {
        // ignore
      }
    },
    { tok: token, extra: preStorage, sess: preSession },
  );

  const page = await context.newPage();
  page.setDefaultTimeout(10_000);
  await page.clock.install({ time: CLOCK_T });

  const consoleErrors = [];
  const pageErrors = [];
  const failedRequests = [];

  page.on("console", (msg) => {
    if (msg.type() === "error") consoleErrors.push(msg.text());
  });
  page.on("pageerror", (err) => pageErrors.push(String(err)));
  page.on("requestfailed", (req) => {
    const errText = req.failure()?.errorText || "";
    if (errText === "net::ERR_ABORTED") return;
    const pathname = (() => {
      try {
        return new URL(req.url()).pathname;
      } catch {
        return req.url();
      }
    })();
    if (!fixture.state.expectedFailPaths.has(pathname)) {
      failedRequests.push(`${req.method()} ${req.url()} (${errText})`);
    }
  });
  page.on("response", (res) => {
    if (res.status() >= 400) {
      const pathname = (() => {
        try {
          return new URL(res.url()).pathname;
        } catch {
          return res.url();
        }
      })();
      if (!fixture.state.expectedFailPaths.has(pathname)) {
        failedRequests.push(`HTTP ${res.status()} ${res.request().method()} ${pathname}`);
      }
    }
  });

  await page.route("**/*", fixture.handleRoute);
  await page.goto(`${ORIGIN}/${hash}`, { waitUntil: "domcontentloaded" });

  async function assertClean(label = "") {
    assert.equal(fixture.state.protocolErrors.length, 0, `${label}: protocol errors: ${fixture.state.protocolErrors.join(" | ")}`);
    assert.equal(
      fixture.state.stepQueue.length,
      0,
      `${label}: unconsumed stepQueue entries: ${fixture.state.stepQueue.map((s) => `${s.method} ${s.path} (${s.step ?? "custom"})`).join(", ")}`,
    );
    assert.equal(fixture.state.externalRequests.length, 0, `${label}: external requests: ${fixture.state.externalRequests.join(", ")}`);
    assert.equal(pageErrors.length, 0, `${label}: page errors: ${pageErrors.join(" | ")}`);
    const unexpectedConsole = consoleErrors.filter((m) => {
      if (fixture.state.expectedFailPaths.size > 0 && /Failed to load resource|status of 4\d\d|status of 5\d\d|ERR_FAILED/.test(m)) {
        return false;
      }
      return true;
    });
    assert.equal(unexpectedConsole.length, 0, `${label}: console errors: ${unexpectedConsole.join(" | ")}`);
    assert.equal(failedRequests.length, 0, `${label}: unexpected failed requests: ${failedRequests.join(" | ")}`);
  }

  return { context, page, assertClean };
}

/** The open page has its report and the source pill its answer; on a busy computer either can come first. */
async function settled(page) {
  await page.waitForFunction(() => {
    const view = document.querySelector(".ins-page");
    const pill = document.querySelector(".ins-sources-btn");
    return view && view.getAttribute("aria-busy") !== "true" && pill && !pill.innerText.includes("Checking");
  });
}

async function assertNoOverflow(page, label) {
  const { scrollWidth, clientWidth } = await page.evaluate(() => ({
    scrollWidth: document.documentElement.scrollWidth,
    clientWidth: document.documentElement.clientWidth,
  }));
  assert.ok(
    scrollWidth <= clientWidth,
    `${label}: horizontal overflow scrollWidth=${scrollWidth} > clientWidth=${clientWidth}`,
  );
}

async function assertStorageBoundary(page, label) {
  const audit = await page.evaluate(async () => {
    const lsKeys = [];
    for (let i = 0; i < localStorage.length; i++) {
      const k = localStorage.key(i);
      if (k) lsKeys.push({ k, v: localStorage.getItem(k) });
    }
    const ssKeys = [];
    for (let i = 0; i < sessionStorage.length; i++) {
      const k = sessionStorage.key(i);
      if (k) ssKeys.push({ k, v: sessionStorage.getItem(k) });
    }
    const idb = typeof indexedDB.databases === "function" ? await indexedDB.databases() : [];
    return {
      lsKeys,
      ssKeys,
      historyState: window.history.state,
      idbNames: idb.map((d) => d.name),
    };
  });

  for (const { k, v } of audit.lsKeys) {
    assert.ok(!/insight|wealth|spending|ledger|hide|money/i.test(k), `${label}: forbidden localStorage key ${k}`);
    assert.ok(!/burnt ends|toast box|298179|468\.90/i.test(v || ""), `${label}: forbidden localStorage value in ${k}`);
  }
  const allowedSessionKeys = new Set(["penatia.insights.hide", "penatia.insights.spending.segment", "penatia.overview.at"]);
  for (const { k, v } of audit.ssKeys) {
    assert.ok(allowedSessionKeys.has(k), `${label}: unexpected sessionStorage key ${k}`);
    assert.ok(!/burnt ends|toast box|298179|2066/i.test(v || ""), `${label}: forbidden sessionStorage value in ${k}`);
  }
  if (audit.historyState && typeof audit.historyState === "object") {
    const keys = Object.keys(audit.historyState);
    assert.ok(
      keys.every((k) => k === "ins"),
      `${label}: unexpected history.state keys: ${keys.join(", ")}`,
    );
    if ("ins" in audit.historyState) {
      assert.equal(typeof audit.historyState.ins, "string", `${label}: history.state.ins must be opaque string`);
      assert.ok(!/toast|burnt|dining|468|2066/i.test(audit.historyState.ins), `${label}: history.state.ins leaked plaintext`);
    }
  }
  for (const name of audit.idbNames) {
    assert.ok(!/insight/i.test(name || ""), `${label}: unexpected IndexedDB ${name}`);
  }
}

async function shot(page, name) {
  if (!SHOTS_DIR) return;
  fs.mkdirSync(SHOTS_DIR, { recursive: true });
  await page.screenshot({ path: path.join(SHOTS_DIR, `${name}.png`), fullPage: true });
}

/** Nothing of this may be read in the shell before the module has loaded. */
const PRIVATE_WORDS = /Insights|Money & work|Wealth|Spending|Budget|Ledger|Activity|Hide amounts/i;

// ---- SUITE 1: Discovery negative states & CSS/JS failures (§5.1, §6.3) ----
async function runDiscoverySuite(browser) {
  console.log("Suite 1: Discovery negative states, 401, CSS/JS failures & public shell preservation");

  for (const mode of ["404", "empty-modules"]) {
    const expectedFails = mode === "404" ? ["/api/v1/modules"] : [];
    const fix = makeFixture({ moduleMode: mode, expectedFailPaths: expectedFails });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 390,
      height: 844,
      hash: "#/insights",
    });

    await page.waitForSelector("header.page-title h1", { timeout: 5000 });
    await page.waitForTimeout(200);

    const m1Reqs = fix.state.requests.filter((r) => r.pathname === "/api/v1/modules");
    const m2Reqs = fix.state.requests.filter((r) => r.pathname.startsWith("/api/v1/modules/a/"));
    const insReqs = fix.state.requests.filter((r) => r.pathname.startsWith("/api/v1/insights/"));
    assert.equal(m1Reqs.length, 1, `mode=${mode}: expected exactly 1 M1 request, got ${m1Reqs.length}`);
    assert.equal(m2Reqs.length, 0, `mode=${mode}: expected 0 M2 requests`);
    assert.equal(insReqs.length, 0, `mode=${mode}: expected 0 Insights API requests`);

    const text = await page.locator("body").innerText();
    assert.ok(!/Money & work|Hide amounts|Spending pace/i.test(text), `mode=${mode}: Insights UI leaked into public shell`);

    const switcherVisible = await page.locator(".switcher-row").isVisible();
    assert.equal(switcherVisible, true, `mode=${mode}: .switcher-row must stay visible without module`);

    await assertClean(`discovery:${mode}`);
    await context.close();
  }

  // A network error or an unusable body does not say that there is no module: the shell says so in neutral words and
  // stays usable.
  for (const mode of ["abort", "empty-obj", "html-200", "malformed"]) {
    const fix = makeFixture({ moduleMode: mode, expectedFailPaths: mode === "abort" ? ["/api/v1/modules"] : [] });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 390, height: 844, hash: "#/insights" });
    await page.getByRole("heading", { name: "This page could not be loaded" }).waitFor({ timeout: 5000 });
    await page.waitForTimeout(200);
    const count = (prefix) => fix.state.requests.filter((r) => r.pathname.startsWith(prefix)).length;
    assert.equal(count("/api/v1/modules"), 1, `mode=${mode}: expected exactly 1 M1 request and no M2 request`);
    assert.equal(count("/api/v1/insights/"), 0, `mode=${mode}: expected 0 Insights API requests`);
    const text = await page.locator("body").innerText();
    assert.ok(!PRIVATE_WORDS.test(text), `mode=${mode}: Insights UI leaked into public shell: ${text}`);
    assert.equal(await page.locator(".switcher-row").isVisible(), true, `mode=${mode}: .switcher-row must stay visible`);
    await page.evaluate(() => { location.hash = "#/"; });
    await page.locator("header.page-title h1", { hasText: "Overview" }).waitFor();
    await assertClean(`discovery:${mode}`);
    await context.close();
  }

  // 401 on /api/v1/modules returns cleanly to Sign-in screen with zero Insights loaded
  {
    const fix = makeFixture({ moduleMode: "401", expectedFailPaths: ["/api/v1/modules"] });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1280, height: 800, hash: "#/insights" });
    await page.waitForSelector('input[type="password"], input[type="text"]', { timeout: 5000 });
    assert.equal(await page.locator(".ins-page").count(), 0, "401 discovery must not mount Insights");
    assert.equal(fix.state.requests.filter((r) => r.pathname.startsWith("/api/v1/insights/")).length, 0);
    await assertClean("discovery:401");
    await context.close();
  }

  // Failed CSS (404 on module.css) disposes cleanly and shows the neutral message with no private stylesheet
  {
    const fix = makeFixture({
      cssStatus: 404,
      expectedFailPaths: [`/api/v1/modules/a/${VALID_TICKET}/module.css`],
    });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1280, height: 800, hash: "#/insights" });
    await page.getByRole("heading", { name: "This page could not be loaded" }).waitFor({ timeout: 5000 });
    await page.waitForTimeout(150);
    assert.equal(await page.locator('link[href*="/api/v1/modules/a/"]').count(), 0, "failed CSS link must be removed");
    assert.equal(await page.locator(".ins-page").count(), 0, "failed CSS must not mount Insights page");
    await assertClean("discovery:css-404");
    await context.close();
  }

  // Failed JS (404 on module.js) disposes cleanly and removes stylesheet link
  {
    const fix = makeFixture({
      jsStatus: 404,
      expectedFailPaths: [`/api/v1/modules/a/${VALID_TICKET}/module.js`],
    });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1280, height: 800, hash: "#/insights" });
    await page.getByRole("heading", { name: "This page could not be loaded" }).waitFor({ timeout: 5000 });
    await page.waitForTimeout(150);
    assert.equal(await page.locator('link[href*="/api/v1/modules/a/"]').count(), 0, "failed JS must remove private CSS link");
    assert.equal(await page.locator(".ins-page").count(), 0, "failed JS must not mount Insights");
    await assertClean("discovery:js-404");
    await context.close();
  }

  // Delayed CSS must settle BEFORE Insights mounts
  {
    const fix = makeFixture({ cssDelayMs: 250 });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1280, height: 800 });
    await page.waitForSelector(".ins-page h1", { timeout: 5000 });
    assert.equal((await page.locator(".ins-page h1").textContent())?.trim(), "Today");
    const cssIdx = fix.state.orderLog.indexOf("m2:css:200");
    const firstInsIdx = fix.state.orderLog.findIndex((x) => x.startsWith("insights:"));
    assert.ok(cssIdx >= 0 && firstInsIdx > cssIdx, `CSS must finish before Insights API calls: ${fix.state.orderLog.join(",")}`);
    await assertClean("discovery:delayed-css");
    await context.close();
  }
}

// ---- SUITE 2: Base headlines, interactions, charts, accessibility, touch targets & screenshots ----
async function runBaseAndResponsiveSuite(browser) {
  console.log("Suite 2: Base headlines, charts, dialogs, touch targets, responsive matrix & screenshots");

  // Desktop 1440 dark full tour + screenshots + chart/dialog verification
  {
    const fix = makeFixture({ overlay: "base" });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1440, height: 900, colorScheme: "dark" });

    await page.waitForSelector(".ins-page h1", { timeout: 6000 });
    assert.equal(await page.locator(".ins-page h1").textContent(), "Today");
    assert.equal(await page.evaluate(() => location.hash), "#/insights");
    assert.equal(await page.title(), "Today · Penatia");

    await page.waitForFunction(() => document.body.innerText.includes("US$488.29"), null, { timeout: 5000 });
    const todayText = await page.locator("main").innerText();
    for (const expected of ["US$488.29", "S$2,066.25", "vs 1–26 Nov", "S$298,179.55", "Spending pace", "Needs attention", "Shipped", "Machines"]) {
      assert.ok(todayText.includes(expected), `Today missing "${expected}"`);
    }
    // Today tiles must not override screen-reader caveats with truncated aria-label
    const tileInfo = await page.evaluate(() => {
      const tiles = [...document.querySelectorAll(".ins-trio a.ins-tile")];
      return { total: tiles.length, overrides: tiles.filter((a) => a.hasAttribute("aria-label")).length };
    });
    assert.equal(tileInfo.total, 3, "Today must render 3 linked metric tiles");
    assert.equal(tileInfo.overrides, 0, "Today tiles must not hide caveats behind overriding aria-label");

    // Today Shipped has "View as table" disclosure
    const shippedTableSummary = page.locator('section[aria-label="Shipped"] .ins-disclosure summary');
    await shippedTableSummary.click();
    assert.equal(await page.locator('section[aria-label="Shipped"] .ins-table-region').isVisible(), true, "Shipped table must open");
    await shippedTableSummary.click();

    // Rail review badge = 6; top-bar Sources = 1 to check
    assert.equal((await page.locator(".rail .ins-count").textContent())?.trim(), "6", "Rail review badge must show 6");
    assert.ok((await page.locator(".ins-sources-btn").innerText()).includes("1 to check"));

    // Pace switch Personal -> Work & View as table + zero layout jump on hover/focus
    const paceSection = page.locator("section", { has: page.locator("h2", { hasText: "Spending pace" }) });
    const heightBeforeFocus = await page.evaluate(() => document.documentElement.scrollHeight);
    await paceSection.locator("svg[tabindex='0']").first().focus();
    await page.keyboard.press("ArrowRight");
    const heightAfterFocus = await page.evaluate(() => document.documentElement.scrollHeight);
    assert.equal(heightAfterFocus, heightBeforeFocus, "Chart readout must float without shifting page height");
    await page.keyboard.press("Escape");

    await paceSection.getByRole("button", { name: "Work" }).click();
    await page.waitForTimeout(50);
    await paceSection.locator(".ins-disclosure summary").first().click();
    assert.ok(await paceSection.locator(".ins-table-region").first().isVisible(), "Pace table should open");
    await paceSection.locator(".ins-disclosure summary").first().click();
    await paceSection.getByRole("button", { name: "Personal" }).click();

    await assertNoOverflow(page, "today-1440-dark");
    await assertStorageBoundary(page, "today-1440-dark");
    await shot(page, "today-1440-dark");

    // Source status dialog & screenshot
    await page.locator(".ins-sources-btn").click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    const dlgText = await page.locator(".ins-dialog").innerText();
    assert.ok(dlgText.includes("Source status") && dlgText.includes("Gateway") && dlgText.includes("CPF"));
    await shot(page, "sources-dialog-1440-dark");
    await page.keyboard.press("Escape");
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), null, { timeout: 2000 });

    // Activity view: repo expansion, column sort, PR/Run dialogs, UTC date in run rows, zero heatmap jump
    await page.locator('.rail a[href^="#/insights/activity"]').click();
    await page.waitForFunction(() => document.querySelector(".ins-page h1")?.textContent === "Activity", null, { timeout: 5000 });
    await page.waitForFunction(() => document.body.innerText.includes("94"), null, { timeout: 5000 });
    const actText = await page.locator("main").innerText();
    for (const expected of ["94", "92%", "penatia", "Pull requests", "Latest runs"]) {
      assert.ok(actText.includes(expected), `Activity missing "${expected}"`);
    }
    // Latest run rows must include explicit UTC date (e.g. "28 Dec" or "27 Dec")
    const runRowText = await page.locator('table[aria-label="Latest runs"] tbody tr').first().innerText();
    assert.match(runRowText, /\d{1,2}\s+(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)/, `Run row must show date: ${runRowText}`);

    // Heatmap focus/hover causes zero layout shift
    const hmHeightBefore = await page.evaluate(() => document.documentElement.scrollHeight);
    await page.locator(".ins-heat[tabindex='0']").first().focus();
    await page.keyboard.press("End");
    const hmHeightAfter = await page.evaluate(() => document.documentElement.scrollHeight);
    assert.equal(hmHeightAfter, hmHeightBefore, "Heatmap readout must not shift page height");

    // Expand penatia repo -> triggers GET /api/v1/insights/activity/repo
    await page.locator('table[aria-label="Repositories"] tr', { hasText: "penatia" }).locator("button.ins-expand").click();
    await page.waitForFunction(() => document.body.innerText.includes("Fixture PR"), null, { timeout: 4000 });
    assert.ok(fix.state.requests.some((r) => r.pathname === "/api/v1/insights/activity/repo"), "Repo expand must fetch /activity/repo");

    // Open PR detail dialog & close with Escape
    await page.locator("button", { hasText: /Fixture PR/ }).first().click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    assert.ok((await page.locator(".ins-dialog").innerText()).includes("Open on GitHub"));
    await page.keyboard.press("Escape");
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), null, { timeout: 2000 });

    // Sort Repositories table by CI column
    await page.locator('table[aria-label="Repositories"] th button', { hasText: "CI" }).click();
    await page.waitForTimeout(50);

    // Open a Run detail dialog
    await page.getByRole("button", { name: /Show all 8|Show 8/i }).click();
    await page.locator('table[aria-label="Latest runs"] tbody tr button.ins-link').first().click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    assert.ok((await page.locator(".ins-dialog").innerText()).includes("Open on GitHub"));
    await page.keyboard.press("Escape");
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), null, { timeout: 2000 });

    await assertNoOverflow(page, "activity-1440-dark");
    await shot(page, "activity-1440-dark");

    // Spending · Work: budget pill visible ("On track") & provisional sources named
    await page.evaluate(() => { location.hash = "#/insights/spending/work"; });
    await page.waitForFunction(() => document.body.innerText.includes("US$535.15"), null, { timeout: 5000 });
    const workText = await page.locator("main").innerText();
    for (const expected of ["US$488.29", "US$535.15", "US$69.76", "On track", "Anthropic", "OpenAI", "OpenRouter", "AWS", "Fixed bills", "S$634.90", "24 Dec FX"]) {
      assert.ok(workText.includes(expected), `Spending Work missing "${expected}"`);
    }
    assert.ok(/Anthropic.*settling|OpenRouter.*pending/i.test(workText), "Work must name provisional/pending sources");
    await assertNoOverflow(page, "work-1440-dark");
    await shot(page, "work-1440-dark");

    await page.getByRole("button", { name: /Anthropic/i }).first().click();
    await page.waitForFunction(() => document.body.innerText.includes("claude-opus"), null, { timeout: 3000 });
    await page.getByRole("button", { name: /How estimates work/i }).click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    await page.keyboard.press("Escape");

    // Spending · Personal
    await page.evaluate(() => { location.hash = "#/insights/spending/personal"; });
    await page.waitForFunction(() => document.body.innerText.includes("Bank data covered through 26 Dec"), null, { timeout: 5000 });
    const persText = await page.locator("main").innerText();
    for (const expected of ["S$2,066.25", "S$7,200.00", "Income recorded", "To review", "Simply Fitness", "S$92.88", "estimated next charges"]) {
      assert.ok(persText.includes(expected), `Spending Personal missing "${expected}"`);
    }
    await assertNoOverflow(page, "personal-1440-dark");
    await shot(page, "personal-1440-dark");

    // Wealth: Allocation Ring keyboard navigation + View as table + Scope/Currency switch
    await page.locator('.rail a[href^="#/insights/wealth"]').click();
    await page.waitForFunction(() => document.body.innerText.includes("S$298,179.55"), null, { timeout: 5000 });
    const wealthText = await page.locator("main").innerText();
    for (const expected of ["S$298,179.55", "Allocation", "Holdings", "CPF", "Yahoo", "CoinGecko"]) {
      assert.ok(wealthText.includes(expected), `Wealth missing "${expected}"`);
    }
    // Ring single tab stop + arrow keys + Enter opens slice dialog
    const ringSvg = page.locator("#ins-allocation svg.ins-ring[tabindex='0']");
    await ringSvg.focus();
    await page.keyboard.press("ArrowRight");
    await page.keyboard.press("End");
    await page.keyboard.press("Home");
    await page.keyboard.press("Enter");
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    await page.keyboard.press("Escape");
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), null, { timeout: 2000 });
    // Allocation table disclosure
    await page.locator("#ins-allocation .ins-disclosure summary").click();
    assert.equal(await page.locator("#ins-allocation .ins-table-region").isVisible(), true, "Allocation table must open");
    await page.locator("#ins-allocation .ins-disclosure summary").click();

    await assertNoOverflow(page, "wealth-1440-dark");
    await shot(page, "wealth-1440-dark");

    await page.getByRole("button", { name: "Liquid", exact: true }).click();
    await page.waitForFunction(() => location.hash.includes("scope=liquid"), null, { timeout: 3000 });
    await assertNoOverflow(page, "wealth-liquid");
    await page.getByRole("button", { name: "All", exact: true }).click();
    await page.waitForFunction(() => !location.hash.includes("scope=liquid"), null, { timeout: 3000 });
    await page.getByRole("button", { name: "USD", exact: true }).click();
    await page.waitForFunction(() => location.hash.includes("ccy=USD"), null, { timeout: 3000 });
    await page.waitForFunction(() => document.body.innerText.includes("US$"), null, { timeout: 4000 });
    await assertNoOverflow(page, "wealth-usd");

    await assertClean("base-1440-dark");
    await context.close();
  }

  // DayBars positive + negative credit stacking geometry check (Astra #12)
  {
    const baseWork = manifestLoader.lookup({
      overlay: "base",
      method: "GET",
      path: "/api/v1/insights/spending/work",
      query: "fixed=1&range=mtd",
      step: "",
    }).body;
    const creditWork = structuredClone(baseWork);
    creditWork.daily.series[0].values[0] = "100.00";
    creditWork.daily.series[1].values[0] = "-99.00";
    const fix = makeFixture({
      overlay: "base",
      customInsightsHandler: ({ pathname, canonQ }) => {
        if (pathname === "/api/v1/insights/spending/work" && canonQ === "fixed=1&range=mtd") {
          return { status: 200, body: creditWork };
        }
        return null;
      },
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1280,
      height: 850,
      hash: "#/insights/spending/work",
    });
    await page.waitForSelector("main svg[tabindex='0'] rect", { timeout: 5000 });
    const clipped = await page.evaluate(() => {
      const svg = document.querySelector("main svg[tabindex='0']");
      if (!svg) return ["missing svg"];
      const vb = svg.getAttribute("viewBox").split(/\s+/).map(Number);
      const maxH = vb[3];
      const bad = [];
      for (const r of svg.querySelectorAll("rect")) {
        const y = Number(r.getAttribute("y"));
        const h = Number(r.getAttribute("height"));
        if (Number.isFinite(y) && Number.isFinite(h) && (y < 0 || y + h > maxH + 0.5)) {
          bad.push(`y=${y},h=${h},maxH=${maxH}`);
        }
      }
      return bad;
    });
    assert.deepEqual(clipped, [], `DayBars credit stacking clipped bars outside SVG viewBox: ${clipped.join("; ")}`);
    await assertClean("daybars-credit-stacking");
    await context.close();
  }

  // Light scheme 1440 screenshots across all 5 views
  {
    const fix = makeFixture({ overlay: "base" });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1440, height: 900, colorScheme: "light" });
    for (const [slug, hash, marker] of [
      ["today", "#/insights", "US$488.29"],
      ["activity", "#/insights/activity", "94"],
      ["work", "#/insights/spending/work", "US$535.15"],
      ["personal", "#/insights/spending/personal", "Bank data covered through 26 Dec"],
      ["wealth", "#/insights/wealth", "S$298,179.55"],
    ]) {
      await page.evaluate((h) => { location.hash = h; }, hash);
      await page.waitForFunction((m) => document.body.innerText.includes(m), marker, { timeout: 5000 });
      await assertNoOverflow(page, `${slug}-1440-light`);
      await shot(page, `${slug}-1440-light`);
    }
    await assertClean("base-1440-light");
    await context.close();
  }

  // Responsive width matrix: 360, 390, 768, 1024 (dark + light!), 1920
  const matrix = [
    [360, 780, "dark"],
    [360, 780, "light"],
    [390, 844, "dark"],
    [390, 844, "light"],
    [768, 1024, "dark"],
    [768, 1024, "light"],
    [1024, 900, "dark"],
    [1024, 900, "light"],
    [1920, 1080, "dark"],
    [1920, 1080, "light"],
  ];
  const runViewport = async ([w, h, scheme]) => {
    const fix = makeFixture({ overlay: "base" });
    const { context, page, assertClean } = await openApp(browser, fix, { width: w, height: h, colorScheme: scheme });
    for (const [slug, hash, marker] of [
      ["today", "#/insights", "US$488.29"],
      ["activity", "#/insights/activity", "94"],
      ["work", "#/insights/spending/work", "US$535.15"],
      ["personal", "#/insights/spending/personal", "Bank data covered through 26 Dec"],
      ["wealth", "#/insights/wealth", "S$298,179.55"],
    ]) {
      await page.evaluate((h2) => { location.hash = h2; }, hash);
      await page.waitForFunction((m) => document.body.innerText.includes(m), marker, { timeout: 5000 });
      await assertNoOverflow(page, `${slug}-${w}-${scheme}`);
      if (w === 390 && scheme === "dark" && (slug === "today" || slug === "personal")) {
        // Verify phone touch targets in main content meet >= 44px height (Fable #16 / Astra #13)
        const tooSmall = await page.evaluate(() => {
          const selectors = "main .ins-btn, main .ins-link, main .ins-place-link, main .ins-dev-link, main .ins-disclosure summary, main .ins-seg button";
          const out = [];
          for (const el of document.querySelectorAll(selectors)) {
            const rect = el.getBoundingClientRect();
            if (rect.width === 0 || rect.height === 0) continue;
            if (rect.height < 43.5) out.push(`${el.tagName}.${el.className}:${Math.round(rect.height)}px("${el.textContent?.trim().slice(0, 24)}")`);
          }
          return out;
        });
        assert.deepEqual(tooSmall, [], `${slug}-390px: touch targets under 44px: ${tooSmall.join(", ")}`);
      }
      if ([390, 768, 1024].includes(w) || (w === 360 && slug === "today")) {
        await shot(page, `${slug}-${w}-${scheme}`);
      }
    }

    if (w <= 390) {
      assert.equal(await page.locator(".switcher-row").isVisible(), false, `${w}px: .switcher-row must be hidden on Insights`);
      assert.equal(await page.locator(".ins-tabs").isVisible(), true, `${w}px: phone tab bar must be visible`);
      await page.locator(".ins-tabs button", { hasText: "Monitoring" }).click();
      await page.waitForSelector(".ins-dialog", { timeout: 3000 });
      const drawerText = await page.locator(".ins-dialog").innerText();
      for (const item of ["Overview", "Locations", "Workstation", "Home server"]) {
        assert.ok(drawerText.includes(item), `${w}px drawer missing "${item}"`);
      }
      if (w === 390 && scheme === "dark") await shot(page, "monitoring-drawer-390-dark");
      await page.locator(".ins-drawer-nav a", { hasText: "Overview" }).click();
      await page.waitForSelector("header.page-title h1", { timeout: 5000 });
      assert.equal(await page.locator(".switcher-row").isVisible(), true, `${w}px: .switcher-row must reappear on Overview`);
    }

    await assertClean(`responsive-${w}-${scheme}`);
    await context.close();
  };
  // Each viewport has its own browser context, so four run at a time.
  await Promise.all(
    Array.from({ length: 4 }, async () => {
      for (let next = matrix.shift(); next; next = matrix.shift()) await runViewport(next);
    }),
  );
}

// ---- SUITE 3: Hide amounts everywhere (including inside open dialogs & search digits) ----
async function runPrivacySuite(browser) {
  console.log("Suite 3: Hide amounts across all views, dialogs, rule patterns & search digits");
  const fix = makeFixture({ overlay: "base" });
  const { context, page, assertClean } = await openApp(browser, fix, {
    width: 1440,
    height: 900,
    hash: "#/insights/spending/personal?all=1",
  });
  await page.waitForFunction(() => document.body.innerText.includes("S$2,066.25"), null, { timeout: 5000 });

  const searchInput = page.locator('input[type="search"]');
  await searchInput.fill("Burnt Ends");
  assert.equal(await searchInput.inputValue(), "Burnt Ends");

  // Toggle Hide amounts ON
  await page.locator(".ins-privacy-btn").click();
  await page.waitForTimeout(100);
  assert.equal(await page.locator(".ins-privacy-btn").getAttribute("aria-pressed"), "true");
  assert.equal(await searchInput.inputValue(), "", "Hide amounts must clear in-memory search");

  // Typing digits into search under Hide amounts must NOT corrupt to •••• (Fable #11)
  await searchInput.fill("7-Eleven");
  assert.equal(await searchInput.inputValue(), "7-Eleven", "Digits typed into search under Hide amounts must not be corrupted");
  await searchInput.fill("");

  // Open Edit dialog on manual Burnt Ends row (has stored merchant "Burnt Ends" & note "Birthday dinner") — Astra #3 / Fable #12
  await page.locator("tr button.ins-expand").first().click();
  await page.waitForSelector(".ins-dialog", { timeout: 3000 });
  const editDump = await page.evaluate(() => {
    const dlg = document.querySelector(".ins-dialog");
    const inputs = [...dlg.querySelectorAll("input, textarea")].map((el) => el.value).join(" ");
    const datalists = dlg.querySelectorAll("datalist option").length;
    return { text: dlg.innerText, inputs, datalists };
  });
  assert.ok(!editDump.text.includes("NTUC FairPrice") && !editDump.inputs.includes("Burnt Ends"), "Edit dialog must conceal stored merchant under Hide amounts");
  assert.ok(!editDump.text.includes("Birthday dinner") && !editDump.inputs.includes("Birthday dinner"), "Edit dialog must conceal stored note under Hide amounts");
  assert.equal(editDump.datalists, 0, "Edit dialog must omit recent-merchant datalist under Hide amounts");
  await page.keyboard.press("Escape");
  await page.waitForFunction(() => !document.querySelector(".ins-dialog"), null, { timeout: 2000 });

  // Open Edit dialog specifically on Burnt Ends (id 116) via Uniqlo/note row to verify concealed note button
  // Open Categorise dialog on review item & verify rule pattern is masked (Fable #12)
  const prevHit = manifestLoader.lookup({
    overlay: "base",
    method: "GET",
    path: "/api/v1/insights/ledger/rules/preview",
    query: "category=Dining&transaction_id=93",
    step: "a11-success/002",
  });
  fix.state.stickyGets.set(
    "GET /api/v1/insights/ledger/rules/preview?category=Dining&transaction_id=93",
    { status: prevHit.entry.status, body: prevHit.body },
  );
  await page.locator("#ins-review button", { hasText: /Choose category/i }).last().click();
  await page.waitForSelector(".ins-dialog", { timeout: 3000 });
  await page.locator(".ins-dialog select").first().selectOption("Dining");
  await page.locator('.ins-dialog input[type="checkbox"]').check();
  await page.waitForTimeout(150);
  const catDlgText = await page.locator(".ins-dialog").innerText();
  assert.ok(!catDlgText.includes("SQ *KIOSK"), `Categorise dialog leaked rule pattern under Hide amounts: ${catDlgText}`);
  assert.ok(catDlgText.includes("••••"), "Categorise dialog must mask rule pattern as ••••");
  await page.keyboard.press("Escape");
  await page.waitForFunction(() => !document.querySelector(".ins-dialog"), null, { timeout: 2000 });

  // Check Personal, Today, Work, Wealth — no sensitive figures or aria-labels leak
  const forbiddenAmounts = ["2,066.25", "7,200.00", "488.29", "535.15", "634.90", "298,179.55", "1.30025", "69.76"];
  for (const [slug, hash] of [
    ["personal", "#/insights/spending/personal"],
    ["today", "#/insights"],
    ["work", "#/insights/spending/work"],
    ["wealth", "#/insights/wealth"],
  ]) {
    await page.evaluate((h) => { location.hash = h; }, hash);
    await settled(page);
    await page.waitForTimeout(250);
    const bodyText = await page.locator("main").innerText();
    const ariaDump = await page.evaluate(() =>
      [...document.querySelectorAll("main [aria-label]")].map((el) => el.getAttribute("aria-label")).join(" "),
    );
    for (const num of forbiddenAmounts) {
      assert.ok(!bodyText.includes(num), `Hide amounts leaked "${num}" in text on ${slug}`);
      assert.ok(!ariaDump.includes(num), `Hide amounts leaked "${num}" in aria-label on ${slug}`);
    }
    assert.ok(bodyText.includes("••••"), `Hide amounts must display mask on ${slug}`);
  }

  // Toggle Hide amounts OFF -> amounts return
  await page.locator(".ins-privacy-btn").click();
  await page.waitForFunction(() => document.body.innerText.includes("S$298,179.55"), null, { timeout: 3000 });
  await assertStorageBoundary(page, "privacy");
  await assertClean("privacy");
  await context.close();
}

// ---- SUITE 4: URL restore, Preferences, Filter validation, Place links & Keyboard ----
async function runNavigationPlaceAndKeyboardSuite(browser) {
  console.log("Suite 4: URL restore, saved spending segment, filter validation, place links & keyboard");

  // 1. Direct #/insights/spending with saved "personal" segment MUST open Personal without fetching Work (Astra #8)
  {
    const fix = makeFixture({ overlay: "base" });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/spending",
      preSession: { "penatia.insights.spending.segment": "personal" },
    });
    await page.waitForFunction(() => document.body.innerText.includes("Bank data covered through 26 Dec"), null, { timeout: 5000 });
    assert.ok((await page.evaluate(() => location.hash)).startsWith("#/insights/spending/personal"));
    assert.equal(
      fix.state.requests.filter((r) => r.pathname === "/api/v1/insights/spending/work").length,
      0,
      "Saved personal segment must NOT fire an initial /spending/work fetch",
    );
    await assertClean("nav:saved-personal-segment");
    await context.close();
  }

  // 2. Unknown Activity repo & out-of-range day + invalid Personal category stripped cleanly (Astra #8 / Fable #6)
  {
    const fix = makeFixture({ overlay: "base" });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/activity?range=30d&repo=evil/unknown&day=2020-01-01",
    });
    await page.waitForFunction(() => document.body.innerText.includes("94"), null, { timeout: 5000 });
    await page.waitForFunction(() => !location.hash.includes("repo=") && !location.hash.includes("day="), null, { timeout: 3000 });
    assert.equal(
      fix.state.requests.filter((r) => r.pathname === "/api/v1/insights/activity" && r.rawQuery.includes("evil")).length,
      0,
      "Unknown repo must NOT be sent to /activity",
    );
    assert.equal(
      fix.state.requests.filter((r) => r.pathname === "/api/v1/insights/activity/day" && r.rawQuery.includes("2020-01-01")).length,
      0,
      "Out-of-range day must NOT be sent to /activity/day",
    );

    // Invalid Personal category stripped; category click clears search; Back restores search (Astra #8 / Fable M9)
    await page.evaluate(() => { location.hash = "#/insights/spending/personal?category=NotARealCategory"; });
    await page.waitForFunction(() => document.body.innerText.includes("S$2,066.25"), null, { timeout: 5000 });
    await page.waitForFunction(() => !location.hash.includes("category="), null, { timeout: 3000 });

    const searchInput = page.locator('input[type="search"]');
    await searchInput.fill("Grab");
    await page.waitForTimeout(50);
    // Click Dining category row -> must clear search & push category=Dining
    await page.locator("button.ins-category", { hasText: "Dining" }).first().click();
    await page.waitForFunction(() => location.hash.includes("category=Dining"), null, { timeout: 3000 });
    assert.equal(await searchInput.inputValue(), "", "Clicking a category must clear active search text");

    // Browser Back restores previous state on Personal including search text "Grab"
    await page.goBack();
    await page.waitForFunction(() => !location.hash.includes("category=Dining"), null, { timeout: 3000 });
    await page.waitForFunction(() => document.querySelector('input[type="search"]')?.value === "Grab", null, { timeout: 3000 });

    await assertClean("nav:filter-validation-and-back");
    await context.close();
  }

  // 3. URL restore + rail resume + place links (including site links!) + keyboard paths
  {
    const fix = makeFixture({ overlay: "base" });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/spending/work?fixed=0&provider=anthropic",
      preSession: { "penatia.overview.at": "10/20" },
    });
    await page.waitForFunction(() => document.body.innerText.includes("claude-opus"), null, { timeout: 5000 });
    assert.equal(await page.evaluate(() => location.hash), "#/insights/spending/work?range=mtd&provider=anthropic&fixed=0");

    await page.reload({ waitUntil: "domcontentloaded" });
    await page.waitForFunction(() => document.body.innerText.includes("claude-opus"), null, { timeout: 5000 });
    assert.equal(await page.evaluate(() => location.hash), "#/insights/spending/work?range=mtd&provider=anthropic&fixed=0");

    await page.locator('.rail a[href="#/insights"]').click();
    await page.waitForFunction(() => document.querySelector(".ins-page h1")?.textContent === "Today", null, { timeout: 5000 });
    const spendingHref = await page.locator(".rail a", { hasText: "Spending" }).getAttribute("href");
    assert.equal(spendingHref, "#/insights/spending/work?range=mtd&provider=anthropic&fixed=0", "Rail link must resume last query");

    await page.goBack();
    await page.waitForFunction(() => location.hash.includes("provider=anthropic"), null, { timeout: 5000 });
    await page.goForward();
    await page.waitForFunction(() => document.querySelector(".ins-page h1")?.textContent === "Today", null, { timeout: 5000 });

    // Place links on Today Machines (§5.2 + Astra #14: BOTH site links AND room/direct links!)
    await page.waitForSelector('a[href="#/locations/10/20"]', { timeout: 5000 });
    assert.ok((await page.locator('a[href="#/locations/10"]').count()) >= 1, "Site link #/locations/10 missing");
    assert.ok((await page.locator('a[href="#/locations/11"]').count()) >= 1, "Site link #/locations/11 missing");
    assert.equal(await page.locator('a[href="#/locations/11/direct"]').count(), 1, "Site-only link missing");
    assert.equal(await page.locator('a[href="#/locations/unassigned"]').count(), 1, "Unassigned link missing");
    assert.ok((await page.locator('a[href="#/locations"]').count()) >= 1, "Browse locations link missing");
    assert.ok((await page.locator('a[href="#/devices?at=10%2F20"]').count()) >= 1, "Overview resume link must use validated penatia.overview.at");

    // Keyboard: Dialog Tab wrap, Escape close, focus return
    const sourcesBtn = page.locator(".ins-sources-btn");
    await sourcesBtn.focus();
    await page.keyboard.press("Enter");
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    for (let i = 0; i < 6; i++) await page.keyboard.press("Tab");
    assert.equal(await page.evaluate(() => !!document.activeElement?.closest(".ins-dialog")), true, "Tab must stay trapped inside dialog");
    await page.keyboard.press("Escape");
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), null, { timeout: 2000 });
    assert.equal(await page.evaluate(() => document.activeElement?.classList.contains("ins-sources-btn")), true, "Escape must return focus");

    // Keyboard: Activity heatmap arrows, Home, End, Enter
    await page.evaluate(() => { location.hash = "#/insights/activity"; });
    await page.waitForSelector(".ins-heat[tabindex='0']", { timeout: 5000 });
    const hm = page.locator(".ins-heat[tabindex='0']").first();
    await hm.focus();
    await page.keyboard.press("Home");
    await page.keyboard.press("End");
    await page.keyboard.press("ArrowLeft");
    await page.keyboard.press("ArrowRight");
    await page.keyboard.press("ArrowUp");
    await page.keyboard.press("Enter");
    await page.waitForFunction(() => location.hash.includes("day=2026-12-27"), null, { timeout: 3000 });

    await assertClean("nav-place-kbd");
    await context.close();
  }

  // 4. catalog-fail: zero place links rendered on Today Machines
  {
    const fix = makeFixture({ overlay: "base", catalogStatus: 500, expectedFailPaths: ["/api/v1/locations"] });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1440, height: 900 });
    await page.waitForSelector(".ins-page h1", { timeout: 5000 });
    await settled(page);
    await page.waitForTimeout(250);
    assert.equal(await page.locator('main a.ins-place-link, main a[href^="#/locations/"]').count(), 0, "catalog-fail must render zero place links");
    assert.ok((await page.locator(".ins-sources-btn").innerText()).includes("2 to check"));
    await assertClean("catalog-fail");
    await context.close();
  }
}

// ---- SUITE 5: Unified issue key-set agreement, refresh reconciliation & initial failures ----
async function runUnifiedCountAndBlockErrorSuite(browser) {
  console.log("Suite 5: Unified issue key-set agreement, refresh reconciliation & block errors");

  const scenarios = [
    { name: "base (CPF overdue)", opts: { overlay: "base" }, expectedKeys: ["balance:cpf"], expectClear: false },
    { name: "stale-aws", opts: { overlay: "stale-aws" }, expectedKeys: ["balance:cpf", "source:aws"], expectClear: false },
    { name: "partial-qqq", opts: { overlay: "partial-qqq" }, expectedKeys: ["balance:cpf", "price:qqq"], expectClear: false },
    { name: "rows-only-alias", opts: { overlay: "rows-only-alias" }, expectedKeys: ["balance:cpf", "import:dbs_csv"], expectClear: false },
    {
      name: "offline device",
      opts: {
        overlay: "clear",
        devices: makeBaseDevices().map((d) => (d.id === 1 ? { ...d, availability: "unavailable" } : d)),
      },
      expectedKeys: ["device:1"],
      expectClear: false,
    },
    {
      name: "stale climate device",
      opts: { overlay: "clear", staleClimate: true },
      expectedKeys: ["device:3"],
      expectClear: false,
    },
    {
      name: "unavailable catalogue",
      opts: { overlay: "clear", catalogStatus: 500, expectedFailPaths: ["/api/v1/locations"] },
      expectedKeys: ["locations"],
      expectClear: false,
    },
    {
      name: "empty device list",
      opts: { overlay: "clear", devices: [], catalog: { can_manage: true, revision: 1, sites: [], rooms: [], placements: [] } },
      expectedKeys: [],
      expectClear: true,
    },
    {
      name: "connected without data",
      opts: { overlay: "clear", noDataOnFirst: true, emptyTelemetry: true },
      expectedKeys: ["device:1"],
      expectClear: false,
    },
    {
      name: "combined-insights + offline + catalog-fail",
      opts: {
        overlay: "combined-insights",
        devices: makeBaseDevices().map((d) => (d.id === 1 ? { ...d, availability: "unavailable" } : d)),
        catalogStatus: 500,
        expectedFailPaths: ["/api/v1/locations"],
      },
      expectedKeys: ["balance:cpf", "device:1", "locations", "price:qqq", "source:aws"],
      expectClear: false,
    },
    { name: "clear", opts: { overlay: "clear" }, expectedKeys: [], expectClear: true },
  ];

  for (const sc of scenarios) {
    const fix = makeFixture(sc.opts);
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1440, height: 900 });
    await page.waitForSelector(".ins-page h1", { timeout: 5000 });
    await settled(page);
    await page.waitForTimeout(300);

    const expectedCount = sc.expectedKeys.length;
    const topText = await page.locator(".ins-sources-btn").innerText();
    if (expectedCount === 0) {
      assert.ok(topText.includes("Sources current"), `${sc.name}: expected Sources current, got "${topText}"`);
    } else {
      assert.ok(topText.includes(`${expectedCount} to check`), `${sc.name}: expected ${expectedCount} to check, got "${topText}"`);
    }

    // Compare exact issue key-set in Source status dialog
    await page.locator(".ins-sources-btn").click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    const dialogKeys = await page.evaluate(() =>
      [...document.querySelectorAll('.ins-dialog [data-issue-key]')].map((el) => el.getAttribute("data-issue-key")).sort(),
    );
    assert.deepEqual(dialogKeys, [...sc.expectedKeys].sort(), `${sc.name}: dialog keys mismatch`);
    await page.keyboard.press("Escape");
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), null, { timeout: 2000 });

    // Every issue key must also appear in Today's Needs attention
    const attKeys = await page.evaluate(() =>
      [...document.querySelectorAll("[data-attention-key]")].map((el) => el.getAttribute("data-attention-key")),
    );
    assert.deepEqual(
      attKeys.filter((k) => !/^(budget|review)\b/.test(k)).sort(),
      [...sc.expectedKeys].sort(),
      `${sc.name}: Needs attention must list exactly the same issues (budget and review items aside)`,
    );

    const mainText = await page.locator("main").innerText();
    if (sc.expectClear) {
      assert.ok(mainText.includes("Nothing needs you"), `${sc.name}: expected "Nothing needs you"`);
    } else {
      assert.ok(!mainText.includes("Nothing needs you"), `${sc.name}: must NOT show "Nothing needs you"`);
    }

    await assertClean(`count:${sc.name}`);
    await context.close();
  }

  // Refreshing /sources to combined-insights immediately reconciles Today Needs attention (Astra #7)
  {
    const fix = makeFixture({ overlay: "base" });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1440, height: 900 });
    await page.waitForFunction(() => document.querySelector(".ins-sources-btn")?.innerText.includes("1 to check"), null, { timeout: 5000 });
    await settled(page);
    const combinedSources = manifestLoader.lookup({
      overlay: "combined-insights",
      method: "GET",
      path: "/api/v1/insights/sources",
      query: "",
      step: "",
    }).body;
    fix.state.stickyGets.set("GET /api/v1/insights/sources?", { status: 200, body: combinedSources });
    await page.locator(".ins-sources-btn").click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    await page.locator(".ins-dialog").getByRole("button", { name: "Refresh" }).click();
    await page.waitForFunction(() => document.querySelector(".ins-sources-btn")?.innerText.includes("3 to check"), null, { timeout: 4000 });
    await settled(page);
    await page.keyboard.press("Escape");
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), null, { timeout: 2000 });
    const attKeys = await page.evaluate(() =>
      [...document.querySelectorAll("[data-attention-key]")].map((el) => el.getAttribute("data-attention-key")),
    );
    for (const k of ["balance:cpf", "source:aws", "price:qqq"]) {
      assert.ok(attKeys.includes(k), `After /sources refresh, Needs attention must include ${k} (got ${attKeys.join(",")})`);
    }
    await assertClean("count:sources-refresh-reconciles-attention");
    await context.close();
  }

  // Initial /sources 503 shows "Sources unavailable" (NOT "Checking…") with Retry (Fable #14)
  {
    let failSources = true;
    const fix = makeFixture({
      overlay: "base",
      expectedFailPaths: ["/api/v1/insights/sources"],
      customInsightsHandler: ({ pathname }) => {
        if (pathname === "/api/v1/insights/sources" && failSources) {
          return { status: 503, body: { error: "sources down" } };
        }
        return null;
      },
    });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1440, height: 900 });
    await page.waitForFunction(() => document.querySelector(".ins-sources-btn")?.innerText.includes("Sources unavailable"), null, { timeout: 5000 });
    await settled(page);
    const pill = await page.locator(".ins-sources-btn").innerText();
    assert.ok(!pill.includes("Checking"), `Failed /sources must not stay on Checking…: ${pill}`);
    failSources = false;
    await page.locator(".ins-sources-btn").click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    await page.locator(".ins-dialog").getByRole("button", { name: "Retry" }).click();
    await page.waitForFunction(() => document.querySelector(".ins-sources-btn")?.innerText.includes("1 to check"), null, { timeout: 4000 });
    await settled(page);
    await assertClean("count:initial-sources-503");
    await context.close();
  }

  // Initial /devices 503 (gateway offline) immediately flags gateway issue + Machines shows Unknown (Astra #7 / Fable M10)
  {
    const fix = makeFixture({
      overlay: "clear",
      devicesStatus: 503,
      expectedFailPaths: ["/api/v1/devices"],
    });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1440, height: 900 });
    await page.waitForFunction(() => document.querySelector(".ins-sources-btn")?.innerText.includes("1 to check"), null, { timeout: 5000 });
    await settled(page);
    const mainText = await page.locator("main").innerText();
    assert.ok(mainText.includes("Gateway unreachable"), "Offline gateway must appear in Needs attention");
    assert.ok(!mainText.includes("Nothing needs you"), "Offline gateway must never show Nothing needs you");
    await assertClean("count:initial-devices-503");
    await context.close();
  }

  // Block errors: shipped unavailable + review unavailable (Astra #4)
  {
    const baseToday = manifestLoader.lookup({ overlay: "base", method: "GET", path: "/api/v1/insights/today", query: "", step: "" }).body;
    const errToday = structuredClone(baseToday);
    errToday.errors = { shipped: "unavailable", review: "unavailable" };
    errToday.shipped = null;
    errToday.review = null;
    const fix = makeFixture({
      overlay: "base",
      customInsightsHandler: ({ pathname }) => {
        if (pathname === "/api/v1/insights/today") return { status: 200, body: errToday };
        return null;
      },
    });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1440, height: 900 });
    await page.waitForFunction(() => document.body.innerText.includes("US$488.29"), null, { timeout: 5000 });
    const mainText = await page.locator("main").innerText();
    assert.ok(mainText.includes("Shipped") && mainText.includes("Review queue unavailable") && mainText.includes("Retry"));
    assert.equal(await page.locator(".rail .ins-count-warn").textContent(), "!", "Review error must show ! warning badge on Spending rail");
    await assertClean("block-errors:shipped-and-review");
    await context.close();
  }
}

// ---- SUITE 6: All §8.7 overlays, §8.9 UI cases & malformed/error recovery ----
async function runOverlaysSuite(browser) {
  console.log("Suite 6: All §8.7 overlays, §8.9 UI cases & recoverable errors");

  const cases = [
    { overlay: "stale-aws", hash: "#/insights/spending/work", mustInclude: ["Partial", "AWS", "Stale"] },
    { overlay: "error-openai", hash: "#/insights/spending/work", mustInclude: ["OpenAI", "Check the token", "Fetch failed"] },
    { overlay: "unset-openrouter", hash: "#/insights/spending/work", mustInclude: ["Not configured", "OpenRouter"] },
    { overlay: "partial-qqq", hash: "#/insights/wealth?holding=qqq", mustInclude: ["Partial", "QQQ", "No price", "Set price"] },
    { overlay: "no-github", hash: "#/insights/activity", mustInclude: ["GitHub", "not configured"] },
    { overlay: "no-prs", hash: "#/insights/spending/work", mustInclude: ["No merged PRs"] },
    { overlay: "ci-mixed", hash: "#/insights/activity", mustInclude: ["91%", "Timed out"], openTableAndCheck: ["No runs"] },
    { overlay: "awaiting-github", hash: "#/insights/activity", mustInclude: ["Waiting for the first run"] },
    { overlay: "first-failure", hash: "#/insights/activity", mustInclude: ["connection timed out"] },
    { overlay: "new-repo", hash: "#/insights/activity", mustInclude: ["No coverage"] },
    { overlay: "partial-search", hash: "#/insights/activity?range=30d&day=2026-12-27", mustInclude: ["Event lists may be incomplete", "At least 1 commit", "27 Dec"] },
    { overlay: "gap-day", hash: "#/insights/spending/work", mustInclude: ["Partial", "Anthropic"] },
    { overlay: "missing-fx", hash: "#/insights/wealth", mustInclude: ["No rate"] },
    { overlay: "zero-wealth", hash: "#/insights/wealth", mustInclude: ["S$0.00"] },
    { overlay: "no-balance-holding", hash: "#/insights/wealth", mustInclude: ["no balance entered yet"] },
  ];

  for (const c of cases) {
    const fix = makeFixture({ overlay: c.overlay });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1280, height: 850, hash: c.hash });
    await page.waitForSelector(".ins-page", { timeout: 5000 });
    // Wait for the text itself: on a busy computer the detail requests can take longer than a fixed pause.
    await page
      .waitForFunction((all) => all.every((n) => document.querySelector("main").innerText.toLowerCase().includes(n)), c.mustInclude.map((n) => n.toLowerCase()), { timeout: 5000 })
      .catch(() => {}); // the assertions below name what is missing
    const txt = await page.locator("main").innerText();
    for (const needle of c.mustInclude) {
      assert.ok(txt.toLowerCase().includes(needle.toLowerCase()), `overlay=${c.overlay}: expected "${needle}"`);
    }
    if (c.openTableAndCheck) {
      const summaries = page.locator(".ins-disclosure summary");
      const cnt = await summaries.count();
      for (let i = 0; i < cnt; i++) await summaries.nth(i).click();
      const expandedTxt = await page.locator("main").innerText();
      for (const needle of c.openTableAndCheck) {
        assert.ok(expandedTxt.toLowerCase().includes(needle.toLowerCase()), `overlay=${c.overlay}: expected "${needle}" in tables`);
      }
    }
    if (c.overlay === "missing-fx") {
      await page.evaluate(() => { location.hash = "#/insights/spending/work"; });
      await page.waitForFunction(() => document.body.innerText.includes("US$488.29"), null, { timeout: 5000 });
      assert.ok(!(await page.locator("main").innerText()).includes("24 Dec FX"), "missing-fx: Work must omit FX footer");
    }
    await assertClean(`overlay:${c.overlay}`);
    await context.close();
  }

  // stale-aws on Today must NOT duplicate "AWS, AWS" (Fable #9)
  {
    const fix = makeFixture({ overlay: "stale-aws" });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1280, height: 850, hash: "#/insights" });
    await page.waitForFunction(() => document.body.innerText.includes("US$486.25"), null, { timeout: 5000 });
    const txt = await page.locator(".ins-trio").innerText();
    assert.ok(txt.includes("excludes AWS for 26 Dec (incomplete) and 27–28 Dec (stale)"), `Today Work tile must keep both AWS gaps and their reasons: ${txt}`);
    assert.ok(!/AWS,\s*AWS/i.test(txt), `Today Work tile must not repeat AWS: ${txt}`);
    await assertClean("overlay:stale-aws-today");
    await context.close();
  }

  // pr-earlier on 7d: exact 3 merged in range, 1 opened earlier (Astra #16 / Fable #19)
  {
    const fix = makeFixture({ overlay: "pr-earlier" });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1280,
      height: 850,
      hash: "#/insights/activity?range=7d",
    });
    await page.waitForFunction(() => document.body.innerText.includes("opened earlier"), null, { timeout: 5000 });
    const txt = await page.locator("main").innerText();
    assert.ok(txt.includes("1 opened earlier") || /opened earlier.*1|1.*opened earlier/i.test(txt), `pr-earlier 7d must show 1 opened earlier: ${txt}`);
    await assertClean("overlay:pr-earlier-7d");
    await context.close();
  }

  // missing-usage: specifically assert gpt-5 row usage cell is "—" while gpt-5-mini has tokens
  {
    const fix = makeFixture({ overlay: "missing-usage" });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1280,
      height: 850,
      hash: "#/insights/spending/work?provider=openai",
    });
    await page.waitForFunction(() => document.body.innerText.includes("gpt-5-mini"), null, { timeout: 5000 });
    const gpt5Cells = await page.locator("tr", { has: page.locator("td").first().getByText("gpt-5", { exact: true }) }).first().locator("td").allInnerTexts();
    const miniCells = await page.locator("tr", { hasText: "gpt-5-mini" }).first().locator("td").allInnerTexts();
    assert.ok(gpt5Cells.some((c) => c.trim() === "—"), `gpt-5 row must have — usage cell: ${gpt5Cells.join(" | ")}`);
    assert.ok(miniCells.some((c) => /\d/.test(c) && c.includes("M")), `gpt-5-mini must still show token count: ${miniCells.join(" | ")}`);
    await assertClean("overlay:missing-usage-row");
    await context.close();
  }

  // awaiting-fixed: assert ALL 3 fixed bill rows render with —
  {
    const fix = makeFixture({ overlay: "awaiting-fixed" });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1280,
      height: 850,
      hash: "#/insights/spending/work?provider=fixed",
    });
    await page.waitForFunction(() => document.body.innerText.includes("Waiting for the first run"), null, { timeout: 5000 });
    for (const bill of ["Claude Max", "ChatGPT Plus", "GitHub"]) {
      const cells = await page.locator("tr", { hasText: bill }).first().locator("td").allInnerTexts();
      assert.ok(cells.filter((c) => c.trim() === "—").length >= 2, `awaiting-fixed ${bill} row must show — values: ${cells.join(" | ")}`);
    }
    await assertClean("overlay:awaiting-fixed");
    await context.close();
  }

  // empty-db & no-csv: non-vacuous checks across Today, Activity, Work, Personal, Wealth
  {
    const fix = makeFixture({ overlay: "empty-db" });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1280, height: 850, hash: "#/insights" });
    await page.waitForFunction(() => document.querySelector(".ins-sources-btn")?.innerText.includes("10 to check"), null, { timeout: 5000 });
    await settled(page);
    const todayTxt = await page.locator("main").innerText();
    assert.ok(!todayTxt.includes("S$298,179.55") && !todayTxt.includes("US$488.29") && !todayTxt.includes("Nothing needs you"));
    await page.evaluate(() => { location.hash = "#/insights/wealth"; });
    await page.waitForFunction(() => document.body.innerText.includes("No holdings configured"), null, { timeout: 5000 });
    await page.evaluate(() => { location.hash = "#/insights/activity"; });
    await page.waitForFunction(() => document.body.innerText.includes("GitHub is not configured"), null, { timeout: 5000 });
    await page.evaluate(() => { location.hash = "#/insights/spending/personal"; });
    await page.waitForFunction(() => document.body.innerText.includes("Import CSV"), null, { timeout: 5000 });
    assert.ok(!(await page.locator("main").innerText()).includes("S$0.00"), "empty-db Personal must not show S$0.00");
    await assertClean("overlay:empty-db");
    await context.close();
  }

  {
    const fix = makeFixture({ overlay: "no-csv" });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1280, height: 850, hash: "#/insights/spending/personal" });
    await page.waitForFunction(() => document.body.innerText.includes("Import CSV"), null, { timeout: 5000 });
    const txt = await page.locator("main").innerText();
    assert.ok(txt.includes("no spending total") && !txt.includes("S$0.00"), "no-csv must show empty state, not S$0.00");
    await assertClean("overlay:no-csv");
    await context.close();
  }

  // rows-only-alias: has ocbc-card rows and NO month comparison
  {
    const fix = makeFixture({ overlay: "rows-only-alias" });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1280,
      height: 850,
      hash: "#/insights/spending/personal?all=1",
    });
    await page.waitForFunction(() => document.body.innerText.includes("ocbc-card"), null, { timeout: 5000 });
    const txt = await page.locator("main").innerText();
    assert.ok(!txt.includes("vs 1–26 Nov"), "rows-only-alias must omit month comparison");
    await assertClean("overlay:rows-only-alias");
    await context.close();
  }

  // empty-month: Nov certified empty (S$0.00) vs Oct uncertified empty (—)
  {
    const fix = makeFixture({ overlay: "empty-month" });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1280,
      height: 850,
      hash: "#/insights/spending/personal?month=2026-11",
    });
    await page.waitForFunction(() => document.body.innerText.includes("S$0.00"), null, { timeout: 5000 });
    await page.evaluate(() => { location.hash = "#/insights/spending/personal?month=2026-10"; });
    await page.waitForFunction(() => document.body.innerText.includes("No transactions in October"), null, { timeout: 5000 });
    const octText = await page.locator("main").innerText();
    assert.ok(octText.includes("no spending total") && !octText.includes("S$0.00"));
    await assertClean("overlay:empty-month");
    await context.close();
  }

  // Wealth series: null (both with accounts and with empty accounts) renders cleanly with zero crash (Astra #4)
  {
    const baseWealth = manifestLoader.lookup({
      overlay: "base",
      method: "GET",
      path: "/api/v1/insights/wealth",
      query: "ccy=SGD&range=12m&scope=all",
      step: "",
    }).body;
    let emptyMode = false;
    const fix = makeFixture({
      overlay: "base",
      customInsightsHandler: ({ pathname }) => {
        if (pathname === "/api/v1/insights/wealth") {
          return {
            status: 200,
            body: emptyMode
              ? { ...structuredClone(baseWealth), series: null, accounts: [], allocation: [], total: null }
              : { ...structuredClone(baseWealth), series: null },
          };
        }
        return null;
      },
    });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1280, height: 850, hash: "#/insights/wealth" });
    await page.waitForFunction(() => document.body.innerText.includes("No asset history yet"), null, { timeout: 5000 });
    emptyMode = true;
    await page.evaluate(() => { location.hash = "#/insights/wealth?range=30d&ccy=SGD"; });
    await page.waitForFunction(() => document.body.innerText.includes("No holdings configured"), null, { timeout: 5000 });
    await assertClean("edge:wealth-null-series");
    await context.close();
  }

  // Personal subscriptions: null renders recoverable error with Retry (Astra #4)
  {
    let badPersonal = true;
    const basePersonal = manifestLoader.lookup({
      overlay: "base",
      method: "GET",
      path: "/api/v1/insights/spending/personal",
      query: "month=2026-12",
      step: "",
    }).body;
    const fix = makeFixture({
      overlay: "base",
      customInsightsHandler: ({ pathname }) => {
        if (pathname === "/api/v1/insights/spending/personal" && badPersonal) {
          return { status: 200, body: { ...structuredClone(basePersonal), subscriptions: null } };
        }
        return null;
      },
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1280,
      height: 850,
      hash: "#/insights/spending/personal",
    });
    await page.waitForFunction(() => document.body.innerText.includes("Personal spending unavailable"), null, { timeout: 5000 });
    badPersonal = false;
    await page.locator("main").getByRole("button", { name: "Retry" }).click();
    await page.waitForFunction(() => document.body.innerText.includes("S$2,066.25"), null, { timeout: 5000 });
    await assertClean("edge:personal-null-subscriptions");
    await context.close();
  }

  // Activity day failure shows Retry & switching days never shows old day's events under new date (Astra #4 / Fable #5)
  {
    let failDay28 = true;
    const fix = makeFixture({
      overlay: "base",
      expectedFailPaths: ["/api/v1/insights/activity/day"],
      customInsightsHandler: ({ pathname, rawQuery }) => {
        if (pathname === "/api/v1/insights/activity/day" && rawQuery.includes("day=2026-12-28") && failDay28) {
          return { status: 503, body: { error: "day unavailable" } };
        }
        return null;
      },
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1280,
      height: 850,
      hash: "#/insights/activity?range=30d&day=2026-12-27",
    });
    await page.waitForFunction(() => document.body.innerText.includes("27 Dec"), null, { timeout: 5000 });
    // Switch to 2026-12-28 while it fails -> must NOT keep 27 Dec events under 28 Dec header; shows Retry!
    await page.evaluate(() => { location.hash = "#/insights/activity?range=30d&day=2026-12-28"; });
    await page.waitForFunction(() => document.body.innerText.includes("Could not load events for"), null, { timeout: 5000 });
    const dayPanelTxt = await page.locator("#ins-events").innerText();
    assert.ok(!dayPanelTxt.includes("27 Dec"), `Failed new day must not show previous day's data: ${dayPanelTxt}`);
    failDay28 = false;
    await page.locator("#ins-events").getByRole("button", { name: "Retry" }).click();
    await page.waitForFunction(() => document.querySelector("#ins-events")?.innerText.includes("5 commits"), null, { timeout: 5000 });
    await assertClean("edge:activity-day-switch-and-retry");
    await context.close();
  }

  // Activity incomplete repo expansion (lists_complete: false) shows incomplete warning (Fable #7)
  {
    const baseRepo = manifestLoader.lookup({
      overlay: "base",
      method: "GET",
      path: "/api/v1/insights/activity/repo",
      query: "range=30d&repo=fixture%2Fpenatia",
      step: "",
    }).body;
    const incompleteRepo = { ...structuredClone(baseRepo), lists_complete: false };
    const fix = makeFixture({
      overlay: "base",
      customInsightsHandler: ({ pathname }) => {
        if (pathname === "/api/v1/insights/activity/repo") return { status: 200, body: incompleteRepo };
        return null;
      },
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1280,
      height: 850,
      hash: "#/insights/activity",
    });
    await page.waitForFunction(() => document.body.innerText.includes("penatia"), null, { timeout: 5000 });
    await page.locator('table[aria-label="Repositories"] tr', { hasText: "penatia" }).locator("button.ins-expand").click();
    await page.waitForFunction(() => document.body.innerText.includes("incomplete"), null, { timeout: 4000 });
    const txt = await page.locator(".ins-detail").innerText();
    assert.ok(txt.toLowerCase().includes("incomplete") && txt.includes("at least"), `Incomplete repo must warn: ${txt}`);
    await assertClean("edge:activity-repo-incomplete");
    await context.close();
  }

  // Loading state (hold /today): shows skeleton and never flashes "Nothing needs you"
  {
    const fix = makeFixture({ overlay: "clear", holdToday: true });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1280, height: 850 });
    await page.waitForSelector('.ins-page[aria-busy="true"]', { timeout: 5000 });
    assert.ok(!(await page.locator("main").innerText()).includes("Nothing needs you"));
    fix.releaseHeld("today");
    await page.waitForFunction(() => document.body.innerText.includes("Nothing needs you"), null, { timeout: 5000 });
    await assertClean("overlay:loading");
    await context.close();
  }
}

// ---- SUITE 7: Strict Write Flows, Conflicts, Background-Refresh Draft Safety & CSV Imports ----
async function runWriteFlowsSuite(browser) {
  console.log("Suite 7: Strict ordered write flows, conflicts, draft preservation & CSV imports");

  // 1. Add transaction (a09-success) + Retry reusing identical client_id
  {
    const fix = makeFixture({
      overlay: "base",
      expectedFailPaths: ["/api/v1/insights/ledger/transactions"],
      stepQueue: [
        { method: "POST", path: "/api/v1/insights/ledger/transactions", statusOverride: 503, bodyOverride: { error: "try again" } },
        {
          method: "POST",
          path: "/api/v1/insights/ledger/transactions",
          step: "a09-success/002",
          ignoreFields: ["client_id"],
          after: "a09",
        },
      ],
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/spending/personal",
    });
    await page.waitForFunction(() => document.body.innerText.includes("S$2,066.25"), null, { timeout: 5000 });
    await page.getByRole("button", { name: "Add transaction" }).click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    await page.locator('.ins-dialog input[name="merchant"]').fill("Toast Box");
    await page.locator('.ins-dialog input[name="amount"]').fill("6.40");
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForFunction(() => !!document.querySelector(".ins-dialog [role='alert']"), null, { timeout: 3000 });
    assert.ok((await page.locator("main").innerText()).includes("S$2,066.25"), "Failed write must leave figures unchanged");
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), null, { timeout: 4000 });
    await page.waitForFunction(() => document.body.innerText.includes("S$2,072.65"), null, { timeout: 5000 });

    const posts = fix.state.requests.filter((r) => r.method === "POST" && r.pathname === "/api/v1/insights/ledger/transactions");
    assert.equal(posts.length, 2);
    assert.equal(JSON.parse(posts[0].postText).client_id, JSON.parse(posts[1].postText).client_id, "Retried add MUST reuse identical client_id");
    await assertClean("write:a09-retry");
    await context.close();
  }

  // 2. Edit tx 108: background refresh v1->v2 MUST NOT silently overwrite category (Astra #2 / Fable #3) + real invalid_transition!
  {
    const fix = makeFixture({
      overlay: "base",
      expectedFailPaths: ["/api/v1/insights/ledger/transactions/108"],
      stepQueue: [
        // 1st PATCH sends expected_version: 1 with ONLY note: "Gift" (NO category: null!) -> 409 conflict
        {
          method: "PATCH",
          path: "/api/v1/insights/ledger/transactions/108",
          statusOverride: 409,
          bodyOverride: { error: "Transaction was modified elsewhere", code: "conflict" },
          validateRequest: (rec) => {
            assert.deepEqual(JSON.parse(rec.postText), { expected_version: 1, note: "Gift" });
          },
        },
        // 2nd PATCH after explicit reconciliation with flow genuinely changed to "income" -> 422 invalid_transition
        {
          method: "PATCH",
          path: "/api/v1/insights/ledger/transactions/108",
          statusOverride: 422,
          bodyOverride: { error: "A debit bank row cannot be changed to income.", code: "invalid_transition" },
          validateRequest: (rec) => {
            assert.deepEqual(JSON.parse(rec.postText), { expected_version: 2, flow: "income", category: null, note: "Gift" });
          },
        },
        // 3rd PATCH with flow back to "spend" -> 200 success on version 2!
        {
          method: "PATCH",
          path: "/api/v1/insights/ledger/transactions/108",
          step: "browser-noted/001",
          after: "noted",
        },
      ],
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/spending/personal?all=1",
    });
    await page.waitForFunction(() => document.body.innerText.includes("AMZN MKTP SG"), null, { timeout: 5000 });
    await page.locator("tr", { hasText: "AMZN MKTP SG" }).first().locator("button.ins-expand").click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });

    // Background refresh updates tx 108 to v2 (category = Dining) WHILE dialog is open!
    fix.enterState("elsewhere");
    await page.evaluate(() => {
      Object.defineProperty(document, "visibilityState", { configurable: true, value: "visible" });
      document.dispatchEvent(new Event("visibilitychange"));
    });
    await page.waitForTimeout(200);

    // Edit note to "Gift" & submit -> must STILL send expected_version: 1 (validated above!), hit 409, show diff & keep draft
    const noteInput = page.locator('.ins-dialog input[name="note"]');
    await noteInput.fill("Gift");
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForFunction(() => document.querySelector(".ins-dialog")?.innerText.includes("Dining"), null, { timeout: 3000 });
    assert.equal(await noteInput.inputValue(), "Gift", "409 conflict must preserve user draft");

    // Click explicit reconciliation button -> adopts v2 & Dining, keeps draft "Gift"
    await page.locator(".ins-dialog").getByRole("button", { name: /Apply my draft to latest \(v2\)/i }).click();
    assert.equal(await noteInput.inputValue(), "Gift");

    // Genuinely select flow = "income" -> triggers 422 invalid_transition beside flow select!
    await page.locator('.ins-dialog select[name="flow"]').selectOption("income");
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForFunction(() => document.querySelector(".ins-dialog")?.innerText.includes("debit bank row"), null, { timeout: 3000 });

    // Switch flow back to "spend" -> succeeds on v2 without wiping Dining!
    await page.locator('.ins-dialog select[name="flow"]').selectOption("spend");
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), null, { timeout: 4000 });
    await assertLedger(page, "noted");
    await assertClean("write:a10-bg-refresh-conflict-transition");
    await context.close();
  }

  // 3. Categorise tx 93: preview_changed (new digest + notice stays visible!), rule_exists (cat & flow), a11-success
  {
    const basePrev = manifestLoader.lookup({
      overlay: "base",
      method: "GET",
      path: "/api/v1/insights/ledger/rules/preview",
      query: "category=Dining&transaction_id=93",
      step: "a11-success/002",
    }).body;
    const oldDigest = "1".repeat(64);
    const oldPreview = { ...structuredClone(basePrev), preview: oldDigest, matches: [] };
    let previewCalls = 0;

    const fix = makeFixture({
      overlay: "base",
      expectedFailPaths: ["/api/v1/insights/ledger/transactions/93/category"],
      customInsightsHandler: ({ pathname }) => {
        if (pathname === "/api/v1/insights/ledger/rules/preview") {
          previewCalls++;
          return { status: 200, body: previewCalls === 1 ? oldPreview : basePrev };
        }
        return null;
      },
      stepQueue: [
        {
          method: "POST",
          path: "/api/v1/insights/ledger/transactions/93/category",
          statusOverride: 409,
          bodyOverride: { error: "Matching transactions changed since preview.", code: "preview_changed" },
          validateRequest: (rec) => {
            assert.equal(JSON.parse(rec.postText).preview, oldDigest, "First submit must send initial preview digest");
          },
        },
        { method: "POST", path: "/api/v1/insights/ledger/transactions/93/category", step: "browser-rule-exists-flow/001" },
        {
          method: "POST",
          path: "/api/v1/insights/ledger/transactions/93/category",
          step: "a11-success/003",
          after: "a11",
        },
      ],
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/spending/personal",
    });
    await page.waitForFunction(() => document.body.innerText.includes("SQ *KIOSK 0174"), null, { timeout: 5000 });
    await page.locator(".ins-row", { hasText: "SQ *KIOSK 0174" }).first().getByRole("button", { name: /Choose category/i }).click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    await page.locator(".ins-dialog select").first().selectOption("Dining");
    await page.locator('.ins-dialog input[type="checkbox"]').check();
    await page.waitForFunction(() => document.querySelector(".ins-dialog")?.innerText.includes("SQ *KIOSK"), null, { timeout: 3000 });

    // Submit 1 -> 409 preview_changed: refreshes preview AND keeps notice visible (Fable #13)!
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForFunction(() => document.querySelector(".ins-dialog")?.innerText.includes("changed since preview"), null, { timeout: 3000 });
    await page.waitForFunction(() => document.querySelector(".ins-dialog")?.innerText.includes("SQ *KIOSK 0291"), null, { timeout: 3000 });
    assert.ok((await page.locator(".ins-dialog").innerText()).includes("changed since preview"), "preview_changed notice must stay visible after reload");

    // Submit 2 -> rule_exists (flow: transfer) with NEW digest
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForFunction(() => document.querySelector(".ins-dialog")?.innerText.includes("transfer"), null, { timeout: 3000 });

    // Submit 3 -> a11-success with NEW digest (verified strictly against manifest!)
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), null, { timeout: 4000 });
    await page.waitForFunction(() => document.body.innerText.includes("S$389.50"), null, { timeout: 5000 });
    assert.ok(previewCalls >= 2, "preview_changed must trigger a fresh /rules/preview");
    await assertLedger(page, "a11");
    await assertClean("write:a11-categorise");
    await context.close();
  }

  // 4a. Duplicate resolve (a12-success)
  {
    const fix = makeFixture({
      overlay: "base",
      stepQueue: [
        {
          method: "POST",
          path: "/api/v1/insights/ledger/transactions/116/duplicate",
          step: "a12-success/002",
          after: "a12",
        },
      ],
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/spending/personal",
    });
    await page.waitForFunction(() => document.body.innerText.includes("Burnt Ends"), null, { timeout: 5000 });
    await page.locator(".ins-row", { hasText: "Burnt Ends" }).first().getByRole("button", { name: "Compare" }).click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    await page.locator(".ins-dialog").getByRole("button", { name: /Same purchase/i }).click();
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), null, { timeout: 4000 });
    await assertLedger(page, "a12");
    await assertClean("write:a12-duplicate");
    await context.close();
  }

  // 4b. Subscription confirm (a13-success), on the untouched ledger
  {
    const fix = makeFixture({
      overlay: "base",
      stepQueue: [
        {
          method: "PUT",
          path: "/api/v1/insights/ledger/subscriptions/SIMPLY%20FITNESS",
          step: "a13-success/002",
          after: "a13",
        },
      ],
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/spending/personal",
    });
    await waitText(page, "Is Simply Fitness recurring?");
    await page.getByRole("button", { name: "Confirm" }).click();
    await page.waitForFunction(() => document.body.innerText.includes("S$122.78"), null, { timeout: 5000 });
    await assertLedger(page, "a13");
    await assertClean("write:a13-subscription");
    await context.close();
  }

  // 5. CSV Import: strict byte & Content-Type checks, default account from accounts[0], draft survives refresh, dirty + clean + unsupported
  {
    const fix = makeFixture({
      overlay: "base",
      expectedFailPaths: ["/api/v1/insights/ledger/imports/preview"],
      stepQueue: [
        { method: "POST", path: "/api/v1/insights/ledger/imports/preview", step: "browser-unsupported-csv/001" },
        { method: "POST", path: "/api/v1/insights/ledger/imports/preview", step: "browser-dirty-import/001" },
        { method: "POST", path: "/api/v1/insights/ledger/imports", step: "browser-dirty-import/002", after: "dirty" },
      ],
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/spending/personal",
    });
    await page.waitForFunction(() => document.body.innerText.includes("Income recorded"), null, { timeout: 5000 });
    await page.getByRole("button", { name: "Import CSV" }).click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });

    // Background refresh MUST NOT reset Import CSV draft! (Astra #11 / Fable #4)
    await page.locator('.ins-dialog input[name="period_from"]').fill("2026-12-24");
    await page.locator('.ins-dialog input[name="period_to"]').fill("2026-12-28");
    await page.evaluate(() => {
      Object.defineProperty(document, "visibilityState", { configurable: true, value: "visible" });
      document.dispatchEvent(new Event("visibilitychange"));
    });
    await page.waitForTimeout(150);
    assert.equal(await page.locator('.ins-dialog input[name="period_from"]').inputValue(), "2026-12-24", "Refresh must not wipe Import CSV draft");

    // Unsupported layout -> shows columns found; zero confirm POSTs
    await page.locator('.ins-dialog input[type="file"]').setInputFiles(path.join(FIXTURE_DIR, "requests/unsupported-format.csv"));
    await page.locator('.ins-dialog input[type="checkbox"]').uncheck();
    await page.locator(".ins-dialog").getByRole("button", { name: /Preview/i }).click();
    await page.waitForFunction(() => document.querySelector(".ins-dialog")?.innerText.includes("Posting Dt"), null, { timeout: 3000 });
    assert.equal(fix.state.requests.filter((r) => r.pathname === "/api/v1/insights/ledger/imports").length, 0, "Zero confirm POSTs before Confirm");
    await page.locator(".ins-dialog").getByRole("button", { name: /Choose another file/i }).click();

    // Dirty CSV -> preview shows destination account, flow, deciding rule, coverage_after & rejected_rows notice
    await page.locator('.ins-dialog input[type="file"]').setInputFiles(path.join(FIXTURE_DIR, "requests/dbs-savings-dec.csv"));
    const periodCheck = page.locator('.ins-dialog input[type="checkbox"]');
    if (!(await periodCheck.isChecked())) await periodCheck.check();
    await page.locator('.ins-dialog input[name="period_from"]').fill("2026-12-24");
    await page.locator('.ins-dialog input[name="period_to"]').fill("2026-12-28");
    await page.locator(".ins-dialog").getByRole("button", { name: /Preview/i }).click();
    await page.waitForFunction(() => document.querySelector(".ins-dialog")?.innerText.includes("Resulting coverage"), null, { timeout: 3000 });
    const prevDlg = await page.locator(".ins-dialog").innerText();
    assert.ok(prevDlg.includes("dbs-savings") && prevDlg.includes("GRAB") && prevDlg.includes("not be recorded"));
    await page.locator(".ins-dialog").getByRole("button", { name: /Import \d+ new/i }).click();
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), null, { timeout: 4000 });
    await page.waitForFunction(() => document.body.innerText.includes("not recorded"), null, { timeout: 3000 });

    await assertLedger(page, "dirty");
    await assertClean("write:dirty-import");
    await context.close();
  }

  // 5b. Clean CSV into the same untouched ledger -> verified income S$7,200.00
  {
    const fix = makeFixture({
      overlay: "base",
      stepQueue: [
        { method: "POST", path: "/api/v1/insights/ledger/imports/preview", step: "a15-success/002" },
        { method: "POST", path: "/api/v1/insights/ledger/imports", step: "a15-success/003", after: "a15" },
      ],
    });
    const { context, page, assertClean } = await openPersonal(browser, fix);
    await page.getByRole("button", { name: "Import CSV" }).click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    await page.locator('.ins-dialog input[type="file"]').setInputFiles(path.join(FIXTURE_DIR, "requests/dbs-savings-dec-clean.csv"));
    const periodCheck2 = page.locator('.ins-dialog input[type="checkbox"]');
    if (!(await periodCheck2.isChecked())) await periodCheck2.check();
    await page.locator('.ins-dialog input[name="period_from"]').fill("2026-12-24");
    await page.locator('.ins-dialog input[name="period_to"]').fill("2026-12-28");
    await page.locator(".ins-dialog").getByRole("button", { name: /Preview/i }).click();
    await page.waitForFunction(() => document.querySelector(".ins-dialog")?.innerText.includes("dbs-savings-dec-clean.csv"), null, { timeout: 3000 });
    await page.locator(".ins-dialog").getByRole("button", { name: /Import \d+ new/i }).click();
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), null, { timeout: 4000 });
    await page.waitForFunction(() => document.body.innerText.includes("S$2,122.15"), null, { timeout: 5000 });
    const afterText = await page.locator("main").innerText();
    assert.ok(afterText.includes("S$7,200.00") && !afterText.includes("Income recorded"));
    await assertLedger(page, "a15");
    await assertClean("write:a15-import");
    await context.close();
  }

  // 6. ImportCsv default account comes from response accounts[0] (not hardcoded "dbs-savings") (Fable #4)
  {
    const baseP = manifestLoader.lookup({ overlay: "base", method: "GET", path: "/api/v1/insights/spending/personal", query: "month=2026-12", step: "" }).body;
    const altAccountsP = { ...structuredClone(baseP), accounts: ["uob-one", "ocbc-360"] };
    const fix = makeFixture({
      overlay: "base",
      customInsightsHandler: ({ pathname }) => {
        if (pathname === "/api/v1/insights/spending/personal") return { status: 200, body: altAccountsP };
        return null;
      },
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1280,
      height: 850,
      hash: "#/insights/spending/personal",
    });
    await page.waitForFunction(() => document.body.innerText.includes("S$2,066.25"), null, { timeout: 5000 });
    await page.getByRole("button", { name: "Import CSV" }).click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    assert.equal(await page.locator('.ins-dialog input[name="account"]').inputValue(), "uob-one");
    await page.keyboard.press("Escape");
    await assertClean("write:import-default-account");
    await context.close();
  }

  // 7. Wealth manual balance: Home equity draft survives background refresh (Fable Blocking #2!) + a17-success (CPF)
  {
    const fix = makeFixture({
      overlay: "base",
      stepQueue: [
        {
          method: "POST",
          path: "/api/v1/insights/wealth/balances",
          step: "browser-equity/001",
          after: "equity",
        },
        {
          method: "POST",
          path: "/api/v1/insights/wealth/balances",
          step: "browser-equity/002",
          after: "equity-cpf",
        },
      ],
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/wealth",
    });
    await page.waitForFunction(() => document.body.innerText.includes("S$298,179.55"), null, { timeout: 5000 });

    // Open Update balance, select Home equity (prop), trigger background visibilitychange refresh -> MUST stay on prop!
    await page.getByRole("button", { name: "Update a balance" }).click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    await page.locator('.ins-dialog select[name="holding_id"]').selectOption("prop");
    await page.locator('.ins-dialog input[name="amount"]').fill("121000.00");
    await page.evaluate(() => {
      Object.defineProperty(document, "visibilityState", { configurable: true, value: "visible" });
      document.dispatchEvent(new Event("visibilitychange"));
    });
    await page.waitForTimeout(200);
    assert.equal(await page.locator('.ins-dialog select[name="holding_id"]').inputValue(), "prop", "Background refresh MUST NOT reset UpdateBalance account from prop to cpf");
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), null, { timeout: 4000 });

    await waitText(page, "S$299,179.55");
    await waitText(page, "1 to check");

    // Now update CPF: the total holds both balances
    await page.getByRole("button", { name: /Update CPF/i }).first().click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    await page.locator('.ins-dialog input[name="amount"]').fill("52000.00");
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), null, { timeout: 4000 });
    await waitText(page, "S$300,179.55");
    await waitText(page, "Sources current");
    await assertClean("write:balances-and-draft-safety");
    await context.close();
  }

  // 8. Wealth Set price (a18-success on partial-qqq)
  {
    const fix = makeFixture({
      overlay: "partial-qqq",
      stepQueue: [
        {
          method: "POST",
          path: "/api/v1/insights/wealth/prices",
          overlay: "partial-qqq",
          step: "a18-success/002",
          after: "a18",
        },
      ],
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/wealth?holding=qqq",
    });
    await page.waitForFunction(() => document.body.innerText.includes("Set price"), null, { timeout: 5000 });
    await page.getByRole("button", { name: "Set price" }).first().click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    await page.locator('.ins-dialog input[inputmode="decimal"]').fill("677.26");
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), null, { timeout: 4000 });
    await page.waitForFunction(() => document.body.innerText.includes("S$298,179.55"), null, { timeout: 5000 });
    await assertClean("write:a18-price");
    await context.close();
  }
}

// ---- SUITE 8: Blocking Currency Race, Late Module Load, Late Save, Access Loss & Transient Errors ----
async function runAccessLossAndRacesSuite(browser) {
  console.log("Suite 8: Wealth currency-switch race, late module/save, transient 503 vs gone & access loss");

  // 1. BLOCKING (Astra #1 / Fable #1): Wealth SGD->USD held & failing NEVER relabels SGD figures as US$298,179.55!
  {
    let usdAttempts = 0;
    const fix = makeFixture({
      overlay: "base",
      expectedFailPaths: ["/api/v1/insights/wealth"],
      customInsightsHandler: async ({ pathname, canonQ, waitIfHeld }) => {
        if (pathname === "/api/v1/insights/wealth" && canonQ.includes("ccy=USD")) {
          usdAttempts++;
          if (usdAttempts === 1) {
            await waitIfHeld("wealth-usd");
            return { status: 503, body: { error: "wealth usd unavailable" } };
          }
        }
        return null;
      },
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/wealth",
    });
    await page.waitForFunction(() => document.body.innerText.includes("S$298,179.55"), null, { timeout: 5000 });

    // Switch to USD while USD fetch is held in flight
    await page.getByRole("button", { name: "USD", exact: true }).click();
    await page.waitForTimeout(150);
    const loadingText = await page.locator("main").innerText();
    assert.ok(loadingText.includes("S$298,179.55"), "While USD loads, cached SGD figure must keep S$ label");
    assert.ok(!loadingText.includes("US$298,179.55"), "CRITICAL: SGD amount was relabelled as US$ while loading!");

    // Release held USD fetch -> returns 503
    fix.releaseHeld("wealth-usd");
    await page.waitForFunction(() => document.body.innerText.includes("Could not load All · USD"), null, { timeout: 4000 });
    const failedText = await page.locator("main").innerText();
    assert.ok(failedText.includes("S$298,179.55"), "On USD failure, cached SGD figure must stay S$298,179.55");
    assert.ok(!failedText.includes("US$298,179.55"), "CRITICAL: SGD amount was relabelled as US$ after 503 failure!");
    assert.ok(failedText.includes("Keep All · SGD"), "Failed filter switch must offer 'Keep All · SGD'");

    // Retry succeeds with genuine USD total (NOT 298,179.55!)
    await page.locator("main").getByRole("button", { name: "Retry" }).click();
    await page.waitForFunction(() => document.body.innerText.includes("US$229,324"), null, { timeout: 5000 });
    await assertClean("race:wealth-currency-switch-503");
    await context.close();
  }

  // 2. Late save after navigating away MUST NOT pull user back to Wealth or show stale toast (Astra #6 / Fable #17)
  {
    const fix = makeFixture({
      overlay: "base",
      stepQueue: [
        {
          method: "POST",
          path: "/api/v1/insights/wealth/balances",
          step: "a17-success/002",
          hold: "late-cpf",
        },
      ],
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/wealth",
    });
    await page.waitForFunction(() => document.body.innerText.includes("S$298,179.55"), null, { timeout: 5000 });
    await page.getByRole("button", { name: /Update CPF/i }).first().click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    await page.locator('.ins-dialog input[name="amount"]').fill("52000.00");
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForTimeout(100);

    // Leave through the browser BEFORE the save finishes (the dialog itself stays open while saving)
    await page.evaluate(() => { location.hash = "#/insights/activity"; });
    await page.waitForFunction(() => document.querySelector(".ins-page h1")?.textContent === "Activity", null, { timeout: 5000 });

    // Release held CPF save
    fix.releaseHeld("late-cpf");
    await page.waitForTimeout(250);
    assert.equal(await page.locator(".ins-page h1").textContent(), "Activity", "Late save must NOT navigate back to Wealth");
    assert.ok((await page.evaluate(() => location.hash)).startsWith("#/insights/activity"));
    assert.equal(await page.locator(".ins-toast").count(), 0, "Late save must NOT show stale Wealth toast on Activity");
    await assertClean("race:late-save-after-nav");
    await context.close();
  }

  // 3. Late session-1 module.js disposal MUST NOT wipe active session-2 history.state, title, CSS or search (Astra #5)
  {
    const ticket1 = "1".repeat(64);
    const ticket2 = "2".repeat(64);
    const fix = makeFixture({
      overlay: "base",
      ticket: ticket1,
      holdJsTickets: [ticket1],
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/spending/personal",
      token: "owner-session-1",
    });
    // Wait for session 1's module.js to be in flight
    await page.waitForFunction(() => document.querySelector("details.menu summary") !== null, null, { timeout: 5000 });
    await page.waitForTimeout(150);

    // Sign out session 1 while its module.js is still held, then sign in as session 2 (fast ticket2)
    fix.state.ticket = ticket2;
    await page.locator("details.menu summary").click();
    await page.getByRole("button", { name: /Sign out/i }).click();
    await page.waitForSelector('input[type="password"], input[type="text"]', { timeout: 5000 });
    await page.locator('input[type="password"], input[type="text"]').first().fill("owner-session-2");
    await page.locator('button[type="submit"]').click();
    await page.waitForFunction(() => document.body.innerText.includes("S$2,066.25"), null, { timeout: 6000 });

    // Type search in session 2 so session 2 owns history.state.ins and document.title
    const searchInput = page.locator('input[type="search"]');
    await searchInput.fill("Netflix");
    const titleBefore = await page.title();
    const stateBefore = await page.evaluate(() => window.history.state);
    assert.ok(stateBefore && typeof stateBefore.ins === "string", "Session 2 must own history.state.ins");

    // Release session 1's late module.js -> its dispose() must be a complete no-op on session 2!
    fix.releaseHeld(`js:${ticket1}`);
    await page.waitForTimeout(250);
    assert.equal(await searchInput.inputValue(), "Netflix", "Late session-1 module must NOT wipe session-2 search");
    assert.equal(await page.title(), titleBefore, "Late session-1 module must NOT reset session-2 title");
    assert.deepEqual(await page.evaluate(() => window.history.state), stateBefore, "Late session-1 module must NOT scrub session-2 history.state");
    assert.equal(await page.locator('link[href*="/api/v1/modules/a/"]').count(), 1, "Session-2 CSS link must remain intact");
    await assertClean("race:late-module-load-isolation");
    await context.close();
  }

  // 4. Transient 503 vs 404 gone: 503 shows recoverable error (does NOT drop module); 404 without code triggers gone
  {
    let act503 = true;
    const fix = makeFixture({
      overlay: "base",
      expectedFailPaths: ["/api/v1/insights/activity", "/api/v1/insights/sources"],
      customInsightsHandler: ({ pathname }) => {
        if (pathname === "/api/v1/insights/activity" && act503) {
          return { status: 503, body: { error: "temporary outage" } };
        }
        return null;
      },
    });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1440, height: 900 });
    await page.waitForFunction(() => document.body.innerText.includes("US$488.29"), null, { timeout: 5000 });
    await page.evaluate(() => { location.hash = "#/insights/activity"; });
    await page.waitForFunction(() => document.body.innerText.includes("Retry"), null, { timeout: 5000 });
    assert.equal(await page.locator(".ins-page").count(), 1, "Transient 503 must NOT trigger gone");
    act503 = false;
    await page.locator("main").getByRole("button", { name: "Retry" }).click();
    await page.waitForFunction(() => document.body.innerText.includes("94"), null, { timeout: 5000 });

    // Now trigger real gone (404 without code)
    fix.state.gone = true;
    await page.evaluate(() => { location.hash = "#/insights/activity?range=7d"; });
    await page.waitForSelector("header.page-title h1", { timeout: 5000 });
    assert.equal(await page.locator(".ins-page").count(), 0, "gone must unmount Insights page");
    assert.equal(await page.locator('link[href*="/api/v1/modules/a/"]').count(), 0, "gone must remove private stylesheet");
    await assertClean("race:503-vs-gone");
    await context.close();
  }

  // 5. Sign-out while on Personal with search text + held write -> Back restores nothing & late write does nothing
  {
    const fix = makeFixture({
      overlay: "base",
      stepQueue: [
        { method: "POST", path: "/api/v1/insights/ledger/transactions", step: "a09-success/002", ignoreFields: ["client_id"], hold: "signout-write" },
      ],
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/spending/personal",
    });
    await page.waitForFunction(() => document.body.innerText.includes("S$2,066.25"), null, { timeout: 5000 });
    await page.locator('input[type="search"]').fill("Secret Merchant");

    await page.getByRole("button", { name: "Add transaction" }).click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    await page.locator('.ins-dialog input[name="merchant"]').fill("Toast Box");
    await page.locator('.ins-dialog input[name="amount"]').fill("6.40");
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForTimeout(100);

    // The dialog stays open while saving and covers the menu, so end the session from script, as another tab or a 401 would.
    await page.evaluate(() => [...document.querySelectorAll("details.menu button")].find((b) => /Sign out/i.test(b.textContent)).click());
    await page.waitForSelector('input[type="password"], form', { timeout: 5000 });

    fix.releaseHeld("signout-write");
    await page.waitForTimeout(200);
    assert.equal(await page.locator(".ins-page").count(), 0, "Late write after sign-out must not mount Insights");
    // Session preferences cleared on sign-out
    const remainingPrefs = await page.evaluate(() => [
      sessionStorage.getItem("penatia.insights.hide"),
      sessionStorage.getItem("penatia.insights.spending.segment"),
    ]);
    assert.deepEqual(remainingPrefs, [null, null], "Sign-out must clear Insights sessionStorage preferences");

    await page.goBack();
    await page.waitForTimeout(200);
    const bodyText = await page.locator("body").innerText();
    assert.ok(!bodyText.includes("Secret Merchant") && !bodyText.includes("S$2,066.25"));
    await assertClean("race:signout-back");
    await context.close();
  }

  // 6. Token replacement mid-CSV-import (owner -> non-owner admin) tears down dialog & Insights cleanly
  {
    const fix = makeFixture({
      overlay: "base",
      stepQueue: [{ method: "POST", path: "/api/v1/insights/ledger/imports/preview", step: "a15-success/002" }],
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/spending/personal",
    });
    await page.waitForFunction(() => document.body.innerText.includes("S$2,066.25"), null, { timeout: 5000 });
    await page.getByRole("button", { name: "Import CSV" }).click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    await page.locator('.ins-dialog input[type="file"]').setInputFiles(path.join(FIXTURE_DIR, "requests/dbs-savings-dec-clean.csv"));
    await page.locator('.ins-dialog input[name="period_from"]').fill("2026-12-24");
    await page.locator('.ins-dialog input[name="period_to"]').fill("2026-12-28");
    await page.locator(".ins-dialog").getByRole("button", { name: /Preview/i }).click();
    await page.waitForFunction(() => document.querySelector(".ins-dialog")?.innerText.includes("dbs-savings-dec-clean.csv"), null, { timeout: 3000 });

    fix.state.moduleMode = "empty-modules";
    await page.keyboard.press("Escape");
    await page.locator("details.menu summary").click();
    await page.getByRole("button", { name: /Sign out/i }).click();
    await page.waitForSelector('input[type="password"], input[type="text"]', { timeout: 5000 });
    await page.locator('input[type="password"], input[type="text"]').first().fill("admin-non-owner-token");
    await page.locator('button[type="submit"]').click();
    await page.waitForSelector("header.page-title h1", { timeout: 5000 });
    assert.equal(await page.locator(".ins-page").count(), 0);
    assert.equal(await page.locator(".ins-dialog").count(), 0);
    assert.equal(await page.locator('link[href*="/api/v1/modules/a/"]').count(), 0);
    await assertClean("race:token-replacement-mid-import");
    await context.close();
  }

  // 7. Response delayed past a route change is discarded
  {
    const fix = makeFixture({ overlay: "base", holdToday: true });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1440, height: 900 });
    await page.waitForSelector('.ins-page[aria-busy="true"]', { timeout: 5000 });
    await page.evaluate(() => { location.hash = "#/insights/activity"; });
    await page.waitForFunction(() => document.querySelector(".ins-page h1")?.textContent === "Activity", null, { timeout: 5000 });
    await page.waitForFunction(() => document.body.innerText.includes("94"), null, { timeout: 5000 });
    fix.releaseHeld("today");
    await page.waitForTimeout(200);
    assert.equal(await page.locator(".ins-page h1").textContent(), "Activity");
    assert.equal(fix.state.requests.filter((q) => q.pathname === "/api/v1/insights/today").length, 1, "the held report was requested");
    const late = await page.locator("main").innerText();
    assert.ok(late.includes("CI pass rate") && !late.includes("Spending pace") && !late.includes("US$488.29"), "Late Today data must not be drawn on Activity");
    assert.equal(await page.title(), "Activity · Penatia");
    // It was dropped, not kept for later: Today reads again.
    await page.evaluate(() => { location.hash = "#/insights"; });
    await waitText(page, "US$488.29");
    assert.equal(fix.state.requests.filter((q) => q.pathname === "/api/v1/insights/today").length, 2, "Today must not reuse the discarded response");
    await assertClean("race:late-response");
    await context.close();
  }
}

// ---- SUITE 9: Six Backend Interoperability Unusual Forms ----
async function runBackendInteropSuite(browser) {
  console.log("Suite 9: Backend interoperability (all 6 unusual response forms)");

  // Interop 1 & 2: Balance holding with price_source: "manual" + price_day = balance date,
  // AND series.manual_updates[].holdings containing display names rather than IDs.
  {
    const baseWealth = manifestLoader.lookup({
      overlay: "base",
      method: "GET",
      path: "/api/v1/insights/wealth",
      query: "ccy=SGD&range=12m&scope=all",
      step: "",
    }).body;
    const interopWealth = structuredClone(baseWealth);
    const propHolding = interopWealth.accounts.flatMap((a) => a.holdings).find((h) => h.id === "prop");
    propHolding.price_source = "manual";
    propHolding.price_day = "2026-12-01";
    interopWealth.series.manual_updates = [{ day: "2026-12-01", holdings: ["Home equity", "Custom Cash Vault"] }];

    const fix = makeFixture({
      overlay: "base",
      customInsightsHandler: ({ pathname }) => {
        if (pathname === "/api/v1/insights/wealth") return { status: 200, body: interopWealth };
        return null;
      },
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/wealth?holding=prop",
    });
    await page.waitForFunction(() => document.body.innerText.includes("Home equity"), null, { timeout: 5000 });
    const propRowText = await page.locator('#ins-holdings tr', { hasText: "Home equity" }).first().innerText();
    assert.ok(propRowText.toLowerCase().includes("manual") && propRowText.includes("1 Dec"), `Interop #1 must display price_source and price_day: ${propRowText}`);

    // Open Wealth trend "View as table" to check manual_updates display names without ID lookup
    const trendSection = page.locator("section", { has: page.locator("h2", { hasText: "Total assets over time" }) });
    await trendSection.locator(".ins-disclosure summary").click();
    const tableText = await trendSection.locator(".ins-table-region").innerText();
    assert.ok(tableText.includes("Home equity") && tableText.includes("Custom Cash Vault"), `Interop #2 must display holding names as given: ${tableText}`);
    await assertClean("interop:1-and-2-wealth");
    await context.close();
  }

  // Interop 3 & 4: Salary row with counted: false (and summary.income: null) + joined "bank · user" and single-part notes
  {
    const basePersonal = manifestLoader.lookup({
      overlay: "base",
      method: "GET",
      path: "/api/v1/insights/spending/personal",
      query: "month=2026-12",
      step: "",
    }).body;
    const interopPersonal = structuredClone(basePersonal);
    const salaryRow = interopPersonal.transactions.find((t) => t.flow === "income");
    salaryRow.counted = false;
    interopPersonal.summary.income = null;
    const noteRow1 = interopPersonal.transactions.find((t) => t.id === "108");
    noteRow1.note = "BANK REF 8821 · Dinner with team";
    const noteRow2 = interopPersonal.transactions.find((t) => t.id === "114");
    noteRow2.note = "Solo user note";

    const fix = makeFixture({
      overlay: "base",
      customInsightsHandler: ({ pathname }) => {
        if (pathname === "/api/v1/insights/spending/personal") return { status: 200, body: interopPersonal };
        return null;
      },
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/spending/personal?all=1",
    });
    await page.waitForFunction(() => document.body.innerText.includes("BANK REF 8821 · Dinner with team"), null, { timeout: 5000 });
    const txt = await page.locator("main").innerText();
    assert.ok(txt.includes("Salary") && txt.includes("Income recorded"), "Interop #3 must honour counted: false & never assume verified income");
    assert.ok(txt.includes("BANK REF 8821 · Dinner with team"), "Interop #4 must display joined note verbatim");
    assert.ok(txt.includes("Solo user note"), "Interop #4 must display single-part note verbatim");
    await assertClean("interop:3-and-4-personal");
    await context.close();
  }

  // Interop 5: Today pace.work === null while work.spent is measured (US$488.29) -> shows "—" with honest reason, never 0
  {
    const baseToday = manifestLoader.lookup({ overlay: "base", method: "GET", path: "/api/v1/insights/today", query: "", step: "" }).body;
    const interopToday = structuredClone(baseToday);
    interopToday.pace.work = null;

    const fix = makeFixture({
      overlay: "base",
      customInsightsHandler: ({ pathname }) => {
        if (pathname === "/api/v1/insights/today") return { status: 200, body: interopToday };
        return null;
      },
    });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1440, height: 900, hash: "#/insights" });
    await page.waitForFunction(() => document.body.innerText.includes("US$488.29"), null, { timeout: 5000 });
    const paceSection = page.locator("section", { has: page.locator("h2", { hasText: "Spending pace" }) });
    await paceSection.getByRole("button", { name: "Work" }).click();
    await page.waitForTimeout(100);
    const paceText = await paceSection.innerText();
    assert.ok(paceText.includes("—") && /No comparison yet|not yet available/i.test(paceText), `Interop #5 must show — with honest reason: ${paceText}`);
    assert.ok(!paceText.includes("US$0.00"), "Interop #5 must never show US$0.00 when pace.work is null");
    await assertClean("interop:5-null-work-pace");
    await context.close();
  }

  // Interop 6: Activity latest_runs: null with ci.state: "no_runs" ("No runs") vs latest_runs: [] with ci.state: "no_coverage" ("No coverage")
  {
    const baseAct = manifestLoader.lookup({
      overlay: "base",
      method: "GET",
      path: "/api/v1/insights/activity",
      query: "range=30d",
      step: "",
    }).body;
    const noRunsAct = structuredClone(baseAct);
    noRunsAct.ci.state = "no_runs";
    noRunsAct.ci.passed = 0;
    noRunsAct.ci.failed = 0;
    noRunsAct.ci.pass_rate = null;
    noRunsAct.latest_runs = null;

    const noCovAct = structuredClone(baseAct);
    noCovAct.ci.state = "no_coverage";
    noCovAct.ci.passed = null;
    noCovAct.ci.failed = null;
    noCovAct.ci.pass_rate = null;
    noCovAct.latest_runs = [];

    let mode = "no_runs";
    const fix = makeFixture({
      overlay: "base",
      customInsightsHandler: ({ pathname }) => {
        if (pathname === "/api/v1/insights/activity") {
          return { status: 200, body: mode === "no_runs" ? noRunsAct : noCovAct };
        }
        return null;
      },
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/activity",
    });
    await page.waitForFunction(() => document.body.innerText.includes("No runs in this period"), null, { timeout: 5000 });

    mode = "no_coverage";
    await page.evaluate(() => { location.hash = "#/insights/activity?range=7d"; });
    await page.waitForFunction(() => document.body.innerText.includes("No CI coverage in this period"), null, { timeout: 5000 });
    assert.ok(!(await page.locator("main").innerText()).includes("No runs in this period"), "Interop #6: no_coverage must NOT say No runs in this period");
    await assertClean("interop:6-latest-runs-null-vs-empty");
    await context.close();
  }
}

// ---- SUITE 10: Review regressions. Every case runs, then all failures are reported together ----
const PERSONAL = "/api/v1/insights/spending/personal";
const PERSONAL_DEC = "GET /api/v1/insights/spending/personal?month=2026-12";
const LEDGER = "/api/v1/insights/ledger";
const WEALTH = "/api/v1/insights/wealth";

function fixtureBody(pathname, query = "", { overlay = "base", step = "" } = {}) {
  return structuredClone(manifestLoader.lookup({ overlay, method: "GET", path: pathname, query, step }).body);
}

async function waitText(page, text, timeout = 5000) {
  await page.waitForFunction((t) => document.body.innerText.includes(t), text, { timeout });
}

/**
 * The open month and the frame around it agree with one ledger state: spend, every category, the review figures, the
 * review badge, and every row with its counted flag.
 */
async function assertLedger(page, name, { overlay = "base", month = "2026-12" } = {}) {
  const step = `browser-state-${name}`;
  const body = fixtureBody(PERSONAL, `month=${month}`, { overlay, step });
  const { review } = fixtureBody("/api/v1/insights/sources", "", { overlay, step });
  assert.equal(review.total, body.review.total_all_months, `${name}: the fixture itself must be one state`);
  const all = page.getByRole("button", { name: /^Show all \d+/ });
  if (await all.count()) await all.click();
  const money = (v) => `S$${v.replace(/\B(?=(\d{3})+(?!\d))/g, ",")}`;
  const expected = {
    spent: money(body.summary.spent),
    review: String(body.review.total_all_months),
    badge: body.review.total_all_months > 0 ? String(body.review.total_all_months) : "",
    categories: body.categories.map((c) => `${c.name} ${money(c.spent)}`),
    items: body.review.items.length,
    rows: body.transactions.map((t) => `${t.merchant}${t.duplicate_of ? " (duplicate)" : ""}`),
  };
  const read = () =>
    page.evaluate(() => {
      const metric = (label) => [...document.querySelectorAll(".ins-metric")].find((m) => m.innerText.includes(label))?.querySelector(".ins-value")?.textContent;
      return {
        spent: document.querySelector(".ins-personal-kpis .ins-metric .ins-value")?.textContent,
        review: metric("To review"),
        badge: document.querySelector('.ins-count[aria-label$=" to review"]')?.textContent ?? "",
        categories: [...document.querySelectorAll(".ins-category")].map((c) => `${c.children[0].textContent} ${c.querySelector(".num").textContent}`),
        items: document.querySelectorAll("#ins-review .ins-row").length,
        rows: [...document.querySelectorAll('table[aria-label="Transactions"] tbody tr')].map((r) => `${r.querySelector(".ins-expand").innerText.trim()}${r.innerText.includes("Possible duplicate") ? " (duplicate)" : ""}`),
      };
    });
  let shown = await read();
  for (let i = 0; i < 60 && JSON.stringify(shown) !== JSON.stringify(expected); i++) {
    await page.waitForTimeout(80);
    shown = await read();
  }
  assert.deepEqual(shown, expected, `${name}: the page must show one ledger state`);
}

async function dialogText(page) {
  return page.locator(".ins-dialog").innerText();
}

async function openPersonal(browser, fix, opts = {}) {
  const app = await openApp(browser, fix, { width: 1440, height: 900, hash: "#/insights/spending/personal?all=1", ...opts });
  await waitText(app.page, "Bank data covered");
  return app;
}

/** Text a person or a screen reader could read from the search field: visible value and accessible value. */
async function searchExposure(page) {
  const input = page.getByLabel("Search transactions");
  const shown = await input.evaluate((el) => (el.type === "password" ? "" : `${el.value} ${el.getAttribute("title") ?? ""}`));
  const cdp = await page.context().newCDPSession(page);
  const { nodes } = await cdp.send("Accessibility.getFullAXTree");
  await cdp.detach();
  const ax = nodes.map((n) => `${n.name?.value ?? ""} ${n.value?.value ?? ""}`).join("\n");
  const main = await page.locator("main").innerText();
  return `${shown}\n${ax}\n${main}`;
}

/** Wait for something the test process can see, then a little longer so that anything superfluous shows up too. */
async function until(page, condition, extra = 300) {
  for (let i = 0; i < 200 && !condition(); i++) await page.waitForTimeout(50);
  await page.waitForTimeout(extra);
}

/** Hold File.arrayBuffer() per file name until the test releases it. */
async function holdFileReads(page) {
  await page.evaluate(() => {
    const original = Blob.prototype.arrayBuffer;
    window.__reads = {};
    window.__holdNames = new Set();
    window.__failNames = new Set();
    Blob.prototype.arrayBuffer = async function patched() {
      const name = this.name;
      if (window.__holdNames.has(name)) await new Promise((resolve) => { window.__reads[name] = resolve; });
      if (window.__failNames.has(name)) throw new DOMException("unreadable", "NotReadableError");
      return original.call(this);
    };
  });
}

const CLEAN_FILE = path.join(FIXTURE_DIR, "requests/dbs-savings-dec-clean.csv");
const DIRTY_FILE = path.join(FIXTURE_DIR, "requests/dbs-savings-dec.csv");

async function openImport(page, { period = true } = {}) {
  await page.getByRole("button", { name: "Import CSV" }).first().click();
  await page.waitForSelector(".ins-dialog", { timeout: 3000 });
  if (period) {
    await page.locator('.ins-dialog input[name="period_from"]').fill("2026-12-24");
    await page.locator('.ins-dialog input[name="period_to"]').fill("2026-12-28");
  } else {
    await page.locator('.ins-dialog input[type="checkbox"]').uncheck();
  }
}

const sliceNames = (page) => page.locator(".ins-arcs button > span:first-child").allInnerTexts();
const refreshNow = (page) => page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
const openCrypto = async (page) => {
  const ring = page.locator("svg.ins-ring");
  await ring.focus();
  await page.keyboard.press("Home");
  for (let i = 0; i < 8 && (await ring.locator(".ins-ring-name").textContent()) !== "Crypto"; i++) await page.keyboard.press("ArrowRight");
  await page.keyboard.press("Enter");
  await page.locator(".ins-dialog h2", { hasText: "Crypto" }).waitFor();
};
const wealthIntact = async (page, label) => {
  assert.equal(await page.locator("main .ins-page").count(), 1, `${label}: the page must stay`);
  assert.ok((await page.locator("svg.ins-ring .ins-ring-name").textContent()).length > 0, `${label}: the ring names a slice`);
};
const wealthBody = (query, overlay = "base") => fixtureBody(WEALTH, query, { overlay });

/** Today, the rail badge and Source status side by side, with /sources and /today reporting different review queues. */
function reviewQueue(browser) {
  const SOURCES = "/api/v1/insights/sources";
  const TODAY = "/api/v1/insights/today";
  const queue = (total, uncategorised, duplicates, first_month) => ({ total, uncategorised, duplicates, first_month });
  const NONE = queue(0, 0, 0, null);
  const TWO = queue(2, 2, 0, "2026-11");
  const FOUR = queue(4, 3, 1, "2026-12");
  /** A clear report built `seconds` after T with this queue; null = the ledger could not be read. */
  const report = (path_, seconds, review) => {
    const body = fixtureBody(path_, "", { overlay: "clear" });
    body.as_of += seconds * 1000;
    body.review = review;
    body.errors = review ? {} : { review: "timeout" };
    if (path_ === TODAY) {
      const { total, uncategorised, duplicates, first_month: month } = review ?? NONE;
      body.attention = total > 0 ? [{ key: "review", kind: "review", level: "info", total, uncategorised, duplicates, month }] : [];
    }
    return { body };
  };
  const reads = (fix, path_) => fix.state.requests.filter((r) => r.pathname === path_).length;
  const open = async (sources, today) => {
    const answers = { [SOURCES]: sources, [TODAY]: today };
    const fix = makeFixture({ overlay: "clear", customInsightsHandler: ({ pathname }) => answers[pathname] ?? null });
    return { answers, fix, ...(await openApp(browser, fix, { hash: "#/insights" })) };
  };
  const look = (page) =>
    page.evaluate(() => {
      const main = document.querySelector("main")?.innerText ?? "";
      const item = document.querySelector('[data-attention-key="review"]');
      return {
        badge: document.querySelector('.ins-count[aria-label$="to review"], .ins-count[aria-label="Review count unavailable"]')?.textContent ?? "",
        item: item ? `${item.innerText.replace(/\s*\n\s*/g, " | ").trim()} -> ${item.getAttribute("href")}` : null,
        unavailable: main.includes("Review queue unavailable"),
        claim: main.includes("Nothing needs you"),
        older: main.includes("the rest of Today is older"),
        sourcesCurrent: document.querySelector(".ins-sources-btn")?.innerText.includes("Sources current") ?? false,
      };
    });
  const shows = async (page, label, expected) => {
    const want = { badge: "", item: null, unavailable: false, claim: false, older: false, sourcesCurrent: true, ...expected };
    let seen = await look(page);
    for (let i = 0; i < 60 && JSON.stringify(seen) !== JSON.stringify(want); i++) {
      await page.waitForTimeout(80);
      seen = await look(page);
    }
    assert.deepEqual(seen, want, label);
    await page.locator(".ins-sources-btn").click();
    assert.equal((await dialogText(page)).includes("Review queue unavailable"), want.unavailable, `${label}: the dialog agrees`);
    await page.keyboard.press("Escape");
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"));
  };
  const two = { badge: "2", item: "2 transactions to review | 2 uncategorised -> #/insights/spending/personal?month=2026-11&focus=review" };
  const four = { badge: "4", item: "4 transactions to review | 3 uncategorised · 1 possible duplicate -> #/insights/spending/personal?month=2026-12&focus=review" };
  const unknown = { badge: "!", unavailable: true };
  const refreshSources = async (page) => {
    await page.locator(".ins-sources-btn").click();
    await page.locator(".ins-dialog").getByRole("button", { name: "Refresh", exact: true }).click();
    await page.waitForTimeout(100);
    await page.keyboard.press("Escape");
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"));
  };
  return { SOURCES, TODAY, NONE, TWO, FOUR, report, reads, open, shows, two, four, unknown, refreshSources };
}

/** Personal's coverage line for each [month, verified periods, end of the prefix, expected text]. */
async function coverageLines(browser, cases) {
  const range = (month, from, to) => ({ from: `${month}-${from}`, to: `${month}-${to}` });
  for (const [month, days, through, expected] of cases) {
    const body = fixtureBody(PERSONAL, "month=2026-12");
    body.month = month;
    body.coverage = {
      ranges: days.map(([from, to]) => range(month, from, to)),
      through: through && `${month}-${through}`,
      last_row: null,
      accounts: [{ account: "dbs-savings", through: through && `${month}-${through}`, rows_only: false }],
    };
    body.state = through ? "covered" : "partial";
    body.summary.compared = null;
    const fix = makeFixture({ customInsightsHandler: ({ pathname }) => (pathname === PERSONAL ? { body } : null) });
    const { context, page, assertClean } = await openApp(browser, fix, { hash: `#/insights/spending/personal?month=${month}` });
    const line = page.locator(".ins-heading p");
    await page.waitForFunction(() => /covered|coverage/.test(document.querySelector(".ins-heading p")?.innerText ?? ""));
    const text = await line.innerText();
    assert.ok(text === expected || text.startsWith(`${expected} · `), `${text}\n  expected ${expected}`);
    if (!expected.includes("gaps")) assert.ok(!text.includes("gaps"), text);
    if (!expected.includes("last covered day")) assert.ok(!text.includes("last covered day"), text);
    await assertClean("r6:gaps");
    await context.close();
  }
}

/** Machines on Today, and what Source status says about devices before and after a refresh. */
const machines = (page) => page.locator('section[aria-label="Machines"]');
// Source status says the same before and after a refresh, and names the unknown devices.
const sourceStatus = async (page, summary, names) => {
  await page.locator(".ins-sources-btn").click();
  const dialog = page.locator(".ins-dialog");
  for (const refresh of [false, true]) {
    if (refresh) {
      const answered = page.waitForResponse((res) => res.url().endsWith("/insights/sources"));
      await dialog.getByRole("button", { name: "Refresh", exact: true }).click();
      await answered;
      await page.waitForTimeout(150);
    }
    const footer = (await dialog.locator(".ins-topline small").innerText()).trim();
    assert.equal(footer, summary, refresh ? "after a refresh" : "when opened");
    const rows = await dialog.locator(".ins-row", { hasText: "Unknown" }).allInnerTexts();
    assert.deepEqual(rows.map((t) => t.split("\n")[0].trim()), names);
  }
  await page.keyboard.press("Escape");
  await page.waitForFunction(() => !document.querySelector(".ins-dialog"));
};

const START_PATHS = ["/api/v1/modules", ...["js", "css"].map((ext) => `/api/v1/modules/a/${VALID_TICKET}/module.${ext}`)];

/** The backend is back; as on the gateway, the next answer names a new ticket. */
function startWorks(fix) {
  Object.assign(fix.state, { moduleMode: "owner", jsStatus: 200, cssStatus: 200, ticket: "c".repeat(64) });
}

const regressionCases = [
  ["new-1 search never shows or finds an amount while hidden", async (browser) => {
    const p = fixtureBody(PERSONAL, "month=2026-12");
    p.transactions.find((t) => t.id === "108").note = "Split 47.80 with Kai, owes 25 dollars";
    p.transactions.find((t) => t.id === "93").merchant = "7-Eleven";
    const fix = makeFixture({ customInsightsHandler: ({ pathname }) => (pathname === PERSONAL ? { body: p } : null) });
    const { context, page, assertClean } = await openPersonal(browser, fix, { width: 390, height: 844 });
    await page.locator(".ins-privacy-btn").click();
    const input = page.getByLabel("Search transactions");
    for (const text of ["S$2,066.25", "2066.25", "US$14", "€9", "sgd 128", "128", "47.80", "25", "1.2k", "−39.90", "１２８.００", "owes 25"]) {
      await input.fill("");
      await input.click();
      if (text.length % 2) await page.keyboard.insertText(text);
      else await page.keyboard.type(text);
      const seen = await searchExposure(page);
      assert.ok(!seen.includes(text), `"${text}" is readable in the page or accessibility tree while hidden`);
      assert.equal(await input.inputValue(), text, "the query itself must not be replaced by mask characters");
      assert.equal(await page.locator('table[aria-label="Transactions"] tbody tr').count(), 0, `"${text}" must match nothing while hidden`);
      assert.ok((await page.locator("main").innerText()).includes("Amounts cannot be searched while they are hidden"), `"${text}" needs the hint`);
    }
    // Digits probe nothing in a hidden note, even without a currency.
    await input.fill("5 dollars");
    assert.equal(await page.locator('table[aria-label="Transactions"] tbody tr').count(), 0, "digits must not probe hidden notes");
    // Ordinary names keep working, typed one key at a time through the amount-like prefix "7".
    await input.fill("");
    await input.click();
    await page.keyboard.type("7-Eleven");
    assert.equal(await input.inputValue(), "7-Eleven");
    assert.equal(await input.getAttribute("type"), "search");
    assert.equal(await input.evaluate((el) => el === document.activeElement), true, "typing must keep focus");
    assert.equal(await page.locator('table[aria-label="Transactions"] tbody tr').count(), 1);
    // Showing amounts again clears the text, as in the mockup.
    await input.fill("2,066.25");
    await page.locator(".ins-privacy-btn").click();
    await page.waitForTimeout(100);
    assert.equal(await input.inputValue(), "");
    await input.fill("428.00");
    assert.equal(await page.locator('table[aria-label="Transactions"] tbody tr').count(), 1, "amounts are searchable while shown");
    await assertClean("r2:search");
    await context.close();
  }],

  ["new-1 search text survives Show all and Back", async (browser) => {
    const fix = makeFixture();
    const { context, page, assertClean } = await openPersonal(browser, fix, { hash: "#/insights/spending/personal" });
    const input = page.getByLabel("Search transactions");
    await input.fill("r");
    await page.getByRole("button", { name: /^Show all/ }).click();
    await page.waitForFunction(() => location.hash.includes("all=1"));
    await page.waitForTimeout(100);
    assert.equal(await input.inputValue(), "r");
    await page.goBack();
    await page.waitForTimeout(100);
    assert.equal(await input.inputValue(), "r");
    await assertClean("r2:search-history");
    await context.close();
  }],

  ["new-2 a replacement CSV is never previewed or imported with the previous bytes", async (browser) => {
    const sent = [];
    const record = (name) => (rec, buf) => sent.push({ name, query: rec.rawQuery, bytes: Buffer.from(buf) });
    const fix = makeFixture({
      stepQueue: [
        { method: "POST", path: `${LEDGER}/imports/preview`, step: "browser-dirty-import/001", validateRequest: record("preview") },
        { method: "POST", path: `${LEDGER}/imports`, step: "browser-dirty-import/002", validateRequest: record("import") },
      ],
    });
    const { context, page, assertClean } = await openPersonal(browser, fix);
    await holdFileReads(page);
    await openImport(page);
    const file = page.locator('.ins-dialog input[type="file"]');
    const previewBtn = page.locator('.ins-dialog button[type="submit"]');
    await file.setInputFiles(CLEAN_FILE);
    await page.waitForFunction(() => !document.querySelector('.ins-dialog button[type="submit"]').disabled);
    await page.evaluate(() => window.__holdNames.add("dbs-savings-dec.csv"));
    await file.setInputFiles(DIRTY_FILE);
    await page.waitForTimeout(100);
    assert.equal(await previewBtn.isDisabled(), true, "Preview must be off while the replacement is being read");
    await page.locator('.ins-dialog input[name="period_to"]').press("Enter");
    await page.waitForTimeout(100);
    assert.equal(sent.length, 0, "nothing may be sent while the replacement is being read");
    await page.evaluate(() => window.__reads["dbs-savings-dec.csv"]());
    await page.waitForFunction(() => !document.querySelector('.ins-dialog button[type="submit"]').disabled);
    await previewBtn.click();
    await page.waitForFunction(() => document.querySelector(".ins-dialog")?.innerText.includes("Resulting coverage"));
    await page.locator(".ins-dialog").getByRole("button", { name: /Import \d+ new/ }).click();
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"));
    const dirty = fs.readFileSync(DIRTY_FILE);
    assert.deepEqual(sent.map((s) => s.name), ["preview", "import"]);
    for (const s of sent) {
      assert.ok(s.query.includes("name=dbs-savings-dec.csv"));
      assert.equal(Buffer.compare(s.bytes, dirty), 0, `${s.name} must carry the bytes of the named file`);
    }
    await assertClean("r2:csv-replace");
    await context.close();
  }],

  ["new-2 out-of-order, failed and abandoned file reads never win", async (browser) => {
    const fix = makeFixture({
      stepQueue: [
        { method: "POST", path: `${LEDGER}/imports/preview`, step: "a15-success/002" },
        { method: "POST", path: `${LEDGER}/imports`, step: "a15-success/003" },
      ],
    });
    const { context, page, assertClean } = await openPersonal(browser, fix);
    await holdFileReads(page);
    await openImport(page);
    const file = page.locator('.ins-dialog input[type="file"]');
    const submitOff = () => page.locator('.ins-dialog button[type="submit"]').isDisabled();
    // A read that fails after a good file leaves nothing usable.
    await file.setInputFiles(CLEAN_FILE);
    await page.waitForFunction(() => !document.querySelector('.ins-dialog button[type="submit"]').disabled);
    await page.evaluate(() => window.__failNames.add("dbs-savings-dec.csv"));
    await file.setInputFiles(DIRTY_FILE);
    await page.waitForFunction(() => /could not be read/i.test(document.querySelector(".ins-dialog").innerText));
    assert.equal(await submitOff(), true);
    // The older read finishes last and is ignored.
    await page.evaluate(() => { window.__failNames.clear(); window.__holdNames.add("dbs-savings-dec.csv"); });
    // The same file can be picked again, and a cancelled picker leaves the dialog and its draft alone.
    const pick = async (files) => {
      const chooser = page.waitForEvent("filechooser");
      await file.click();
      await (await chooser).setFiles(files);
    };
    await pick(DIRTY_FILE);
    await page.waitForFunction(() => window.__reads["dbs-savings-dec.csv"]);
    await file.evaluate((el) => el.dispatchEvent(new Event("cancel", { bubbles: true })));
    assert.equal(await page.locator(".ins-dialog").count(), 1, "a cancelled file picker must not close the dialog");
    assert.equal(await page.locator('.ins-dialog input[name="period_from"]').inputValue(), "2026-12-24");
    await pick(CLEAN_FILE);
    await page.waitForFunction(() => !document.querySelector('.ins-dialog button[type="submit"]').disabled);
    await page.evaluate(() => window.__reads["dbs-savings-dec.csv"]());
    await page.waitForTimeout(100);
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForFunction(() => document.querySelector(".ins-dialog")?.innerText.includes("Resulting coverage"));
    // Back keeps naming the file the remounted native input no longer shows.
    await page.locator(".ins-dialog").getByRole("button", { name: "Back" }).click();
    assert.ok((await dialogText(page)).includes("dbs-savings-dec-clean.csv"), "Back must name the file still selected");
    // Close during a read, reopen: the late read must not fill the new dialog.
    await page.evaluate(() => { window.__reads = {}; });
    await file.setInputFiles(DIRTY_FILE);
    await page.keyboard.press("Escape");
    await openImport(page);
    await page.evaluate(() => window.__reads["dbs-savings-dec.csv"]());
    await page.waitForTimeout(100);
    assert.equal(await submitOff(), true, "a read from a closed dialog must not select a file");
    fix.state.stepQueue.length = 0;
    await assertClean("r2:csv-order");
    await context.close();
  }],

  ["11 changing any import input discards a held preview", async (browser) => {
    const preview = manifestLoader.lookup({ overlay: "base", method: "POST", path: `${LEDGER}/imports/preview`, query: "account=dbs-savings&name=dbs-savings-dec-clean.csv&period_from=2026-12-24&period_to=2026-12-28", step: "a15-success/002" }).body;
    const fix = makeFixture({
      customInsightsHandler: ({ pathname, rawQuery }) =>
        pathname === `${LEDGER}/imports/preview`
          ? { hold: "preview", body: { ...preview, account: new URLSearchParams(rawQuery).get("account") } }
          : null,
    });
    const { context, page, assertClean } = await openPersonal(browser, fix);
    await openImport(page);
    await page.locator('.ins-dialog input[type="file"]').setInputFiles(CLEAN_FILE);
    const changes = [
      () => page.locator('.ins-dialog input[name="account"]').fill("new-bank"),
      () => page.locator('.ins-dialog input[name="period_from"]').fill("2026-12-25"),
      () => page.locator('.ins-dialog input[name="period_to"]').fill("2026-12-27"),
      () => page.locator('.ins-dialog input[type="checkbox"]').uncheck(),
      () => page.locator('.ins-dialog input[type="file"]').setInputFiles(DIRTY_FILE),
    ];
    for (const [i, change] of changes.entries()) {
      await page.waitForFunction(() => !document.querySelector('.ins-dialog button[type="submit"]').disabled);
      await page.locator('.ins-dialog button[type="submit"]').click();
      await page.waitForTimeout(80);
      await change();
      fix.releaseHeld("preview");
      await page.waitForTimeout(120);
      assert.ok(!(await dialogText(page)).includes("Resulting coverage"), `change ${i} must discard the pending preview`);
    }
    await assertClean("r2:csv-stale-preview");
    await context.close();
  }],

  ["2 a failed reload after a conflict keeps the draft and offers Retry in all three dialogs", async (browser) => {
    const conflict = { statusOverride: 409, bodyOverride: { error: "Transaction was modified elsewhere", code: "conflict" } };
    let down = false;
    const v2 = fixtureBody(PERSONAL, "month=2026-12");
    for (const id of ["93", "108", "116", "117"]) v2.transactions.find((t) => t.id === id).version = 2;
    for (const item of v2.review.items) {
      item.tx.version = 2;
      if (item.original) item.original.version = 2;
    }
    let changed = false;
    const fail = { validateRequest: () => { down = true; changed = true; } };
    const fix = makeFixture({
      expectedFailPaths: [PERSONAL, `${LEDGER}/transactions/108`, `${LEDGER}/transactions/93/category`, `${LEDGER}/transactions/116/duplicate`],
      stepQueue: [
        { method: "PATCH", path: `${LEDGER}/transactions/108`, ...conflict, ...fail },
        { method: "POST", path: `${LEDGER}/transactions/93/category`, ...conflict, ...fail },
        { method: "POST", path: `${LEDGER}/transactions/116/duplicate`, ...conflict, ...fail },
      ],
      customInsightsHandler: ({ pathname }) => {
        if (pathname !== PERSONAL) return null;
        return down ? { status: 503, body: { error: "try again" } } : { body: changed ? v2 : fixtureBody(PERSONAL, "month=2026-12") };
      },
    });
    const { context, page, assertClean } = await openPersonal(browser, fix);
    const dlg = page.locator(".ins-dialog");
    const recover = async (expected, submit) => {
      await page.waitForFunction(() => /could not be loaded/.test(document.querySelector(".ins-dialog")?.innerText ?? ""));
      assert.ok(!/no longer|already resolved/.test(await dlg.innerText()), "a failed read must not claim the row is gone");
      assert.equal(await submit.isDisabled(), true, "saving stays blocked");
      down = false;
      await dlg.getByRole("button", { name: "Retry", exact: true }).click();
      await dlg.getByRole("button", { name: expected }).click();
      assert.equal(await submit.isDisabled(), false);
      changed = false;
    };
    await page.locator("tr", { hasText: "AMZN MKTP SG" }).locator("button.ins-expand").click();
    await dlg.locator('input[name="note"]').fill("Kept draft");
    await dlg.locator('button[type="submit"]').click();
    await recover(/Apply my draft to latest \(v2\)/, dlg.locator('button[type="submit"]'));
    assert.equal(await dlg.locator('input[name="note"]').inputValue(), "Kept draft");
    await page.keyboard.press("Escape");
    await page.reload();
    await waitText(page, "Bank data covered");
    await page.locator("#ins-review .ins-row", { hasText: "0174" }).getByRole("button").click();
    await dlg.locator("select").selectOption("Dining");
    await dlg.locator('button[type="submit"]').click();
    await recover(/Apply choice to latest \(v2\)/, dlg.locator('button[type="submit"]'));
    assert.equal(await dlg.locator("select").inputValue(), "Dining");
    await page.keyboard.press("Escape");
    await page.reload();
    await waitText(page, "Bank data covered");
    await page.getByRole("button", { name: "Compare" }).click();
    await dlg.getByRole("button", { name: "Keep both" }).click();
    await recover(/Use latest versions/, dlg.getByRole("button", { name: "Keep both" }));
    await assertClean("r2:conflict-reload");
    await context.close();
  }],

  ["new-3 separate missing days stay separate on Today and Work", async (browser) => {
    const excludes = [
      { source: "aws", name: "AWS", reason: "missing", from: "2026-12-03", to: "2026-12-03" },
      { source: "aws", name: "AWS", reason: "missing", from: "2026-12-17", to: "2026-12-17" },
      { source: "openai", name: "OpenAI", reason: "incomplete", from: "2026-12-20", to: "2026-12-20" },
      { source: "openai", name: "OpenAI", reason: "error", from: "2026-12-21", to: "2026-12-22" },
      { source: "openai", name: "OpenAI", reason: "error", from: "2026-12-23", to: "2026-12-24" },
    ];
    const today = fixtureBody("/api/v1/insights/today");
    today.work.coverage.excludes = excludes;
    today.pace.work.coverage.excludes = excludes;
    const work = fixtureBody("/api/v1/insights/spending/work", "fixed=1&range=mtd");
    work.month.coverage.excludes = excludes;
    const fix = makeFixture({
      customInsightsHandler: ({ pathname }) =>
        pathname === "/api/v1/insights/today" ? { body: today } : pathname === "/api/v1/insights/spending/work" ? { body: work } : null,
    });
    const { context, page, assertClean } = await openApp(browser, fix, { hash: "#/insights" });
    const expected = "excludes AWS for 3 Dec and 17 Dec, OpenAI for 20 Dec (incomplete) and 21–24 Dec (fetch failed)";
    await waitText(page, "US$488.29");
    await page.getByRole("button", { name: "Work", exact: true }).click();
    const text = await page.locator("main").innerText();
    assert.equal(text.split(expected).length - 1, 2, `Work tile and pace must list each gap: ${text.slice(0, 900)}`);
    await page.evaluate(() => { location.hash = "#/insights/spending/work"; });
    await waitText(page, expected);
    await assertClean("r2:gaps");
    await context.close();
  }],

  ["new-4 closing an allocation returns focus to its slice", async (browser) => {
    const fix = makeFixture();
    const { context, page, assertClean } = await openApp(browser, fix, { hash: "#/insights/wealth" });
    await waitText(page, "S$298,179.55");
    const ring = page.locator("svg.ins-ring");
    const center = () => ring.locator(".ins-ring-name").textContent();
    await ring.focus();
    const names = [];
    await page.keyboard.press("Home");
    const count = await ring.locator("circle").count();
    for (let i = 0; i < count; i++) {
      names.push(await center());
      await page.keyboard.press("ArrowRight");
    }
    await page.keyboard.press("End");
    await page.keyboard.press("Enter");
    await page.waitForSelector(".ins-dialog");
    await page.keyboard.press("Escape");
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"));
    assert.equal(await ring.evaluate((el) => el === document.activeElement), true, "focus must return to the ring");
    assert.equal(await center(), names.at(-1), "the opened slice must be selected again");
    await page.keyboard.press("ArrowLeft");
    assert.equal(await center(), names.at(-2), "arrows continue from the opened slice");
    await assertClean("r2:ring-focus");
    await context.close();
  }],

  ["new-5 a changed category keeps the conflict and never reloads an old preview", async (browser) => {
    const base = fixtureBody(`${LEDGER}/rules/preview`, "category=Dining&transaction_id=93", { step: "a11-success/002" });
    const v2 = fixtureBody(PERSONAL, "month=2026-12");
    v2.transactions.find((t) => t.id === "93").version = 2;
    v2.review.items.find((i) => i.tx.id === "93").tx.version = 2;
    let row = fixtureBody(PERSONAL, "month=2026-12");
    const previews = [];
    const fix = makeFixture({
      expectedFailPaths: [`${LEDGER}/transactions/93/category`],
      stepQueue: [
        { method: "POST", path: `${LEDGER}/transactions/93/category`, statusOverride: 409, bodyOverride: { error: "changed", code: "conflict" }, validateRequest: () => { row = v2; } },
        { method: "POST", path: `${LEDGER}/transactions/93/category`, statusOverride: 409, bodyOverride: { error: "changed", code: "preview_changed" }, hold: "late", validateRequest: (rec) => {
          const body = JSON.parse(rec.postText);
          assert.equal(body.expected_version, 2);
          assert.equal(body.preview, `Groceries-${previews.length}`.padEnd(64, "0"), "the preview must belong to the current draft and version");
        } },
      ],
      customInsightsHandler: ({ pathname, rawQuery }) => {
        if (pathname === PERSONAL) return { body: row };
        if (pathname !== `${LEDGER}/rules/preview`) return null;
        const category = new URLSearchParams(rawQuery).get("category");
        previews.push(category);
        return { body: { ...base, preview: `${category}-${previews.length}`.padEnd(64, "0") } };
      },
    });
    const { context, page, assertClean } = await openPersonal(browser, fix);
    const dlg = page.locator(".ins-dialog");
    const save = dlg.locator('button[type="submit"]');
    await page.locator("#ins-review .ins-row", { hasText: "0174" }).getByRole("button").click();
    await dlg.locator("select").selectOption("Dining");
    await dlg.locator('input[type="checkbox"]').check();
    await page.waitForFunction(() => !document.querySelector('.ins-dialog button[type="submit"]').disabled);
    await save.click();
    await dlg.getByRole("button", { name: /Apply choice to latest \(v2\)/ }).waitFor();
    await dlg.locator("select").selectOption("Groceries");
    await page.waitForTimeout(150);
    await dlg.getByRole("button", { name: /Apply choice to latest \(v2\)/ }).click();
    await page.waitForFunction(() => !document.querySelector('.ins-dialog button[type="submit"]').disabled);
    await save.click();
    await page.waitForTimeout(100);
    // While the save is in flight the draft cannot move, so the late answer always belongs to it.
    assert.equal(await dlg.locator("select").isDisabled(), true);
    assert.equal(await dlg.locator('input[type="checkbox"]').isDisabled(), true);
    const before = previews.length;
    fix.releaseHeld("late");
    await page.waitForFunction(() => /changed since preview/.test(document.querySelector(".ins-dialog").innerText));
    await page.waitForFunction(() => !document.querySelector('.ins-dialog button[type="submit"]').disabled);
    assert.deepEqual(previews.slice(before), ["Groceries"], "only the current category may be previewed again");
    assert.equal(await dlg.locator("select").inputValue(), "Groceries");
    await assertClean("r2:category-conflict");
    await context.close();
  }],

  ["new-6 fallback banners give the time of the data shown", async (browser) => {
    let fail = false;
    const early = Date.parse("2026-12-27T23:12:00Z"); // 07:12 SGT, received at 09:12
    const pages = [
      ["/api/v1/insights/wealth", "#/insights/wealth", "#/insights/wealth?scope=liquid", "ccy=SGD&range=12m&scope=all"],
      [PERSONAL, "#/insights/spending/personal", "#/insights/spending/personal?month=2026-11", "month=2026-12"],
      ["/api/v1/insights/activity", "#/insights/activity", "#/insights/activity?range=7d", "range=30d"],
      ["/api/v1/insights/spending/work", "#/insights/spending/work", "#/insights/spending/work?range=7d", "fixed=1&range=mtd"],
      ["/api/v1/insights/today", "#/insights", null, ""],
    ];
    const fix = makeFixture({
      expectedFailPaths: [...pages.map((p) => p[0]), "/api/v1/insights/sources"],
      customInsightsHandler: ({ pathname }) => {
        const hit = pages.find((p) => p[0] === pathname);
        if (pathname === "/api/v1/insights/sources") return fail ? { status: 503, body: { error: "x" } } : { body: { ...fixtureBody(pathname), as_of: early } };
        if (!hit) return null;
        return fail ? { status: 503, body: { error: "x" } } : { body: { ...fixtureBody(pathname, hit[3]), as_of: early } };
      },
    });
    const { context, page, assertClean } = await openApp(browser, fix, { hash: "#/insights" });
    for (const [pathname, hash, change] of pages) {
      fail = false;
      await page.evaluate((h) => { location.hash = "#/insights/activity?range=90d"; location.hash = h; }, hash);
      await page.waitForFunction(() => document.querySelector(".ins-page")?.getAttribute("aria-busy") === "false");
      fail = true;
      if (change) await page.evaluate((h) => { location.hash = h; }, change);
      else await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
      const banner = page.locator('main [role="alert"]', { hasText: /showing/ }).first();
      await banner.waitFor();
      const text = await banner.innerText();
      assert.ok(text.includes("07:12") && !text.includes("09:12"), `${pathname}: ${text}`);
    }
    await page.locator(".ins-sources-btn").click();
    await page.locator(".ins-dialog").getByRole("button", { name: "Refresh" }).click();
    await page.waitForFunction(() => /Could not refresh sources · showing data from 07:12/.test(document.querySelector(".ins-dialog").innerText));
    await assertClean("r2:banner-time");
    await context.close();
  }],

  ["new-7 a repeated import names the ledger's local day", async (browser) => {
    const fix = makeFixture({
      expectedFailPaths: [`${LEDGER}/imports`],
      stepQueue: [
        { method: "POST", path: `${LEDGER}/imports/preview`, step: "a15-success/002" },
        { method: "POST", path: `${LEDGER}/imports`, statusOverride: 409, bodyOverride: { error: "already imported", code: "already_imported", imported_at: Date.parse("2026-12-27T17:30:00Z") } },
      ],
    });
    const { context, page, assertClean } = await openPersonal(browser, fix);
    await openImport(page);
    await page.locator('.ins-dialog input[type="file"]').setInputFiles(CLEAN_FILE);
    await page.locator('.ins-dialog button[type="submit"]:enabled').click();
    await page.locator(".ins-dialog").getByRole("button", { name: /Import \d+ new/ }).click();
    await page.waitForFunction(() => /already imported/.test(document.querySelector(".ins-dialog")?.innerText ?? ""));
    const text = await dialogText(page);
    assert.ok(text.includes("28 Dec.") && !text.includes("27 Dec."), text.slice(-300));
    await assertClean("r2:import-day");
    await context.close();
  }],

  ["4 Source status says when the review queue is unavailable, also on phones", async (browser) => {
    for (const width of [1280, 390]) {
      let broken = true;
      const fix = makeFixture({
        customInsightsHandler: ({ pathname }) =>
          pathname === "/api/v1/insights/sources" && broken
            ? { body: { ...fixtureBody(pathname), review: null, errors: { review: "unavailable" } } }
            : null,
      });
      const { context, page, assertClean } = await openApp(browser, fix, { width, height: 844, hash: "#/insights/activity" });
      await page.waitForSelector(".ins-page h1");
      await page.locator(".ins-sources-btn").click();
      const alert = page.locator(".ins-dialog [role='alert']", { hasText: "Review queue unavailable" });
      await alert.waitFor();
      broken = false;
      await alert.getByRole("button", { name: "Retry" }).click();
      await alert.waitFor({ state: "detached" });
      await assertClean(`r2:sources-review-${width}`);
      await context.close();
    }
  }],

  ["6 a dialog stays open until its save is answered, and the page then shows the result", async (browser) => {
    /** Everything a person can do to close a dialog. The second Escape in a row cannot be prevented by script. */
    const tryToClose = async (page, label) => {
      await page.waitForTimeout(80);
      await page.keyboard.press("Escape");
      await page.keyboard.press("Escape");
      await page.mouse.click(5, 5);
      await page.locator(".ins-dialog .ins-iconbtn").click({ force: true });
      await page.waitForTimeout(80);
      assert.equal(await page.locator(".ins-dialog[open]").count(), 1, `${label}: must stay open while saving`);
      assert.ok(await page.evaluate(() => document.querySelector(".ins-dialog").contains(document.activeElement)), `${label}: focus must stay in the dialog`);
    };
    const finished = async (page, text, toast) => {
      await page.waitForFunction(() => !document.querySelector(".ins-dialog"));
      await waitText(page, text);
      await page.locator(".ins-toast", { hasText: toast }).waitFor();
    };
    for (const [overlay, open, field, value, path_, steps, total, toast] of [
      ["base", /Update CPF/i, 'input[name="amount"]', "52000.00", `${WEALTH}/balances`, "a17-success", "S$299,179.55", "CPF saved"],
      ["partial-qqq", "Set price", 'input[inputmode="decimal"]', "677.26", `${WEALTH}/prices`, "a18-success", "S$298,179.55", "price saved"],
    ]) {
      let holdRead = false;
      const fix = makeFixture({
        overlay,
        stepQueue: [{ method: "POST", overlay, path: path_, step: `${steps}/002`, hold: "post", validateRequest: () => { holdRead = true; }, after: steps.slice(0, 3) }],
        customInsightsHandler: async ({ pathname, waitIfHeld }) => {
          if (pathname === WEALTH && holdRead) {
            holdRead = false;
            await waitIfHeld("read");
          }
          return null;
        },
      });
      const { context, page, assertClean } = await openApp(browser, fix, { hash: overlay === "base" ? "#/insights/wealth" : "#/insights/wealth?holding=qqq" });
      await page.getByRole("button", { name: open }).first().click();
      await page.locator(`.ins-dialog ${field}`).fill(value);
      await page.locator('.ins-dialog button[type="submit"]').click();
      await tryToClose(page, `${steps} POST`);
      fix.releaseHeld("post");
      await tryToClose(page, `${steps} read`);
      fix.releaseHeld("read");
      await finished(page, total, toast);
      await assertClean(`r2:held-${steps}`);
      await context.close();
    }
    for (const [step, path_, extra, open, submit, total, toast] of [
      ["a09-success", `${LEDGER}/transactions`, { ignoreFields: ["client_id"] }, async (page) => {
        await page.getByRole("button", { name: "Add transaction" }).click();
        await page.locator('.ins-dialog input[name="merchant"]').fill("Toast Box");
        await page.locator('.ins-dialog input[name="amount"]').fill("6.40");
      }, "Save transaction", "S$2,072.65", ""],
      ["a12-success", `${LEDGER}/transactions/116/duplicate`, {}, (page) => page.getByRole("button", { name: "Compare" }).click(), "Same purchase", "5 in December", ""],
    ]) {
      const fix = makeFixture({ stepQueue: [{ method: "POST", path: path_, step: `${step}/002`, ...extra, hold: "post", after: step.slice(0, 3) }] });
      const { context, page, assertClean } = await openPersonal(browser, fix);
      await open(page);
      await page.locator(".ins-dialog").getByRole("button", { name: submit }).click();
      await tryToClose(page, step);
      fix.releaseHeld("post");
      await finished(page, total, toast);
      await assertClean(`r2:held-${step}`);
      await context.close();
    }
    // A failed save gives the dialog, the draft and the focus back, and Escape works again.
    {
      const fix = makeFixture({ expectedFailPaths: [`${WEALTH}/balances`], stepQueue: [{ method: "POST", path: `${WEALTH}/balances`, statusOverride: 503, bodyOverride: { error: "Try again" } }] });
      const { context, page, assertClean } = await openApp(browser, fix, { hash: "#/insights/wealth" });
      await page.getByRole("button", { name: /Update CPF/i }).first().click();
      await page.locator('.ins-dialog input[name="amount"]').fill("52000.00");
      await page.locator('.ins-dialog button[type="submit"]').click();
      await page.locator(".ins-dialog [role='alert']").waitFor();
      assert.equal(await page.locator('.ins-dialog input[name="amount"]').inputValue(), "52000.00");
      assert.ok(await page.evaluate(() => document.activeElement?.matches('.ins-dialog button[type="submit"]')), "focus returns to Save");
      await page.keyboard.press("Escape");
      await page.waitForFunction(() => !document.querySelector(".ins-dialog"));
      await assertClean("r2:held-failed");
      await context.close();
    }
  }],

  ["7 attention shows the current severity and reason of a source", async (browser) => {
    const today = fixtureBody("/api/v1/insights/today", "", { overlay: "stale-aws" });
    const sources = fixtureBody("/api/v1/insights/sources", "", { overlay: "stale-aws" });
    const aws = sources.sources.find((s) => s.id === "aws");
    Object.assign(aws, { status: "error", last_failure_at: Date.parse("2026-12-28T01:02:00Z"), error: { kind: "auth", http_status: 401, message: "Unauthorized" } });
    Object.assign(sources.issues.find((i) => i.key === "source:aws"), { level: "crit", reason: "AWS fetch failed" });
    sources.worst = "crit";
    const fix = makeFixture({
      customInsightsHandler: ({ pathname }) =>
        pathname === "/api/v1/insights/today" ? { body: today } : pathname === "/api/v1/insights/sources" ? { body: sources } : null,
    });
    const { context, page, assertClean } = await openApp(browser, fix, { hash: "#/insights" });
    await waitText(page, "Needs attention");
    const panel = page.locator("section", { has: page.locator("h2", { hasText: "Needs attention" }) });
    await page.waitForFunction(() => document.body.innerText.includes("AWS fetch failed"));
    const text = await panel.innerText();
    assert.ok(!text.includes("AWS data is stale") && text.includes("401"), text);
    assert.ok(text.indexOf("AWS fetch failed") < text.indexOf("CPF"), "a critical item leads the list");
    await assertClean("r2:attention");
    await context.close();
  }],

  ["8 an out-of-range day is dropped before any request when the calendar failed", async (browser) => {
    const act = fixtureBody("/api/v1/insights/activity", "range=30d");
    act.heatmap = null;
    act.errors = { heatmap: "unavailable" };
    const fix = makeFixture({ customInsightsHandler: ({ pathname }) => (pathname === "/api/v1/insights/activity" ? { body: act } : null) });
    const { context, page, assertClean } = await openApp(browser, fix, { hash: "#/insights/activity?day=2021-01-01" });
    await waitText(page, "Contributions");
    await page.waitForFunction(() => !location.hash.includes("2021"));
    await page.waitForTimeout(100);
    assert.equal(fix.state.requests.filter((r) => r.pathname.endsWith("/activity/day")).length, 0);
    await page.evaluate(() => { location.hash = "#/insights/activity?day=2026-12-28"; });
    await page.waitForFunction(() => document.querySelector("#ins-events")?.innerText.includes("5 commits"));
    await assertClean("r2:bad-day");
    await context.close();
  }],

  ["9 Today clamps the previous month and labels estimates", async (browser) => {
    const today = fixtureBody("/api/v1/insights/today");
    today.today = { utc: "2026-03-31", local: "2026-03-31", utc_offset_minutes: 480 };
    today.personal.month = "2026-03";
    today.personal.compared.days = 31;
    Object.assign(today.pace.personal, { limit: 31, delta: "12.00" });
    today.pace.personal.current.month = "2026-03";
    today.pace.personal.previous.month = "2026-02";
    const fix = makeFixture({ customInsightsHandler: ({ pathname }) => (pathname === "/api/v1/insights/today" ? { body: today } : null) });
    const { context, page, assertClean } = await openApp(browser, fix, { hash: "#/insights" });
    await waitText(page, "US$488.29");
    const text = await page.locator("main").innerText();
    assert.equal(text.split("vs 1–28 Feb").length - 1, 2, text.slice(0, 900));
    assert.ok(!text.includes("1–31 Feb"));
    assert.ok((await page.locator("a.ins-tile", { hasText: "Work spend" }).innerText()).includes("AWS estimated until invoiced"));
    await page.getByRole("button", { name: "Work", exact: true }).click();
    const pace = page.locator("section", { has: page.locator("h2", { hasText: "Spending pace" }) });
    assert.ok((await pace.innerText()).includes("AWS estimated until invoiced"));
    await assertClean("r2:march");
    await context.close();
  }],

  ["10 failed CI coverage and incomplete days are never stated as fact", async (browser) => {
    const act = fixtureBody("/api/v1/insights/activity", "range=30d");
    Object.assign(act, { ci: null, latest_runs: [], errors: { ci: "unavailable" } });
    const fix = makeFixture({ customInsightsHandler: ({ pathname }) => (pathname === "/api/v1/insights/activity" ? { body: act } : null) });
    const first = await openApp(browser, fix, { hash: "#/insights/activity" });
    await waitText(first.page, "Latest runs");
    const text = await first.page.locator("main").innerText();
    assert.ok(!text.includes("No runs in this period") && text.includes("runs in this period are unknown"));
    await first.assertClean("r2:ci-error");
    await first.context.close();
    const second = await openApp(browser, makeFixture({ overlay: "new-repo" }), { hash: "#/insights/activity" });
    await waitText(second.page, "Contributions");
    const label = `${await second.page.locator("main").innerText()}\n${await second.page.locator(".ins-heat").getAttribute("aria-label")}`;
    assert.ok(!label.includes("across covered days"));
    assert.equal(label.match(/at least 1,141 [a-z -]*commits known so far/gi)?.length, 2, label.slice(0, 600));
    await second.assertClean("r2:new-repo");
    await second.context.close();
  }],

  ["13 top bar targets, tile charts and the week chart", async (browser) => {
    for (const width of [360, 390]) {
      const { context, page, assertClean } = await openApp(browser, makeFixture(), { width, height: 800, hash: "#/insights" });
      for (const hash of ["#/insights", "#/insights/activity", "#/insights/spending/work", "#/insights/spending/personal", "#/insights/wealth"]) {
        await page.evaluate((h) => { location.hash = h; }, hash);
        await page.waitForFunction(() => document.querySelector(".ins-page")?.getAttribute("aria-busy") === "false");
        for (const cls of [".ins-sources-btn", ".ins-privacy-btn"]) {
          const box = await page.locator(cls).boundingBox();
          assert.ok(box.width >= 44 && box.height >= 44, `${width} ${hash} ${cls}: ${box.width}×${box.height}`);
          assert.ok(box.x >= 0 && box.x + box.width <= width, `${width} ${hash} ${cls} leaves the screen`);
        }
        await assertNoOverflow(page, `${hash}-${width}`);
      }
      await assertClean(`r2:targets-${width}`);
      await context.close();
    }
    // The longest status label must fit the narrowest bar as well.
    {
      const fix = makeFixture({ expectedFailPaths: ["/api/v1/insights/sources"], customInsightsHandler: ({ pathname }) => (pathname === "/api/v1/insights/sources" ? { status: 503, body: { error: "Unavailable" } } : null) });
      const { context, page, assertClean } = await openApp(browser, fix, { width: 360, height: 800, hash: "#/insights/wealth" });
      await page.waitForFunction(() => /unavailable/i.test(document.querySelector(".ins-sources-btn")?.innerText ?? ""));
      await assertNoOverflow(page, "sources-unavailable-360");
      await assertClean("r2:targets-unavailable");
      await context.close();
    }
    const { context, page, assertClean } = await openApp(browser, makeFixture(), { hash: "#/insights" });
    await waitText(page, "US$488.29");
    const sparks = page.locator(".ins-trio .ins-mini svg");
    assert.equal(await sparks.count(), 3);
    for (const label of await sparks.evaluateAll((els) => els.map((e) => e.getAttribute("aria-label")))) {
      assert.match(label, /first .*\d.* on .*latest .* on .*lowest .* highest .*unknown/, label);
    }
    const assets = page.locator(".ins-tile-card", { hasText: "Total assets" });
    await assets.locator("summary").click();
    assert.equal(await page.evaluate(() => location.hash), "#/insights", "the table is not part of the tile link");
    assert.equal(await assets.locator("tbody tr").count(), 31);
    await page.locator(".ins-privacy-btn").click();
    const hidden = await page.locator(".ins-trio").evaluate((el) => `${el.innerText} ${[...el.querySelectorAll("[aria-label]")].map((e) => e.getAttribute("aria-label")).join(" ")}`);
    assert.ok(!/\d[.,]\d/.test(hidden), `tile charts must hide amounts: ${hidden.slice(0, 400)}`);
    const week = page.locator('section[aria-label="Shipped"] .ins-week svg');
    assert.equal(await page.locator('section[aria-label="Shipped"] .ins-week [tabindex="0"], section[aria-label="Shipped"] .ins-week a').count(), 1, "one tab stop");
    await week.focus();
    await page.keyboard.press("Home");
    const readout = page.locator(".ins-week-readout");
    const firstDay = await readout.innerText();
    await page.keyboard.press("ArrowRight");
    assert.notEqual(await readout.innerText(), firstDay);
    await page.keyboard.press("End");
    assert.ok((await readout.innerText()).includes("28 Dec 2026"), await readout.innerText());
    await page.keyboard.press("ArrowLeft");
    await page.keyboard.press("Enter");
    await page.waitForFunction(() => location.hash === "#/insights/activity?range=7d&day=2026-12-27&focus=events");
    await assertClean("r2:tile-charts");
    await context.close();
  }],

  ["16 rule conflict saved without a rule, and Keep both", async (browser) => {
    const fix = makeFixture({
      expectedFailPaths: [`${LEDGER}/transactions/93/category`],
      stepQueue: [
        { method: "GET", path: `${LEDGER}/rules/preview`, step: "a11-success/002" },
        { method: "POST", path: `${LEDGER}/transactions/93/category`, step: "browser-rule-exists-flow/001" },
        { method: "POST", path: `${LEDGER}/transactions/93/category`, step: "browser-no-rule/001", after: "no-rule" },
        { method: "POST", path: `${LEDGER}/transactions/116/duplicate`, step: "browser-keep-both/001", after: "keep-both" },
      ],
    });
    const { context, page, assertClean } = await openPersonal(browser, fix);
    const dlg = page.locator(".ins-dialog");
    await page.locator("#ins-review .ins-row", { hasText: "0174" }).getByRole("button").click();
    await dlg.locator("select").selectOption("Dining");
    await dlg.locator('input[type="checkbox"]').check();
    await dlg.locator('button[type="submit"]:enabled').click();
    await dlg.getByRole("button", { name: "Save category without a rule" }).click();
    await waitText(page, "Category saved · 5 left to review");
    await dlg.waitFor({ state: "detached" });
    await assertLedger(page, "no-rule");
    const burnt = page.locator('table[aria-label="Transactions"] tr', { hasText: "Burnt Ends" });
    assert.equal(await burnt.filter({ hasText: "excluded" }).count(), 1, "one entry of the pair is not counted yet");
    await page.getByRole("button", { name: "Compare" }).click();
    await dlg.getByRole("button", { name: "Keep both" }).click();
    await waitText(page, "Both purchases counted");
    await waitText(page, "S$2,252.45");
    await assertLedger(page, "keep-both");
    assert.equal(await burnt.count(), 2);
    assert.equal(await burnt.filter({ hasText: "excluded" }).count(), 0, "both entries count");
    assert.equal(await page.getByRole("button", { name: "Compare" }).count(), 0);
    await assertClean("r2:no-rule-keep-both");
    await context.close();
  }],

  ["16 dismissing a subscription suggestion can be undone", async (browser) => {
    const put = { method: "PUT", path: `${LEDGER}/subscriptions/SIMPLY%20FITNESS`, query: "month=2026-12" };
    const fix = makeFixture({
      stepQueue: [
        { ...put, step: "browser-dismiss/001", after: "dismissed" },
        { ...put, step: "browser-dismiss/002", after: "undone" },
      ],
    });
    const { context, page, assertClean } = await openPersonal(browser, fix);
    await waitText(page, "Is Simply Fitness recurring?");
    await page.getByRole("button", { name: "Dismiss", exact: true }).click();
    await waitText(page, "Is Singtel recurring?");
    await waitText(page, "Simply Fitness dismissed.");
    await page.getByRole("button", { name: "Undo" }).click();
    await waitText(page, "Is Simply Fitness recurring?");
    await assertLedger(page, "undone");
    await assertClean("r2:dismiss-undo");
    await context.close();
  }],

  ["16 every import shows the ledger it produced", async (browser) => {
    for (const [overlay, slug, file, checks, absent] of [
      ["base", "browser-dirty-import", DIRTY_FILE, ["S$2,122.15", "Income recorded", "S$55.90", "Bank data covered through 26 Dec", "not recorded", "SHOPEE SG"], ["after spending"]],
      ["no-csv", "browser-empty-clean", CLEAN_FILE, ["S$473.25", "Partial bank coverage: 24–28 Dec", "No comparable verified coverage", "SHOPEE SG"], ["covered through", "after spending"]],
      ["no-csv", "browser-empty-dirty", DIRTY_FILE, ["S$473.25", "Partial · unverified bank rows", "Unverified rows on dbs-savings", "not recorded"], ["24–28 Dec", "covered through", "after spending"]],
    ]) {
      const fix = makeFixture({
        overlay,
        stepQueue: [
          { method: "POST", path: `${LEDGER}/imports/preview`, step: `${slug}/001` },
          { method: "POST", path: `${LEDGER}/imports`, step: `${slug}/002`, after: slug.replace(/^browser-|-import$/g, "") },
        ],
      });
      const { context, page, assertClean } = await openApp(browser, fix, { hash: "#/insights/spending/personal?all=1" });
      await page.waitForSelector("#ins-month-select");
      await openImport(page);
      await page.locator('.ins-dialog input[name="account"]').fill("dbs-savings");
      await page.locator('.ins-dialog input[type="file"]').setInputFiles(file);
      await page.locator('.ins-dialog button[type="submit"]:enabled').click();
      await page.locator(".ins-dialog").getByRole("button", { name: /Import \d+ new/ }).click();
      await page.waitForFunction(() => !document.querySelector(".ins-dialog"));
      for (const text of checks) await waitText(page, text);
      const main = await page.locator("main").innerText();
      for (const text of absent) assert.ok(!main.includes(text), `${slug}: must not say "${text}"`);
      await assertLedger(page, slug.replace(/^browser-|-import$/g, ""), { overlay });
      await assertClean(`r2:${slug}`);
      await context.close();
    }
  }],

  ["16 an import whose preview drifted is previewed again with the same bytes", async (browser) => {
    const query = "account=dbs-savings&name=dbs-savings-dec-clean.csv&period_from=2026-12-24&period_to=2026-12-28";
    const first = manifestLoader.lookup({ overlay: "base", method: "POST", path: `${LEDGER}/imports/preview`, query, step: "a15-success/002" }).body;
    const clean = fs.readFileSync(CLEAN_FILE);
    const same = (rec, buf) => assert.equal(Buffer.compare(buf, clean), 0);
    const confirmWith = (digest) => (rec, buf) => {
      same(rec, buf);
      assert.equal(new URLSearchParams(rec.rawQuery).get("preview"), digest);
    };
    const fix = makeFixture({
      expectedFailPaths: [`${LEDGER}/imports`],
      stepQueue: [
        { method: "POST", path: `${LEDGER}/imports/preview`, step: "a15-success/002" },
        { method: "POST", path: `${LEDGER}/imports`, statusOverride: 409, bodyOverride: { error: "changed", code: "preview_changed" }, validateRequest: confirmWith(first.preview) },
        { method: "POST", path: `${LEDGER}/imports/preview`, step: "browser-drift/001" },
        { method: "POST", path: `${LEDGER}/imports`, step: "browser-drift/002", after: "drift" },
      ],
    });
    const { context, page, assertClean } = await openPersonal(browser, fix);
    await openImport(page);
    await page.locator('.ins-dialog input[type="file"]').setInputFiles(CLEAN_FILE);
    await page.locator('.ins-dialog button[type="submit"]:enabled').click();
    const confirm = page.locator(".ins-dialog").getByRole("button", { name: /Import \d+ new/ });
    await confirm.click();
    await page.waitForFunction(() => /changed since preview/.test(document.querySelector(".ins-dialog").innerText) && document.querySelector(".ins-dialog").innerText.includes("SHOPEE”"));
    await confirm.click();
    await waitText(page, "3 transactions imported");
    await assertLedger(page, "drift");
    await assertClean("r2:import-drift");
    await context.close();
  }],

  ["16 backdated entries land in their own month and day", async (browser) => {
    const fix = makeFixture({
      stepQueue: [
        { method: "POST", path: `${LEDGER}/transactions`, step: "browser-backdated/001", ignoreFields: ["client_id"], after: "backdated" },
        { method: "POST", path: "/api/v1/insights/wealth/balances", step: "browser-cpf-nov/001", after: "cpf-nov" },
      ],
    });
    const { context, page, assertClean } = await openPersonal(browser, fix);
    await page.getByRole("button", { name: "Add transaction" }).click();
    await page.locator('.ins-dialog input[name="merchant"]').fill("Toast Box");
    await page.locator('.ins-dialog input[name="amount"]').fill("6.40");
    await page.locator('.ins-dialog input[name="day"]').fill("2026-11-15");
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForFunction(() => location.hash.includes("month=2026-11") && !document.querySelector(".ins-dialog"));
    await assertLedger(page, "backdated", { month: "2026-11" });
    assert.equal(await page.locator('table[aria-label="Transactions"] tr', { hasText: "Toast Box" }).count(), 1);
    await page.evaluate(() => { location.hash = "#/insights/wealth"; });
    await page.getByRole("button", { name: /Update CPF/i }).first().click();
    await page.locator('.ins-dialog input[name="amount"]').fill("51500.00");
    await page.locator('.ins-dialog input[name="day"]').fill("2026-11-30");
    await page.locator('.ins-dialog button[type="submit"]').click();
    await waitText(page, "saved for 30 Nov");
    await waitText(page, "S$298,679.55");
    await waitText(page, "Sources current");
    await assertClean("r2:backdated");
    await context.close();
  }],

  ["16 a style sheet that takes longer than ten seconds ends in the neutral message, and Retry brings the pages", async (browser) => {
    // No failure is allowed for: every request succeeds, only the style sheet comes after the page has given up.
    const fix = makeFixture({ cssDelayMs: 11_000 });
    const seen = [];
    const handle = fix.handleRoute;
    fix.handleRoute = (route) => {
      const { pathname } = new URL(route.request().url());
      if (pathname.startsWith("/api/v1/modules")) seen.push({ pathname, at: Date.now(), request: route.request() });
      return handle(route);
    };
    const outcome = async ({ pathname, request }) =>
      [pathname, request.failure()?.errorText ?? (await request.response())?.status()];
    const [MODULES, JS, CSS] = START_PATHS;
    const { context, page, assertClean } = await openApp(browser, fix, { hash: "#/insights" });
    await page.getByRole("heading", { name: "This page could not be loaded" }).waitFor({ timeout: 14_000 });
    const shownAt = Date.now();
    const answered = fix.state.orderLog.filter((x) => x.startsWith("m2:css:"));
    const sheet = seen.find((r) => r.pathname === CSS);
    assert.ok(sheet, `the style sheet was requested: ${seen.map((r) => r.pathname)}`);
    assert.ok(shownAt - sheet.at >= 9_500, `the message waits for the 10 s limit, came after ${shownAt - sheet.at} ms`);
    assert.deepEqual(answered, ["m2:css:start"], "the style sheet is still on its way when the message appears");
    await page.waitForTimeout(1_500);
    assert.deepEqual(
      (await Promise.all(seen.map(outcome))).sort(),
      [[MODULES, 200], [JS, 200], [CSS, 200]].sort(),
      "one descriptor, the script, and a style sheet that arrives too late to change anything",
    );
    assert.equal(await page.locator(".ins-page, .ins-top-tools").count(), 0);
    assert.equal(await page.locator('link[href*="/api/v1/modules/a/"]').count(), 0);
    assert.equal(fix.state.requests.filter((r) => r.pathname.startsWith("/api/v1/insights/")).length, 0);
    const text = await page.locator("body").innerText();
    assert.ok(!PRIVATE_WORDS.test(text), `the public shell names nothing private: ${text}`);
    const retry = page.getByRole("button", { name: "Retry", exact: true });
    assert.equal(await retry.count(), 1);
    await page.evaluate(() => { location.hash = "#/"; });
    await page.locator("header.page-title h1", { hasText: "Overview" }).waitFor();
    assert.equal(await retry.count(), 1, "Overview offers the Retry too");
    await page.evaluate(() => { location.hash = "#/insights"; });
    // The style sheet arrives in time again.
    fix.state.cssDelayMs = 0;
    startWorks(fix);
    seen.length = 0;
    await retry.click();
    await page.locator(".ins-page h1", { hasText: "Today" }).waitFor();
    assert.equal(await page.locator('link[href*="/api/v1/modules/a/"]').count(), 1);
    assert.deepEqual(
      (await Promise.all(seen.map(outcome))).sort(),
      [MODULES, JS, CSS].map((p) => [p.replace(VALID_TICKET, fix.state.ticket), 200]).sort(),
      "Retry loads everything once with a new ticket",
    );
    assert.equal(await retry.count(), 0);
    await assertClean("r2:css-timeout");
    await context.close();
  }],
  ["f15 no chart readout ever moves the page, with a mouse or a finger", async (browser) => {
    const height = (page) => page.evaluate(() => document.documentElement.scrollHeight);
    for (const touch of [false, true]) {
      const { context, page, assertClean } = await openApp(browser, makeFixture(), { width: touch ? 390 : 1440, height: 844, hasTouch: touch, hash: "#/insights" });
      for (const [hash, marker] of [["#/insights/spending/work", "US$535.15"], ["#/insights/wealth", "S$298,179.55"], ["#/insights/activity", "CI pass rate"], ["#/insights", "Spending pace"]]) {
        await page.evaluate((h) => { location.hash = h; }, hash);
        await waitText(page, marker);
        const charts = page.locator('main svg[aria-roledescription="interactive chart"]');
        for (let i = 0; i < (await charts.count()); i++) {
          const chart = charts.nth(i);
          // Choosing a day on Daily commits opens that day's events, which is meant to change the page.
          if (/^Daily commits/.test(await chart.getAttribute("aria-label"))) continue;
          await chart.evaluate((el) => el.scrollIntoView({ block: "center" }));
          await page.waitForTimeout(60);
          const before = [await height(page), await page.evaluate(() => scrollY)];
          const box = await chart.boundingBox();
          const at = [box.x + box.width / 2, box.y + box.height / 2];
          if (touch) await page.touchscreen.tap(...at);
          else await page.mouse.click(...at);
          await page.waitForTimeout(80);
          const label = `${hash} chart ${i} ${touch ? "tap" : "click"}`;
          assert.deepEqual([await height(page), await page.evaluate(() => scrollY)], before, `${label} moved the page`);
          const readout = page.locator(".ins-readout");
          assert.equal(await readout.count(), 1, `${label}: readout`);
          if (touch) {
            const r = await readout.boundingBox();
            const tabs = await page.locator(".ins-tabs").boundingBox();
            assert.ok(r.y >= 0 && r.y + r.height <= tabs.y && r.x >= 0 && r.x + r.width <= 390, `${label}: readout must stay on the screen, above the tabs`);
            assert.ok(at[1] < r.y || at[1] > r.y + r.height, `${label}: the readout must not cover the tapped point`);
            await page.touchscreen.tap(195, 200 > at[1] - 120 && 200 < at[1] + 120 ? 90 : 200);
            assert.equal(await readout.count(), 0, `${label}: a tap elsewhere dismisses it`);
            if ((await page.evaluate(() => location.hash.split("?")[0])) !== hash.split("?")[0] || (await page.locator(".ins-dialog").count())) {
              throw new Error(`${label}: the dismissing tap hit a control`);
            }
          } else await page.mouse.move(2, 2);
        }
      }
      await assertClean(`r2:readout-${touch}`);
      await context.close();
    }
  }],

  ["f16 every control on a phone is at least 44 by 44, also in dialogs", async (browser) => {
    const small = (page, scope) => page.evaluate((root) => {
      const out = [];
      for (const el of document.querySelectorAll(`:is(${root}) :is(button, a, select, summary, input)`)) {
        // A checkbox is pressed through its label.
        const target = el.matches('input[type="checkbox"]') ? el.closest("label") ?? el : el;
        const r = target.getBoundingClientRect();
        if (!r.width || !r.height) continue;
        if (r.width < 43.5 || r.height < 43.5) out.push(`${el.tagName}.${el.className} "${(el.textContent || el.name || "").trim().slice(0, 24)}" ${Math.round(r.width)}×${Math.round(r.height)}`);
      }
      return [...new Set(out)];
    }, scope);
    for (const width of [360, 680, 859]) {
      const { context, page, assertClean } = await openApp(browser, makeFixture(), { width, height: 844, hash: "#/insights" });
      for (const [hash, marker] of [["#/insights", "Spending pace"], ["#/insights/activity?range=30d&day=2026-12-27", "CI pass rate"], ["#/insights/spending/work", "US$535.15"], ["#/insights/spending/personal", "Bank data covered"], ["#/insights/wealth", "S$298,179.55"]]) {
        await page.evaluate((h) => { location.hash = h; }, hash);
        await waitText(page, marker);
        assert.deepEqual(await small(page, ".ins-page, .ins-top-tools, .ins-tabs"), [], `${width} ${hash}`);
        const openers = hash.endsWith("personal")
          ? [
              ["Add", page.getByRole("button", { name: "Add transaction" })],
              ["Import", page.getByRole("button", { name: "Import CSV" })],
              ["Duplicate", page.getByRole("button", { name: "Compare" })],
              ["Category", page.locator("#ins-review .ins-row", { hasText: "0174" }).getByRole("button")],
              ["Edit", page.locator('table[aria-label="Transactions"] tbody button').first()],
            ]
          : hash.endsWith("wealth") ? [["Balance", page.getByRole("button", { name: /Update CPF/i })]] : [];
        for (const [name, opener] of openers) {
          await opener.first().click();
          await page.waitForSelector(".ins-dialog");
          assert.deepEqual(await small(page, ".ins-dialog"), [], `${width} dialog ${name}`);
          await assertNoOverflow(page, `${width} dialog ${name}`);
          await page.keyboard.press("Escape");
        }
      }
      await page.locator(".ins-sources-btn").click();
      await page.waitForSelector(".ins-dialog");
      assert.deepEqual(await small(page, ".ins-dialog"), [], `${width} Source status`);
      await assertClean(`r2:targets-all-${width}`);
      await context.close();
    }
  }],

  ["f-new-2 a refresh of Activity or Personal never moves focus or scroll", async (browser) => {
    const activity = "/api/v1/insights/activity";
    for (const [hash, marker, detail, change] of [
      ["#/insights/activity?range=30d&day=2026-12-27&focus=events", "Pull requests", `${activity}/day`, (body) => { body.pull_requests[0].title = "second answer"; }],
      ["#/insights/spending/personal?month=2026-12&focus=review", "Bank data covered", PERSONAL, (body) => { body.review.items[0].tx.merchant = "second answer"; }],
    ]) {
      // The second round of answers takes two seconds, and the detail in it is visibly different.
      const seen = {};
      const fix = makeFixture({
        customInsightsHandler: ({ pathname, rawQuery }) => {
          seen[pathname] = (seen[pathname] ?? 0) + 1;
          if (seen[pathname] !== 2 || (pathname !== detail && pathname !== activity)) return null;
          const body = fixtureBody(pathname, rawQuery);
          if (pathname === detail) change(body);
          return { body, delayMs: 2_000 };
        },
      });
      const { context, page, assertClean } = await openApp(browser, fix, { width: 1440, height: 900, hash });
      await waitText(page, marker);
      const target = hash.includes("activity") ? "ins-events" : "ins-review";
      await page.waitForFunction((id) => document.activeElement?.id === id, target);
      await settled(page);
      await page.locator(".ins-privacy-btn").focus();
      await page.evaluate(() => window.scrollTo(0, document.documentElement.scrollHeight));
      const before = await page.evaluate(() => scrollY);
      assert.ok(before > 300);
      assert.ok(!(await page.locator("main").innerText()).includes("second answer"));
      await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
      await waitText(page, "second answer", 15_000);
      // The answer is on the page; let the effects, animation frames and timers that follow a render run.
      await page.evaluate(() => new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(() => setTimeout(done, 300)))));
      assert.equal(seen[detail], 2, "the open detail is read again, once");
      assert.equal(await page.evaluate(() => scrollY), before, `${hash}: the refresh scrolled the page`);
      assert.ok(await page.evaluate(() => document.activeElement?.classList.contains("ins-privacy-btn")), `${hash}: the refresh took the focus`);
      await assertClean("r2:refresh-focus");
      await context.close();
    }
  }],

  ["f-new-3 an unconfirmed streak fits its panel at every width", async (browser) => {
    for (const width of [390, 1024, 1280, 1440]) {
      for (const days of [1, 113]) {
        const body = fixtureBody("/api/v1/insights/activity", "range=30d", { overlay: "partial-search" });
        assert.equal(body.summary.streak.current_unconfirmed, true);
        body.summary.streak.current = days;
        const fix = makeFixture({ overlay: "partial-search", customInsightsHandler: ({ pathname }) => (pathname === "/api/v1/insights/activity" ? { body } : null) });
        const { context, page, assertClean } = await openApp(browser, fix, { width, height: 900, hash: "#/insights/activity" });
        await page.waitForSelector(".ins-stats");
        await assertNoOverflow(page, `partial-search ${width}`);
        const cut = await page.evaluate(() => {
          const panel = document.querySelector(".ins-stats").getBoundingClientRect();
          return [...document.querySelectorAll(".ins-stats > div > *")]
            .filter((el) => { const r = document.createRange(); r.selectNodeContents(el); return r.getBoundingClientRect().right > Math.min(panel.right, el.parentElement.getBoundingClientRect().right) + 0.5; })
            .map((el) => el.textContent);
        });
        assert.deepEqual(cut, [], `${width}: text leaves its cell`);
        assert.match(await page.locator(".ins-stats").innerText(), /unconfirmed/i);
        await assertClean("r2:streak");
        await context.close();
      }
    }
  }],

  ["f-new-4 Retry beside a failed source status reads the sources again", async (browser) => {
    let down = true;
    const fix = makeFixture({
      expectedFailPaths: ["/api/v1/insights/sources"],
      customInsightsHandler: ({ pathname }) => (pathname === "/api/v1/insights/sources" && down ? { status: 503, body: { error: "down" } } : null),
    });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1440, height: 900 });
    const panel = page.locator('section[aria-label="Needs attention"]');
    await panel.getByText("Source status unavailable").waitFor();
    const count = () => fix.state.requests.filter((r) => r.pathname === "/api/v1/insights/sources").length;
    down = false;
    let n = count();
    await panel.getByRole("button", { name: "Retry" }).click();
    await page.waitForFunction(() => document.querySelector(".ins-sources-btn").innerText.includes("1 to check"));
    assert.equal(count(), n + 1);
    // f-new-8: a later failure keeps the rows, says from when they are, and the pill says so as well.
    down = true;
    await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
    await panel.getByText(/Could not refresh source status · showing 09:12 SGT/).waitFor();
    assert.match(await page.locator(".ins-sources-btn").innerText(), /1 to check · refresh failed/);
    assert.ok((await panel.locator("[data-attention-key]").count()) > 0);
    down = false;
    n = count();
    await panel.getByRole("button", { name: "Retry" }).click();
    await page.waitForFunction(() => !/refresh failed/.test(document.querySelector(".ins-sources-btn").innerText));
    assert.equal(count(), n + 1);
    await assertClean("r2:retry-sources");
    await context.close();
  }],

  ["f-new-5 an expanded repository stays open while the day or range changes", async (browser) => {
    const { context, page, assertClean } = await openApp(browser, makeFixture({
      customInsightsHandler: ({ pathname, rawQuery }) =>
        pathname === "/api/v1/insights/activity/repo" && !rawQuery.includes("range=30d") ? { body: fixtureBody(pathname, "range=30d&repo=fixture%2Fpenatia") } : null,
    }), { width: 1440, height: 900, hash: "#/insights/activity" });
    const open = page.locator('.ins-repos button[aria-expanded="true"]');
    await page.locator(".ins-repos .ins-expand", { hasText: "penatia" }).first().click();
    await page.waitForFunction(() => document.querySelector(".ins-detail h4"));
    await page.getByRole("button", { name: "7d", exact: true }).click();
    await page.waitForFunction(() => location.hash.includes("range=7d"));
    await page.waitForTimeout(150);
    assert.equal(await open.count(), 1, "range");
    await page.locator('main svg[aria-label^="Daily commits"]').focus();
    await page.keyboard.press("Enter");
    await page.waitForFunction(() => location.hash.includes("day="));
    await page.waitForTimeout(150);
    assert.equal(await open.count(), 1, "day");
    await page.goBack();
    await page.waitForTimeout(150);
    assert.equal(await open.count(), 1, "Back");
    await open.click();
    assert.equal(await open.count(), 0);
    await assertClean("r2:open-repo");
    await context.close();
  }],

  ["f-new-6 a failed part of Today is named instead of an endless Checking", async (browser) => {
    let broken = true;
    const body = fixtureBody("/api/v1/insights/today", "", { overlay: "clear" });
    const fix = makeFixture({
      overlay: "clear",
      customInsightsHandler: ({ pathname }) => (pathname === "/api/v1/insights/today" && broken ? { body: { ...body, shipped: null, errors: { shipped: "unavailable" } } } : null),
    });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1440, height: 900 });
    const panel = page.locator('section', { has: page.locator("h2", { hasText: "Needs attention" }) });
    await panel.getByText("Part of Today could not be loaded").waitFor();
    assert.ok(!(await panel.innerText()).includes("Checking"));
    broken = false;
    await panel.getByRole("button", { name: "Retry" }).click();
    await waitText(page, "Nothing needs you");
    await assertClean("r2:today-part");
    await context.close();
  }],

  ["f-new-7 no report is read twice for one change", async (browser) => {
    const fix = makeFixture();
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1440, height: 900, hash: "#/insights/activity?range=30d&repo=evil/unknown" });
    await waitText(page, "CI pass rate");
    const reads = () => fix.state.requests.filter((r) => r.pathname.startsWith("/api/v1/insights/") && !r.pathname.endsWith("/sources")).map((r) => `${r.pathname.split("/insights/")[1]}?${r.rawQuery}`);
    await until(page, () => reads().length >= 1);
    assert.deepEqual(reads(), ["activity?range=30d"], "unknown repository");
    fix.state.requests.length = 0;
    for (const [i, day] of ["2026-12-27", "2026-12-24"].entries()) {
      await page.evaluate((d) => { location.hash = `#/insights/activity?range=30d&day=${d}&focus=events`; }, day);
      await until(page, () => reads().length >= i + 1);
    }
    assert.deepEqual(reads(), ["activity/day?day=2026-12-27", "activity/day?day=2026-12-24"]);
    await page.evaluate(() => { location.hash = "#/insights/spending/personal"; });
    await waitText(page, "Bank data covered");
    fix.state.requests.length = 0;
    for (const name of ["Dining", "Groceries"]) {
      await page.locator("button.ins-category", { hasText: name }).first().click();
      await page.waitForFunction((n) => location.hash.includes(`category=${n}`), name);
      await page.waitForTimeout(200);
    }
    assert.deepEqual(reads(), [], "a category only filters the month already loaded");
    await assertClean("r2:requests");
    await context.close();
  }],

  ["f-new-11 two unresolved sites stay two rows, and unknown counts are not zero", async (browser) => {
    const devices = makeBaseDevices();
    const fix = makeFixture({
      devices,
      catalog: { can_manage: true, revision: 1, sites: [], rooms: [], placements: devices.slice(0, 2).map((d, i) => ({ device_id: d.id, site_id: 900 + i, room_id: null })) },
      customInsightsHandler: ({ pathname }) => {
        if (pathname !== "/api/v1/insights/activity") return null;
        const body = fixtureBody(pathname, "range=30d");
        body.pull_requests.reviewed = null;
        body.reviews_by_repo[0].reviews = null;
        return { body };
      },
    });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1440, height: 900 });
    await waitText(page, "Machines");
    await page.waitForFunction(() => [...document.querySelectorAll(".ins-machine-heading")].filter((e) => e.innerText.includes("Unknown location")).length === 2);
    await page.evaluate(() => { location.hash = "#/insights/activity"; });
    await waitText(page, "Reviews given");
    const rows = await page.locator(".ins-rel").evaluateAll((els) => els.filter((e) => e.querySelector(".ins-track-unknown")).map((e) => e.innerText.replace(/\s+/g, " ").trim()));
    assert.equal(rows.length, 2, JSON.stringify(rows));
    for (const row of rows) assert.match(row, /—$/, row);
    await assertClean("r2:unknown");
    await context.close();
  }],

  ["f19 no amount is left on any page while hidden, including opened tables", async (browser) => {
    const { context, page, assertClean } = await openApp(browser, makeFixture(), { width: 1440, height: 900 });
    const amount = /(?:S\$|US\$|€|£|SGD|USD)\s?[−-]?\d|\b\d{1,3}(?:,\d{3})+\b|\b\d+\.\d{2}\b/g;
    const readable = () => page.evaluate(() => {
      for (const d of document.querySelectorAll("main details")) d.open = true;
      const parts = [document.querySelector("main").innerText];
      for (const el of document.querySelectorAll("main [aria-label], main [title], main [placeholder]")) {
        parts.push(el.getAttribute("aria-label") ?? "", el.getAttribute("title") ?? "", el.getAttribute("placeholder") ?? "");
      }
      for (const el of document.querySelectorAll("main input")) parts.push(el.value);
      return parts.join("\n");
    });
    const pages = [["#/insights", "Spending pace"], ["#/insights/spending/work?provider=openai", "Daily cost"], ["#/insights/spending/personal?all=1", "Bank data covered"], ["#/insights/wealth?holding=qqq", "Allocation"]];
    for (const hidden of [false, true]) {
      if (hidden) await page.locator(".ins-privacy-btn").click();
      for (const [hash, marker] of pages) {
        await page.evaluate((h) => { location.hash = h; }, hash);
        await waitText(page, marker);
        await page.waitForTimeout(150);
        const found = [...new Set((await readable()).match(amount) ?? [])];
        if (hidden) assert.deepEqual(found, [], `${hash} still shows amounts`);
        else assert.ok(found.length > 5, `${hash}: the pattern must find the amounts while they are shown`);
      }
    }
    await assertClean("r2:hide-all");
    await context.close();
  }],

  // ---- Round 3 ----
  ["r3-1a an opened allocation, then Back to a shorter list, keeps the page", async (browser) => {
    // End, Enter and Escape leave the last of five slices remembered; the liquid list has three.
    const fix = makeFixture();
    const { context, page, assertClean } = await openApp(browser, fix, { hash: "#/insights/wealth?scope=liquid" });
    await page.waitForFunction(() => document.querySelectorAll(".ins-arcs button").length === 3);
    await page.getByRole("button", { name: "All", exact: true }).click();
    await page.waitForFunction(() => document.querySelectorAll(".ins-arcs button").length === 5);
    await page.locator("svg.ins-ring").focus();
    for (const key of ["End", "Enter"]) await page.keyboard.press(key);
    await page.waitForSelector(".ins-dialog");
    await page.keyboard.press("Escape");
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"));
    await page.goBack();
    await page.waitForFunction(() => document.querySelectorAll(".ins-arcs button").length !== 5);
    await wealthIntact(page, "Back to Liquid");
    assert.equal((await sliceNames(page)).length, 3);
    await page.locator("svg.ins-ring").focus();
    await page.keyboard.press("ArrowRight");
    await wealthIntact(page, "arrows after Back");
    await assertClean("r3:alloc-back");
    await context.close();
  }],

  ["r3-1b a refresh that removes the asset keeps the page and closes its details for good", async (browser) => {
    for (const open of [false, true]) {
      let now = wealthBody("ccy=SGD&range=12m&scope=all");
      const fix = makeFixture({ customInsightsHandler: ({ pathname }) => (pathname === WEALTH ? { body: now } : null) });
      const { context, page, assertClean } = await openApp(browser, fix, { hash: "#/insights/wealth" });
      await waitText(page, "S$298,179.55");
      await openCrypto(page);
      if (!open) {
        await page.keyboard.press("Escape");
        await page.waitForFunction(() => !document.querySelector(".ins-dialog"));
      }
      const full = now;
      now = wealthBody("ccy=SGD&range=12m&scope=all", "missing-fx");
      assert.ok(!now.allocation.some((a) => a.class === "crypto"));
      await refreshNow(page);
      await page.waitForFunction(() => document.querySelectorAll(".ins-arcs button").length !== 5);
      await wealthIntact(page, `missing rate, details ${open}`);
      assert.equal(await page.locator(".ins-dialog").count(), 0, "details of an asset that is gone close");
      if (open) await waitText(page, "Crypto is no longer in this allocation");
      assert.ok(await page.evaluate(() => document.activeElement?.classList.contains("ins-ring")), "focus stays on the ring");
      now = full;
      await refreshNow(page);
      await page.waitForFunction(() => document.querySelectorAll(".ins-arcs button").length === 5);
      await page.waitForTimeout(150);
      assert.equal(await page.locator(".ins-dialog").count(), 0, "they do not open again on their own");
      await assertClean("r3:alloc-shrink");
      await context.close();
    }
  }],

  ["r3-1c a refresh that changes the order keeps the opened asset", async (browser) => {
    let now = wealthBody("ccy=SGD&range=12m&scope=all");
    const fix = makeFixture({ customInsightsHandler: ({ pathname }) => (pathname === WEALTH ? { body: now } : null) });
    const { context, page, assertClean } = await openApp(browser, fix, { hash: "#/insights/wealth" });
    await waitText(page, "S$298,179.55");
    const position = now.allocation.findIndex((a) => a.class === "crypto");
    await openCrypto(page);
    now = wealthBody("ccy=SGD&range=12m&scope=all", "partial-qqq");
    assert.notEqual(now.allocation[position].class, "crypto", "the fixture must really move Crypto");
    await refreshNow(page);
    await page.waitForFunction(() => /Partial/.test(document.querySelector("#ins-allocation").innerText));
    await page.waitForTimeout(100);
    const text = await dialogText(page);
    assert.ok(text.includes("Crypto") && text.includes("ETH") && !text.includes("DBS") && !text.includes("Equities"), text);
    await page.keyboard.press("Escape");
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"));
    assert.equal(await page.locator("svg.ins-ring .ins-ring-name").textContent(), "Crypto");
    await page.keyboard.press("ArrowRight");
    const order = now.allocation.map((a) => a.name);
    assert.equal(await page.locator("svg.ins-ring .ins-ring-name").textContent(), order[(order.indexOf("Crypto") + 1) % order.length]);
    await assertClean("r3:alloc-reorder");
    await context.close();
  }],

  ["r3-2 nothing can be edited while a save is unanswered, and a failure gives the draft back", async (browser) => {
    const add = async (page) => {
      await page.getByRole("button", { name: "Add transaction" }).click();
      await page.locator('.ins-dialog input[name="merchant"]').fill("Toast Box");
      await page.locator('.ins-dialog input[name="amount"]').fill("6.40");
    };
    const typed = (page, selector, value) => page.locator(`.ins-dialog ${selector}`).fill(value);
    for (const [name, overlay, hash, path_, open, field, value] of [
      ["balance", "base", "#/insights/wealth", `${WEALTH}/balances`, async (page) => {
        await page.getByRole("button", { name: /Update CPF/i }).first().click();
        await typed(page, 'input[name="amount"]', "52000.00");
      }, 'input[name="amount"]', "52000.00"],
      ["price", "partial-qqq", "#/insights/wealth?holding=qqq", `${WEALTH}/prices`, async (page) => {
        await page.getByRole("button", { name: "Set price" }).first().click();
        await typed(page, 'input[name="price"]', "677.26");
      }, 'input[name="price"]', "677.26"],
      ["add", "base", "#/insights/spending/personal?all=1", `${LEDGER}/transactions`, add, 'input[name="amount"]', "6.40"],
      ["edit", "base", "#/insights/spending/personal?all=1", `${LEDGER}/transactions/108`, async (page) => {
        await page.locator("tr", { hasText: "AMZN MKTP SG" }).first().locator("button.ins-expand").click();
        await typed(page, 'input[name="note"]', "Gift");
      }, 'input[name="note"]', "Gift"],
      ["category", "base", "#/insights/spending/personal?all=1", `${LEDGER}/transactions/93/category`, async (page) => {
        await page.locator("#ins-review .ins-row", { hasText: "0174" }).getByRole("button").click();
        await page.locator(".ins-dialog select").selectOption("Dining");
      }, "select", "Dining"],
    ]) {
      const fix = makeFixture({
        overlay,
        expectedFailPaths: [path_],
        stepQueue: [{ method: name === "edit" ? "PATCH" : "POST", path: path_, statusOverride: 503, bodyOverride: { error: "Try again" }, hold: "post" }],
      });
      const { context, page, assertClean } = await openApp(browser, fix, { hash });
      await open(page);
      const input = page.locator(`.ins-dialog ${field}`);
      // Enter submits, so the keyboard is still in the field when the save starts.
      if (field === "select") await page.locator('.ins-dialog button[type="submit"]').click();
      else await input.press("Enter");
      await until(page, () => fix.state.heldByTag.has("post"), 100);
      const usable = await page.evaluate(() => [...document.querySelectorAll(".ins-dialog :is(input, select, textarea, button)")].filter((el) => !el.matches(":disabled")).map((el) => el.name || el.textContent));
      assert.deepEqual(usable, [], `${name}: controls that still work while saving`);
      await page.keyboard.type("99");
      await page.keyboard.press("Tab");
      await page.keyboard.type("77");
      assert.ok(await page.evaluate(() => document.querySelector(".ins-dialog").contains(document.activeElement)), `${name}: focus stays in the dialog`);
      assert.equal(await input.inputValue(), value, `${name}: a later edit must not be accepted`);
      fix.releaseHeld("post");
      await page.locator(".ins-dialog [role='alert']").waitFor();
      assert.equal(await input.inputValue(), value, `${name}: the draft survives the failure`);
      assert.ok(await input.isEnabled(), `${name}: it can be edited again`);
      if (field !== "select") {
        assert.equal(await page.evaluate(() => document.activeElement?.name ?? document.activeElement?.outerHTML.slice(0, 120)), await input.getAttribute("name"), `${name}: focus returns to the field`);
        await input.fill("63.00");
        assert.equal(await input.inputValue(), "63.00");
      }
      await assertClean(`r3:locked-${name}`);
      await context.close();
    }

    // The follow-up read belongs to the save: the fields stay locked until it is answered.
    let holdRead = false;
    const fix = makeFixture({
      stepQueue: [{ method: "POST", path: `${WEALTH}/balances`, step: "a17-success/002", validateRequest: () => { holdRead = true; }, after: "a17" }],
      customInsightsHandler: async ({ pathname, waitIfHeld }) => {
        if (pathname === WEALTH && holdRead) {
          holdRead = false;
          await waitIfHeld("read");
        }
        return null;
      },
    });
    const { context, page, assertClean } = await openApp(browser, fix, { hash: "#/insights/wealth" });
    await page.getByRole("button", { name: /Update CPF/i }).first().click();
    await page.locator('.ins-dialog input[name="amount"]').fill("52000.00");
    await page.locator('.ins-dialog input[name="amount"]').press("Enter");
    await until(page, () => fix.state.heldByTag.has("read"), 100);
    await page.keyboard.type("63000");
    assert.equal(await page.locator('.ins-dialog input[name="amount"]').inputValue(), "52000.00");
    assert.ok(await page.locator('.ins-dialog input[name="amount"]').isDisabled());
    fix.releaseHeld("read");
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"));
    await waitText(page, "S$299,179.55");
    await assertClean("r3:locked-read");
    await context.close();
  }],

  ["r3-7 the newer of Today and Sources decides everywhere, in both orders", async (browser) => {
    const SOURCES = "/api/v1/insights/sources";
    const TODAY = "/api/v1/insights/today";
    const at = (body, seconds) => ({ ...body, as_of: body.as_of + seconds * 1000 });
    const clear = (path_) => fixtureBody(path_, "", { overlay: "clear" });
    const failed = (path_) => {
      const body = clear(path_);
      Object.assign(body.sources.find((s) => s.id === "aws"), { status: "error", last_failure_at: Date.parse("2026-12-28T01:02:00Z"), error: { kind: "auth", http_status: 401, message: "Unauthorized" } });
      if (path_ === TODAY) body.attention = [{ key: "source:aws", kind: "source", level: "crit", source: "aws", name: "AWS", reason: "error", from: "2026-12-28", to: "2026-12-28", view: "work" }];
      else Object.assign(body, { issues: [{ key: "source:aws", level: "crit", reason: "AWS fetch failed" }], to_check: 1, worst: "crit" });
      return body;
    };
    const pill = (page) => page.locator(".ins-sources-btn").innerText();
    const listed = (page) => page.locator("[data-attention-key]").evaluateAll((els) => els.map((el) => el.getAttribute("data-attention-key")));
    const inDialog = async (page) => {
      await page.locator(".ins-sources-btn").click();
      const keys = await page.locator(".ins-dialog [data-to-check]").evaluateAll((els) => els.map((el) => el.getAttribute("data-issue-key")));
      const text = await dialogText(page);
      await page.keyboard.press("Escape");
      return { keys, text };
    };
    const critical = async (page) => {
      await waitText(page, "AWS fetch failed");
      assert.ok(!(await page.locator("main").innerText()).includes("Nothing needs you"));
      assert.deepEqual(await listed(page), ["source:aws"]);
      assert.ok((await pill(page)).includes("1 to check"), await pill(page));
      const { keys, text } = await inDialog(page);
      assert.deepEqual(keys, ["source:aws"]);
      assert.ok(text.includes("401") && text.includes("1 item to check"), text);
    };
    const allClear = async (page) => {
      await waitText(page, "Nothing needs you");
      assert.deepEqual(await listed(page), []);
      assert.ok((await pill(page)).includes("Sources current"));
      assert.deepEqual((await inDialog(page)).keys, []);
    };
    const open = async (answers, hash) => {
      const fix = makeFixture({ overlay: "clear", customInsightsHandler: ({ pathname, rawQuery }) => answers[pathname] ?? (pathname === "/api/v1/insights/activity" ? { body: fixtureBody(pathname, rawQuery) } : null) });
      return { fix, ...(await openApp(browser, fix, { hash })) };
    };

    // Sources first and clear, then a newer Today with a failure.
    {
      const { context, page, assertClean } = await open({ [SOURCES]: { body: clear(SOURCES) }, [TODAY]: { body: at(failed(TODAY), 25) } }, "#/insights/activity");
      await page.waitForFunction(() => document.querySelector(".ins-sources-btn")?.innerText.includes("Sources current"));
      await page.evaluate(() => { location.hash = "#/insights"; });
      await critical(page);
      // The status stays known when the person moves on.
      await page.evaluate(() => { location.hash = "#/insights/activity"; });
      await waitText(page, "Contributions");
      assert.ok((await pill(page)).includes("1 to check"));
      await assertClean("r3:today-newer-second");
      await context.close();
    }
    // The newer Today first; the older, clear Sources arrives after it.
    {
      const { fix, context, page, assertClean } = await open({ [SOURCES]: { body: clear(SOURCES), hold: "sources" }, [TODAY]: { body: at(failed(TODAY), 25) } }, "#/insights");
      await waitText(page, "AWS fetch failed");
      assert.ok((await pill(page)).includes("Checking"));
      await until(page, () => fix.state.heldByTag.has("sources"), 0);
      fix.releaseHeld("sources");
      await page.waitForFunction(() => !document.querySelector(".ins-sources-btn").innerText.includes("Checking"));
      await critical(page);
      await assertClean("r3:today-newer-first");
      await context.close();
    }
    // A newer Sources with a failure over an older, clear Today, in both orders.
    for (const held of [SOURCES, TODAY]) {
      const answers = { [SOURCES]: { body: at(failed(SOURCES), 25) }, [TODAY]: { body: clear(TODAY) } };
      answers[held].hold = "late";
      const { fix, context, page, assertClean } = await open(answers, "#/insights");
      await until(page, () => fix.state.heldByTag.has("late"), 200);
      assert.ok(!(await page.locator("main").innerText()).includes("Nothing needs you"));
      fix.releaseHeld("late");
      await critical(page);
      await assertClean("r3:sources-newer");
      await context.close();
    }
    // A failure that is over: the newer answer clears it, whichever one that is.
    {
      const { context, page, assertClean } = await open({ [SOURCES]: { body: failed(SOURCES) }, [TODAY]: { body: at(clear(TODAY), 25) } }, "#/insights");
      await allClear(page);
      await assertClean("r3:today-clears");
      await context.close();
    }
    {
      const answers = { [SOURCES]: { body: at(clear(SOURCES), 25) }, [TODAY]: { body: failed(TODAY) } };
      const { context, page, assertClean } = await open(answers, "#/insights");
      await page.waitForFunction(() => document.querySelector(".ins-sources-btn")?.innerText.includes("Sources current"));
      await waitText(page, "the rest of Today is older");
      assert.deepEqual(await listed(page), []);
      assert.ok(!(await page.locator("main").innerText()).includes("Nothing needs you"), "§2.3: only an empty attention list allows the claim");
      await page.setViewportSize({ width: 390, height: 844 });
      const lines = await page.getByRole("button", { name: "Refresh Today" }).evaluate((el) => {
        const range = document.createRange();
        range.selectNodeContents(el);
        return new Set([...range.getClientRects()].map((box) => Math.round(box.top))).size;
      });
      assert.equal(lines, 1, "the button text stays on one line on a phone");
      await page.setViewportSize({ width: 1440, height: 900 });
      answers[TODAY] = { body: at(clear(TODAY), 30) };
      await page.getByRole("button", { name: "Refresh Today" }).click();
      await allClear(page);
      await assertClean("r3:sources-clears");
      await context.close();
    }
  }],

  ["r4-1a a review queue that Source status finds later shows on Today at once", async (browser) => {
    const { SOURCES, TODAY, NONE, TWO, FOUR, report, reads, open, shows, two, four, unknown, refreshSources } = reviewQueue(browser);
    // Refresh in Source status, with Today left as it is: filled, changed, unreadable, empty again.
    {
      const { answers, fix, context, page, assertClean } = await open(report(SOURCES, 0, NONE), report(TODAY, 0, NONE));
      await shows(page, "both clear", { claim: true });
      for (const [label, seconds, review, expected] of [
        ["newer queue of two", 25, TWO, two],
        ["newer queue of four", 50, FOUR, four],
        ["newer queue unreadable", 75, null, unknown],
      ]) {
        answers[SOURCES] = report(SOURCES, seconds, review);
        await refreshSources(page);
        await shows(page, label, expected);
      }
      assert.equal(reads(fix, TODAY), 1, "only the sources were read again");
      // Retry on Today reads both reports; now the queue is known and empty.
      answers[SOURCES] = report(SOURCES, 100, NONE);
      answers[TODAY] = report(TODAY, 100, NONE);
      await page.locator("main").getByRole("button", { name: "Retry" }).click();
      await shows(page, "known and empty after Retry", { claim: true });
      assert.equal(reads(fix, TODAY), 2);
      await assertClean("r4:manual-refresh");
      await context.close();
    }
  }],

  ["r4-1b the newer review queue decides on the first load, whichever report has it", async (browser) => {
    const { SOURCES, TODAY, NONE, TWO, FOUR, report, open, shows, two, unknown } = reviewQueue(browser);
    const wrong = [];
    // The first load, with either report the newer one.
    for (const [label, sources, today, expected] of [
      ["Sources newer, two", report(SOURCES, 25, TWO), report(TODAY, 0, NONE), two],
      ["Sources newer, unreadable", report(SOURCES, 25, null), report(TODAY, 0, NONE), unknown],
      ["Sources newer, unreadable, over an older item", report(SOURCES, 25, null), report(TODAY, 0, FOUR), unknown],
      ["Sources newer, other numbers", report(SOURCES, 25, TWO), report(TODAY, 0, FOUR), two],
      ["Today newer, two", report(SOURCES, 0, NONE), report(TODAY, 25, TWO), two],
      ["Today newer, unreadable", report(SOURCES, 0, FOUR), report(TODAY, 25, null), unknown],
      ["Today newer, empty", report(SOURCES, 0, FOUR), report(TODAY, 25, NONE), { claim: true }],
      ["Today newer, empty after a failure", report(SOURCES, 0, null), report(TODAY, 25, NONE), { claim: true }],
      ["same moment, one unreadable", report(SOURCES, 0, NONE), report(TODAY, 0, null), unknown],
    ]) {
      const { context, page, assertClean } = await open(sources, today);
      await shows(page, label, expected).catch((err) => wrong.push(`${label}: ${err.message}`));
      await assertClean(`r4:${label}`);
      await context.close();
    }
    assert.deepEqual(wrong, []);
  }],

  ["r4-1c a review item that is done disappears, and only a new Today says that nothing is left", async (browser) => {
    const { SOURCES, TODAY, NONE, FOUR, report, open, shows } = reviewQueue(browser);
    // A queue that is empty now: the old item goes, but only a new Today may say that nothing is left.
    for (const old of [FOUR, null]) {
      const { answers, context, page, assertClean } = await open(report(SOURCES, 25, NONE), report(TODAY, 0, old));
      await shows(page, "cleared by Sources", { older: true });
      answers[TODAY] = report(TODAY, 30, NONE);
      await page.getByRole("button", { name: "Refresh Today" }).click();
      await shows(page, "confirmed by Today", { claim: true });
      await assertClean("r4:cleared");
      await context.close();
    }
  }],

  ["r4-2 days an import did not verify stay unknown on Today", async (browser) => {
    // Pinned by hand from the two CSV files and CONTRACT.md 2.2, 2.3 and 8.5, not read from the fixtures.
    for (const [overlay, slug, file, expected] of [
      ["base", "browser-dirty-import", DIRTY_FILE, {
        spent: "S$2,122.15", later: "S$55.90 later", unknown: "2 days unknown", days: { 26: "S$192.85", 27: "Unknown", 28: "Unknown" }, source: "Imported through 26 Dec",
      }],
      ["no-csv", "browser-empty-clean", CLEAN_FILE, {
        spent: "S$473.25", later: "Partial bank coverage", unknown: "23 days unknown",
        days: { 23: "Unknown", 24: "S$19.90", 25: "S$204.60", 26: "S$192.85", 27: "S$23.00", 28: "S$32.90" }, source: "Partial · through 28 Dec",
      }],
      ["no-csv", "browser-empty-dirty", DIRTY_FILE, { spent: "S$473.25", later: "Partial bank coverage", unknown: null, days: {}, source: "Partial import" }],
    ]) {
      const fix = makeFixture({
        overlay,
        stepQueue: [
          { method: "POST", path: `${LEDGER}/imports/preview`, step: `${slug}/001` },
          { method: "POST", path: `${LEDGER}/imports`, step: `${slug}/002`, after: slug.replace(/^browser-|-import$/g, "") },
        ],
      });
      const { context, page, assertClean } = await openApp(browser, fix, { hash: "#/insights/spending/personal" });
      await page.waitForSelector("#ins-month-select");
      await openImport(page);
      await page.locator('.ins-dialog input[name="account"]').fill("dbs-savings");
      await page.locator('.ins-dialog input[type="file"]').setInputFiles(file);
      await page.locator('.ins-dialog button[type="submit"]:enabled').click();
      await page.locator(".ins-dialog").getByRole("button", { name: /Import \d+ new/ }).click();
      await page.waitForFunction(() => !document.querySelector(".ins-dialog"));
      await page.evaluate(() => { location.hash = "#/insights"; });
      const tile = page.locator(".ins-tile-card", { hasText: "Personal spend MTD" });
      await tile.waitFor();
      await settled(page);
      const text = await tile.innerText();
      assert.ok(text.includes(expected.spent), `${slug}: every stored row counts in the total: ${text}`);
      assert.ok(text.includes(expected.later), `${slug}: ${text}`);
      const chart = tile.locator('svg[aria-label^="Personal daily spending"]');
      if (expected.unknown === null) {
        assert.equal(await chart.count(), 0, `${slug}: with no verified day there is no daily chart`);
      } else {
        const label = await chart.getAttribute("aria-label");
        assert.ok(label.endsWith(`, ${expected.unknown}`), `${slug}: ${label}`);
        await tile.locator("summary").click();
        const shown = Object.fromEntries(
          await tile.locator("tbody tr").evaluateAll((rows) => rows.map((r) => [Number(/\d+/.exec(r.cells[0].innerText.replace(/^\D+/, ""))[0]), r.cells[1].innerText.trim()])),
        );
        assert.deepEqual(Object.fromEntries(Object.keys(expected.days).map((d) => [d, shown[d]])), expected.days, slug);
      }
      await page.locator(".ins-sources-btn").click();
      const row = await page.locator(".ins-dialog .ins-row", { hasText: "DBS CSV" }).innerText();
      assert.ok(row.includes(expected.source), `${slug}: ${row}`);
      await assertClean(`r4:${slug}`);
      await context.close();
    }
  }],

  ["r5-1 the month picker names the report on screen and reaches every month directly", async (browser) => {
    const reads = (fix) => fix.state.requests.filter((r) => r.pathname === PERSONAL).map((r) => new URLSearchParams(r.rawQuery).get("month"));
    // CONTRACT.md 2.3 and 8.9: only November has a period and December is current, so the server does not list October.
    const listed = { "2026-12": "December 2026", "2026-11": "November 2026" };
    const withOctober = { ...listed, "2026-10": "October 2026" };
    const shows = async (page, month, text, options) => {
      await waitText(page, text);
      await settled(page);
      const seen = await page.locator("#ins-month-select").evaluate((el) => ({
        value: el.value,
        label: el.selectedOptions[0]?.textContent,
        options: Object.fromEntries([...el.options].map((o) => [o.value, o.textContent])),
        spent: document.querySelector("main").innerText.includes("S$0.00"),
      }));
      assert.deepEqual(seen, { value: month, label: options[month], options, spent: month === "2026-11" }, month);
      assert.deepEqual(await page.locator("#ins-month-select option").evaluateAll((els) => els.map((o) => o.value)), Object.keys(options), "newest first");
    };
    {
      const fix = makeFixture({ overlay: "empty-month" });
      const { context, page, assertClean } = await openApp(browser, fix, { hash: "#/insights/spending/personal?month=2026-10" });
      await shows(page, "2026-10", "No transactions in October", withOctober);
      assert.ok((await page.locator("main").innerText()).includes("no spending total"));
      // One choice, one read, and the report that was chosen.
      await page.locator("#ins-month-select").selectOption("2026-12");
      await shows(page, "2026-12", "No transactions in December", listed);
      assert.ok((await page.evaluate(() => location.hash)).includes("month=2026-12"));
      assert.deepEqual(reads(fix), ["2026-10", "2026-12"]);
      await page.locator("#ins-month-select").selectOption("2026-11");
      await shows(page, "2026-11", "S$0.00", listed);
      await page.evaluate(() => { location.hash = "#/insights/spending/personal?month=2026-10"; });
      await shows(page, "2026-10", "No transactions in October", withOctober);
      // With the keyboard, as the review did it.
      await page.locator("#ins-month-select").focus();
      await page.keyboard.press("Home");
      await shows(page, "2026-12", "No transactions in December", listed);
      await page.goBack();
      await shows(page, "2026-10", "No transactions in October", withOctober);
      await assertClean("r5:month-picker");
      await context.close();
    }
    // A month whose report failed: the picker keeps naming the report shown, and choosing the month again reads it again.
    {
      let fail = true;
      const fix = makeFixture({
        overlay: "empty-month",
        expectedFailPaths: [PERSONAL],
        customInsightsHandler: ({ pathname, rawQuery }) => (fail && pathname === PERSONAL && rawQuery.includes("2026-12") ? { status: 503, body: { error: "unavailable" } } : null),
      });
      const { context, page, assertClean } = await openApp(browser, fix, { hash: "#/insights/spending/personal?month=2026-10" });
      await shows(page, "2026-10", "No transactions in October", withOctober);
      await page.locator("#ins-month-select").selectOption("2026-12");
      await shows(page, "2026-10", "Could not load December 2026 · showing October 2026", withOctober);
      fail = false;
      await page.locator("#ins-month-select").selectOption("2026-12");
      await shows(page, "2026-12", "No transactions in December", listed);
      assert.deepEqual(reads(fix), ["2026-10", "2026-12", "2026-12"]);
      await assertClean("r5:month-failed");
      await context.close();
    }
  }],

  ["r6-8 Keep and Back after a month that failed leave no warning about the month on screen", async (browser) => {
    let fail = "2026-12";
    const fix = makeFixture({
      expectedFailPaths: [PERSONAL],
      customInsightsHandler: ({ pathname, rawQuery }) => (fail && pathname === PERSONAL && rawQuery.includes(fail) ? { status: 503, body: { error: "unavailable" } } : null),
    });
    const { context, page, assertClean } = await openApp(browser, fix, { hash: "#/insights/spending/personal?month=2026-11" });
    const reads = () => fix.state.requests.filter((r) => r.pathname === PERSONAL).length;
    const alert = page.locator('main [role="alert"]');
    await page.waitForSelector("#ins-month-select");
    await settled(page);
    let count = reads();
    for (const leave of [() => page.getByRole("button", { name: "Keep November 2026" }).click(), () => page.goBack()]) {
      await page.locator("#ins-month-select").selectOption("2026-12");
      await waitText(page, "Could not load December 2026 · showing November 2026");
      await leave();
      await page.waitForFunction(() => location.hash.includes("month=2026-11"));
      await settled(page);
      assert.equal(await alert.count(), 0, "nothing about November failed");
      assert.equal(reads(), ++count, "only December was read");
    }
    // A refresh of November itself that fails still says so.
    fail = "2026-11";
    await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
    await waitText(page, "Refresh failed · showing data from");
    fail = null;
    await alert.getByRole("button", { name: "Retry" }).click();
    await alert.waitFor({ state: "detached" });
    await assertClean("r6:month-keep");
    await context.close();
  }],

  ["r5-2 the review badge counts one transaction in the singular", async (browser) => {
    const { SOURCES, TODAY, TWO, report, open } = reviewQueue(browser);
    const ONE = { total: 1, uncategorised: 1, duplicates: 0, first_month: "2026-12" };
    for (const [queue, label] of [[ONE, "1 transaction to review"], [TWO, "2 transactions to review"]]) {
      const { context, page, assertClean } = await open(report(SOURCES, 0, queue), report(TODAY, 0, queue));
      await waitText(page, label);
      const badge = page.locator('.ins-count[aria-label$=" to review"]');
      await badge.waitFor();
      assert.deepEqual([await badge.getAttribute("aria-label"), await badge.innerText()], [label, String(queue.total)]);
      await assertClean(`r5:${label}`);
      await context.close();
    }
  }],

  ["r6-1 every day outside the verified periods is named as a gap", async (browser) => {
    // CONTRACT.md 2.3: coverage.ranges are the verified days; through ends the verified prefix from day 1.
    // Today is 28 Dec: a past month is judged to its end, the current one to today, and no future day is a gap.
    const cases = [
      ["2026-12", [["01", "10"], ["13", "18"], ["21", "26"]], "10", "Bank data covered through 10 Dec · gaps (11–12 Dec, 19–20 Dec, 27–28 Dec) · last covered day 26 Dec"],
      ["2026-11", [["01", "10"], ["12", "20"]], "10", "Bank data covered through 10 Nov · gaps (11 Nov, 21–30 Nov) · last covered day 20 Nov"],
      // After the only verified period.
      ["2026-12", [["01", "26"]], "26", "Bank data covered through 26 Dec · gaps (27–28 Dec)"],
      // Nothing is missing.
      ["2026-12", [["01", "28"]], "28", "Bank data covered through 28 Dec"],
      ["2026-11", [["01", "30"]], "30", "Bank data covered through 30 Nov"],
    ];
    await coverageLines(browser, cases);
  }],

  ["r7-1 a first verified period that starts after day 1 leaves a gap before it", async (browser) => {
    await coverageLines(browser, [
      ["2026-12", [["05", "08"], ["10", "12"]], null, "Partial bank coverage: 5–8 Dec, 10–12 Dec · gaps (1–4 Dec, 9 Dec, 13–28 Dec)"],
      ["2026-11", [["05", "08"], ["10", "12"]], null, "Partial bank coverage: 5–8 Nov, 10–12 Nov · gaps (1–4 Nov, 9 Nov, 13–30 Nov)"],
      ["2026-12", [["24", "28"]], null, "Partial bank coverage: 24–28 Dec · gaps (1–23 Dec)"],
    ]);
  }],

  ["r6-2 a whole past month is compared with the whole month before it, however long", async (browser) => {
    // CONTRACT.md 2.3: "A past month that is covered to its end compares whole month against whole month."
    const show = async (month, compared, note, markers) => {
      const body = fixtureBody(PERSONAL, "month=2026-12");
      body.month = month;
      body.summary.compared = compared;
      const last = `${month}-${String(new Date(Date.UTC(Number(month.slice(0, 4)), Number(month.slice(5)), 0)).getUTCDate())}`;
      const to = month === "2026-12" ? "2026-12-26" : last;
      body.coverage = { ranges: [{ from: `${month}-01`, to }], through: to, last_row: to, accounts: [{ account: "dbs-savings", through: to, rows_only: false }] };
      const fix = makeFixture({ customInsightsHandler: ({ pathname }) => (pathname === PERSONAL ? { body } : null) });
      const { context, page, assertClean } = await openApp(browser, fix, { hash: `#/insights/spending/personal?month=${month}` });
      await waitText(page, "Bank data covered");
      const main = await page.locator("main").innerText();
      const card = await page.locator(".ins-personal-kpis .ins-metric", { hasText: "Change vs" }).locator("p").innerText();
      assert.ok(card.replace(/\s+/g, " ").startsWith(note), `${month}: ${card}`);
      assert.ok(main.includes(markers), `${month}: ${/Markers show[^\n]*/.exec(main)?.[0]}`);
      await assertClean("r6:whole-month");
      await context.close();
    };
    await show("2026-11", { days: 30, current: "841.81", previous: "540.61", previous_month: "2026-10" }, "November vs October", "Markers show full Oct.");
    await show("2026-03", { days: 31, current: "841.81", previous: "540.61", previous_month: "2026-02" }, "March vs February", "Markers show full Feb.");
    await show("2026-12", { days: 26, current: "841.81", previous: "540.61", previous_month: "2026-11" }, "1–26 Dec vs 1–26 Nov", "Markers show 1–26 Nov.");
  }],

  ["r6-3 a suggested subscription gives its amount to the latest charge only", async (browser) => {
    const body = fixtureBody(PERSONAL, "month=2026-12");
    body.subscriptions.candidate = { merchant: "SP Utilities", merchant_key: "SP UTILITIES", amount: "93.20", charges: ["2026-10-20", "2026-11-20", "2026-12-22"] };
    const fix = makeFixture({ customInsightsHandler: ({ pathname }) => (pathname === PERSONAL ? { body } : null) });
    const { context, page, assertClean } = await openPersonal(browser, fix);
    const box = page.locator(".ins-box", { hasText: "recurring?" });
    assert.ok((await box.innerText()).startsWith("Is SP Utilities recurring?"));
    const note = async () => (await box.locator("p").first().innerText()).replace(/\s+/g, " ");
    assert.equal(await note(), "Latest charge S$93.20 on 22 Dec. Similar charges on 20 Oct and 20 Nov. Each of the three is within 10% of their median amount.");
    await page.locator(".ins-privacy-btn").click();
    assert.ok(!(await note()).includes("93.20"));
    await assertClean("r6:candidate");
    await context.close();
  }],

  ["r6-4 a device that has not reported is unknown, never online, current or healthy", async (browser) => {
    const OVERLAY = { overlay: "clear" };
    const open = async (unknownIds, room, width = 1440) => {
      const devices = makeBaseDevices();
      for (const d of devices) if (unknownIds.includes(d.id)) d.availability = "unknown";
      const catalog = makeBaseCatalog();
      if (room) for (const p of catalog.placements) if (room.includes(p.device_id)) Object.assign(p, { site_id: 10, room_id: 20 });
      const fix = makeFixture({ ...OVERLAY, devices, catalog });
      const app = await openApp(browser, fix, { hash: "#/insights", width });
      await waitText(app.page, "Browse locations");
      await settled(app.page);
      return app;
    };
    const total = makeBaseDevices().length;
    {
      // As in the live check: two silent devices in one room.
      const { context, page, assertClean } = await open([1, 2], [1, 2]);
      const text = await machines(page).innerText();
      assert.ok(text.includes(`${total - 2} online · 2 unknown`), text);
      assert.ok(!text.includes("all current"), text);
      const row = machines(page).locator(".ins-row", { hasText: "Workstation" });
      const pills = await row.locator(".ins-inline .ins-status, .ins-machine-heading .ins-inline > *").allInnerTexts();
      assert.ok(pills.some((p) => p.includes("Unknown")) && !pills.some((p) => p.includes("Online")), pills.join(" | "));
      assert.ok(!(await row.innerText()).includes("CPU"), "a stored reading is not a current one");
      const main = await page.locator("main").innerText();
      assert.ok(!main.includes("Nothing needs you") && !/are healthy/.test(main), "no all-clear while a device is unknown");
      assert.ok(main.includes("2 devices have not reported yet"), main.slice(0, 600));
      // CONTRACT.md 5.2: an unknown device is not one of the counted issues.
      assert.ok((await page.locator(".ins-sources-btn").innerText()).includes("Sources current"));
      await sourceStatus(page, "All sources are current. 2 devices are unknown.", ["Workstation", "Home server"]);
      await assertClean("r6:unknown-room");
      await context.close();
    }
    {
      // One of two in the room is silent: the pill names it, the other does not hide it.
      const { context, page } = await open([2], [1, 2]);
      const row = await machines(page).locator(".ins-row", { hasText: "Workstation" }).innerText();
      assert.ok(row.includes("Home server · Unknown") && !row.includes("Online"), row);
      assert.ok(row.includes("18% CPU"), "the reporting device keeps its reading");
      await context.close();
    }
    {
      const { context, page } = await open(makeBaseDevices().map((d) => d.id), null);
      const text = await machines(page).innerText();
      assert.ok(text.includes(`0 online · ${total} unknown`) && !text.includes("Online"), text);
      await context.close();
    }
    {
      // The phone drawer lists the same devices.
      const { context, page } = await open([1], null, 390);
      await page.getByRole("button", { name: "Monitoring" }).click();
      const row = page.locator(".ins-drawer-list a", { hasText: "Workstation" });
      await row.waitFor();
      assert.ok((await row.innerText()).includes("Unknown"), await row.innerText());
      await page.keyboard.press("Escape");
      await page.waitForFunction(() => !document.querySelector(".ins-dialog"));
      await sourceStatus(page, "All sources are current. 1 device is unknown.", ["Workstation"]);
      await context.close();
    }
    {
      const { context, page } = await open([], null);
      const main = await page.locator("main").innerText();
      assert.ok(main.includes(`${total} online · all current`) && main.includes("Nothing needs you"));
      await sourceStatus(page, "All sources and devices are current.", []);
      await context.close();
    }
  }],

  ["r7-2 a warning about stale data does not hide that the device is unknown", async (browser) => {
    for (const width of [390, 1440]) {
      // A warning about stale data does not take the place of Unknown.
      const devices = makeBaseDevices({ staleClimate: true });
      devices[2].availability = "unknown";
      const fix = makeFixture({ overlay: "clear", devices });
      const { context, page, assertClean } = await openApp(browser, fix, { hash: "#/insights", width });
      await waitText(page, "Browse locations");
      await settled(page);
      if (width === 390) {
        await page.getByRole("button", { name: "Monitoring" }).click();
        const entry = page.locator(".ins-drawer-list a", { hasText: "Living room sensor" });
        assert.ok((await entry.innerText()).includes("Unknown · Attention"), await entry.innerText());
        await assertNoOverflow(page, "drawer with an unknown device");
        await page.keyboard.press("Escape");
        await page.waitForFunction(() => !document.querySelector(".ins-dialog"));
      }
      const heading = await machines(page).innerText();
      assert.ok(heading.includes(`${devices.length - 1} online · 1 unknown · 1 issue`), heading);
      const said = [
        ["Machines", await machines(page).locator(".ins-row", { hasText: "Living room sensor" }).innerText()],
        ["Needs attention", await page.locator('[data-attention-key="device:3"]').innerText()],
      ];
      for (const [where, text] of said) assert.ok(text.includes("Unknown") && /stale/i.test(text), `${where}: ${text}`);
      await sourceStatus(page, "1 item to check. 1 device is unknown.", ["Living room sensor"]);
      await assertClean(`r7:unknown-stale-${width}`);
      await context.close();
    }
  }],

  ["r6-5 Update a balance opens in the amount field", async (browser) => {
    const fix = makeFixture();
    const { context, page, assertClean } = await openApp(browser, fix, { hash: "#/insights/wealth" });
    const opener = page.getByRole("button", { name: "Update a balance" }).first();
    for (const round of ["first", "second"]) {
      await opener.focus();
      await page.keyboard.press("Enter");
      await page.locator(".ins-dialog").waitFor();
      await page.waitForTimeout(100);
      assert.equal(await page.evaluate(() => document.activeElement?.getAttribute("name")), "amount", `${round} opening`);
      await page.keyboard.type("12.5");
      assert.equal(await page.locator('.ins-dialog input[name="amount"]').inputValue(), "12.5");
      await page.keyboard.press("Escape");
      await page.waitForFunction(() => !document.querySelector(".ins-dialog"));
      assert.equal(await opener.evaluate((el) => el === document.activeElement), true, "Escape returns to the opener");
    }
    await assertClean("r6:balance-focus");
    await context.close();
  }],

  ["r6-6 the keyboard stays on the Work and Personal switch", async (browser) => {
    const fix = makeFixture();
    const { context, page, assertClean } = await openApp(browser, fix, { hash: "#/insights/spending/work" });
    const focused = () => page.evaluate(() => `${document.activeElement?.tagName} ${document.activeElement?.textContent?.trim().slice(0, 20)} ${document.activeElement?.getAttribute?.("aria-current")}`);
    const link = (name) => page.locator(".ins-seg").getByRole("link", { name, exact: true });
    await waitText(page, "Provider budgets");
    for (const [name, text] of [["Personal", "Bank data covered"], ["Work", "Provider budgets"], ["Personal", "Bank data covered"]]) {
      await link(name).focus();
      await page.keyboard.press("Enter");
      await waitText(page, text);
      await settled(page);
      assert.equal(await focused(), `A ${name} page`);
    }
    // Leaving for another page and coming back by the rail does not pull the focus into the switch.
    await page.evaluate(() => { location.hash = "#/insights/wealth"; });
    await waitText(page, "Allocation");
    const rail = page.locator("nav.rail").getByRole("link", { name: /^Spending/ });
    await rail.focus();
    await page.keyboard.press("Enter");
    await waitText(page, "Bank data covered");
    await settled(page);
    assert.equal(await rail.evaluate((el) => el === document.activeElement), true);
    await assertClean("r6:switch-focus");
    await context.close();
  }],

  ["r6-6 saving a category moves the keyboard to the review list whenever the next frame is drawn", async (browser) => {
    for (const frame of ["early", "normal", "late"]) {
      const fix = makeFixture({
        stepQueue: [{ method: "POST", path: `${LEDGER}/transactions/93/category`, step: "browser-no-rule/001", after: "no-rule" }],
      });
      const { context, page, assertClean } = await openPersonal(browser, fix);
      const before = await page.locator("#ins-review .ins-row").count();
      assert.ok(before > 2, "other rows must stay in the queue");
      await page.locator("#ins-review .ins-row", { hasText: "0174" }).getByRole("button").click();
      await page.locator(".ins-dialog select").selectOption("Dining");
      // The browser may draw its next frame before or after React has closed the dialog.
      await page.evaluate((when) => {
        if (when === "early") window.requestAnimationFrame = (cb) => { cb(performance.now()); return 0; };
        if (when === "late") window.requestAnimationFrame = (cb) => window.setTimeout(() => cb(performance.now()), 250);
      }, frame);
      await page.locator('.ins-dialog button[type="submit"]').click();
      await page.waitForFunction(() => !document.querySelector(".ins-dialog"));
      await page.waitForTimeout(400);
      assert.equal(await page.locator("#ins-review .ins-row").count(), before - 1);
      assert.equal(await page.evaluate(() => document.activeElement?.id || document.activeElement?.tagName), "ins-review", `${frame} frame`);
      await assertClean(`r6:category-focus-${frame}`);
      await context.close();
    }
  }],

  ["r6-7 an outage shows an error with Retry on every page and never passes old figures off as current", async (browser) => {
    const PAGES = [
      ["", "Today", "Personal spend MTD"],
      ["/activity", "Activity", "Contributions"],
      ["/spending/work", "Spending", "Provider budgets"],
      ["/spending/personal", "Spending", "Bank data covered"],
      ["/wealth", "Wealth", "Allocation"],
    ];
    const ALL = ["sources", "today", "activity", "spending/work", "spending/personal", "wealth"].map((p) => `/api/v1/insights/${p}`);
    const railed = async (page, label) =>
      assert.deepEqual(
        (await page.locator("nav.rail a[href^='#/insights'] span:first-of-type").allInnerTexts()).map((t) => t.trim()),
        ["Today", "Activity", "Spending", "Wealth"],
        `${label}: the navigation stays`,
      );
    for (const answer of [{ status: 503, body: { error: "The database cannot be reached.", code: "unavailable" } }, { abort: true }]) {
      for (const [route, title, loadedText] of PAGES) {
        const label = `${answer.abort ? "network" : "503"} ${route || "/"}`;
        let down = true;
        const fix = makeFixture({ expectedFailPaths: ALL, customInsightsHandler: () => (down ? answer : null) });
        const { context, page, assertClean } = await openApp(browser, fix, { hash: `#/insights${route}` });
        const retry = page.locator("main").getByRole("button", { name: "Retry" });
        await retry.first().waitFor();
        await railed(page, label);
        const first = await page.locator("main").innerText();
        assert.ok(first.includes(title) && /unavailable/i.test(first), `${label}: ${first}`);
        assert.ok(!/S\$|US\$/.test(first), `${label}: no figure`);
        down = false;
        await retry.first().click();
        await waitText(page, loadedText);
        // The page is loaded; the next refresh fails.
        await page.locator(".ins-sources-btn").click();
        await page.locator(".ins-dialog").getByRole("button", { name: /^(Refresh|Retry)$/ }).first().click();
        await page.keyboard.press("Escape");
        await page.waitForFunction(() => document.querySelector(".ins-sources-btn").innerText.includes("to check") && !document.querySelector(".ins-sources-btn").innerText.includes("failed"));
        down = true;
        await refreshNow(page);
        await page.waitForFunction(() => /(?:showing|as of)[^\n]*09:12/i.test([...document.querySelectorAll('main [role="alert"]')].map((e) => e.innerText).join("\n")));
        await page.waitForFunction(() => /refresh failed/i.test(document.querySelector(".ins-sources-btn").innerText));
        await railed(page, label);
        down = false;
        for (let i = 0; i < 3 && (await retry.count()); i++) {
          await retry.first().click();
          await page.waitForTimeout(200);
        }
        assert.equal(await retry.count(), 0, `${label}: Retry clears the error`);
        await assertClean(`r6:outage ${label}`);
        await context.close();
      }
    }
  }],

  ["r6-7 opening the app during an outage offers a Retry that brings the pages back", async (browser) => {
    const MODULES = "/api/v1/modules";
    const asked = (fix) => fix.state.requests.filter((r) => r.pathname === MODULES).length;
    for (const [hash, width] of [["#/insights/wealth", 1440], ["", 1440], ["#/insights/spending/personal", 390]]) {
      const fix = makeFixture({ moduleMode: "503", expectedFailPaths: [MODULES] });
      const { context, page, assertClean } = await openApp(browser, fix, { hash, width });
      const retry = page.getByRole("button", { name: "Retry" });
      await retry.first().waitFor();
      const text = await page.locator("body").innerText();
      assert.ok(text.includes("could not be loaded"), text);
      assert.ok(!/Insights|Money & work|Wealth|Spending|Hide amounts/i.test(text), "the public shell names nothing private");
      // Device pages stay in reach, and no request repeats by itself.
      await page.evaluate(() => { location.hash = "#/"; });
      await page.locator("header.page-title h1", { hasText: "Overview" }).waitFor();
      await page.waitForTimeout(300);
      assert.equal(asked(fix), 1);
      await page.evaluate((h) => { location.hash = h; }, hash || "#/insights");
      // Still down: the button answers and stays.
      await retry.first().click();
      await until(page, () => asked(fix) === 2);
      await retry.first().waitFor();
      fix.state.moduleMode = "owner";
      await retry.first().click();
      await page.waitForSelector(".ins-page h1");
      assert.equal(await page.locator("nav.rail a[href^='#/insights']").count(), 4);
      assert.equal(asked(fix), 3);
      // A 404 afterwards still means that the pages are switched off.
      fix.state.gone = true;
      fix.state.expectedFailPaths.add("/api/v1/insights/sources");
      for (const p of ["today", "wealth", "spending/personal"]) fix.state.expectedFailPaths.add(`/api/v1/insights/${p}`);
      await refreshNow(page);
      await page.waitForFunction(() => !document.querySelector(".ins-page"));
      assert.equal(await retry.count(), 0, "switched off shows no Retry");
      await assertClean("r6:outage-start");
      await context.close();
    }
  }],

  // Every way in which loading can fail at start-up, other than the gateway's own prompt 503 (r6-7).
  ...[
    ["a network error", { moduleMode: "abort" }],
    ["no answer", { moduleMode: "hang" }, 8],
    ["the 503 of a database that hangs", { moduleMode: "503-slow" }],
    ["a 500", { moduleMode: "500" }],
    ["a 502 of a proxy", { moduleMode: "502" }],
    ["a 503 of a proxy", { moduleMode: "503-proxy" }],
    ["a page of a proxy with status 200", { moduleMode: "html-200" }],
    ["an empty object with status 200", { moduleMode: "empty-obj" }],
    ["a network error for the module file", { jsStatus: "abort" }],
    ["a 503 for the module file", { jsStatus: 503 }],
    ["no answer for the module file", { jsStatus: "hang" }, 10],
    ["a network error for the style sheet", { cssStatus: "abort" }],
    ["a 503 for the style sheet", { cssStatus: 503 }],
  ].map(([label, failure, wait]) => [`r7-3 start-up: ${label} ends in a neutral message and a Retry that works`, async (browser) => {
    for (const [hash, width] of [["#/insights/wealth", 1440], ["#/", 390], ["#/", 1440]]) {
      const fix = makeFixture({ ...failure, expectedFailPaths: START_PATHS });
      const { context, page, assertClean } = await openApp(browser, fix, { hash, width });
      const retry = page.getByRole("button", { name: "Retry" });
      await until(page, () => fix.state.requests.some((r) => r.pathname === (failure.moduleMode ? START_PATHS[0] : START_PATHS[1])));
      if (wait) await page.clock.fastForward(wait * 1000 + 100);
      await retry.waitFor();
      const text = await page.locator("body").innerText();
      assert.ok(text.includes("could not be loaded"), text);
      assert.ok(!PRIVATE_WORDS.test(text), `the public shell names nothing private: ${text}`);
      assert.equal(await page.locator("[href*='insights'], [class*='ins-']").count(), 0, "no private link or element");
      if (hash === "#/") {
        assert.equal(await page.locator("header.page-title h1").innerText(), "Overview");
        // The notice takes room of its own: in view at the top, and never over a chart or a control.
        const [notice, main] = await page.evaluate(() => [".workspace > .notice", "main"].map((s) => {
          const { top, bottom } = document.querySelector(s).getBoundingClientRect();
          return { top, bottom };
        }));
        assert.ok(notice.top >= 0 && notice.bottom <= main.top, `the notice covers the page: ${JSON.stringify([notice, main])}`);
        assert.ok(notice.bottom - notice.top <= 48, `the notice is one low line: ${JSON.stringify(notice)}`);
      }
      await assertNoOverflow(page, `r7-3 ${label} ${width}`);
      await shot(page, `start-${width}-${hash === "#/" ? "overview" : "page"}`);
      await page.evaluate(() => { window.__samePage = true; });
      startWorks(fix);
      await retry.click();
      if (hash === "#/") {
        await page.locator("a[href^='#/insights']").first().waitFor({ state: "attached" });
        assert.equal(await page.locator("header.page-title h1").innerText(), "Overview", "Overview stays where it is");
      } else {
        await page.locator(".ins-page h1", { hasText: "Wealth" }).waitFor();
      }
      assert.equal(await page.getByText("could not be loaded").count(), 0);
      assert.equal(await page.evaluate(() => window.__samePage), true, "without a reload");
      await assertClean(`r7:start ${label}`);
      await context.close();
    }
  }]),

  ...[
    ["a network error", { moduleMode: "abort" }],
    ["a timeout", { moduleMode: "hang" }, 8],
    ["a 502", { moduleMode: "502" }],
    ["a failing module file", { moduleMode: "owner", jsStatus: "abort" }],
  ].map(([label, failure, wait]) => [`r7-4 the start-up Retry survives ${label} and works again`, async (browser) => {
    const fix = makeFixture({ moduleMode: "503", expectedFailPaths: START_PATHS });
    const { context, page, assertClean } = await openApp(browser, fix, { hash: "#/insights/wealth" });
    const asked = () => fix.state.requests.filter((r) => r.pathname === START_PATHS[0]).length;
    const heading = page.getByRole("heading", { name: "This page could not be loaded" });
    const retry = page.getByRole("button", { name: /^Retry/ });
    await heading.waitFor();
    Object.assign(fix.state, failure);
    await retry.focus();
    for (const attempt of [2, 3]) {
      await page.keyboard.press("Enter");
      await until(page, () => asked() === attempt);
      if (wait) {
        await page.getByRole("button", { name: "Retrying…", exact: true }).waitFor();
        await page.clock.fastForward(wait * 1000 + 100);
      }
      await page.waitForTimeout(250);
      assert.equal(await heading.count(), 1, `the message stays after failed Retry ${attempt - 1}`);
      await page.getByRole("button", { name: "Retry", exact: true }).waitFor();
      assert.equal(await retry.evaluate((el) => document.activeElement === el), true, "Retry keeps the focus");
      assert.equal(await page.evaluate(() => location.hash), "#/insights/wealth");
    }
    startWorks(fix);
    await page.keyboard.press("Enter");
    await page.locator(".ins-page h1", { hasText: "Wealth" }).waitFor();
    assert.equal(await retry.count(), 0);
    await assertClean(`r7:retry ${label}`);
    await context.close();
  }]),

  ...[
    ["at the next attempt", async (page) => page.clock.fastForward(15_100)],
    ["when the tab is shown again", async (page) => page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")))],
  ].map(([label, next]) => [`r7-5 an app started during an outage recovers by itself ${label}`, async (browser) => {
    for (const hash of ["#/", "#/insights/wealth"]) {
      const fix = makeFixture({ moduleMode: "503", expectedFailPaths: START_PATHS });
      const { context, page, assertClean } = await openApp(browser, fix, { hash });
      const asked = () => fix.state.requests.filter((r) => r.pathname === START_PATHS[0]).length;
      await until(page, () => asked() === 1);
      await page.locator("nav.rail a").first().waitFor();
      await page.waitForTimeout(200);
      await page.evaluate(() => { window.__samePage = true; });
      // An attempt nobody asked for is quiet: same message, same button.
      fix.state.moduleMode = "hang";
      await next(page);
      await until(page, () => asked() === 2);
      await page.waitForTimeout(100);
      assert.equal(await page.getByRole("button", { name: "Retry", exact: true }).count(), 1);
      await page.clock.fastForward(8_100);
      await page.waitForTimeout(100);
      // Back again, with the keyboard focus on a link of the shell: it stays there.
      startWorks(fix);
      const link = page.locator("nav.rail a[href='#/devices']");
      await link.focus();
      // The wait begins when the page has drawn the failure, so the clock moves on in steps, up to the next request.
      const back = page.locator("nav.rail a[href^='#/insights/wealth']");
      for (let i = 0; i < 10 && asked() === 2; i++) {
        await page.clock.fastForward(10_100);
        await page.waitForTimeout(200);
      }
      await back.waitFor();
      if (hash !== "#/") await page.locator(".ins-page h1", { hasText: "Wealth" }).waitFor();
      assert.equal(await page.getByRole("button", { name: "Retry" }).count(), 0);
      assert.equal(await link.evaluate((el) => document.activeElement === el), true, "the focus is not taken away");
      assert.equal(await page.evaluate(() => window.__samePage), true, "without a reload");
      // Loaded: nothing asks any more.
      const before = asked();
      await page.clock.fastForward(120_000);
      await page.waitForTimeout(100);
      assert.equal(asked(), before);
      await assertClean(`r7:recovery ${label}`);
      await context.close();
    }
  }]),

  ["r7-5 without a hash a failed start shows Overview, also while the next attempt is on its way", async (browser) => {
    const fix = makeFixture({ moduleMode: "abort", expectedFailPaths: START_PATHS });
    const { context, page, assertClean } = await openApp(browser, fix, { hash: "" });
    const asked = () => fix.state.requests.filter((r) => r.pathname === START_PATHS[0]).length;
    const overview = async (when) => {
      assert.equal(await page.locator("header.page-title h1", { hasText: "Overview" }).count(), 1, `${when}: Overview`);
      assert.ok((await page.locator(".tile").count()) > 0, `${when}: device tiles`);
      assert.equal(await page.getByText("Part of this app could not be loaded.").count(), 1, `${when}: notice`);
    };
    await page.getByRole("button", { name: "Retry" }).waitFor();
    await page.waitForTimeout(200);
    await overview("after the first failure");
    fix.state.moduleMode = "hang";
    await page.getByRole("button", { name: "Retry" }).click();
    await until(page, () => asked() === 2);
    await overview("while retrying");
    await page.clock.fastForward(8_100);
    await page.getByRole("button", { name: "Retry", exact: true }).waitFor();
    await overview("after the second failure");
    startWorks(fix);
    await page.getByRole("button", { name: "Retry" }).click();
    await page.locator(".ins-page h1", { hasText: "Today" }).waitFor();
    await assertClean("r7:no-hash");
    await context.close();
  }],

  ["r7-5 an automatic recovery leaves the first page in place, and only a fresh start opens Today", async (browser) => {
    const fix = makeFixture({ moduleMode: "503", expectedFailPaths: START_PATHS });
    const { context, page, assertClean } = await openApp(browser, fix, { hash: "", height: 500 });
    await page.getByRole("button", { name: "Retry" }).waitFor();
    await page.locator(".tile").first().waitFor();
    const link = page.locator("nav.rail a[href='#/devices']");
    await link.focus();
    await page.evaluate(() => { window.__tile = document.querySelector(".tile"); window.scrollTo(0, 200); });
    const tileTop = () => page.evaluate(() => Math.round(window.__tile.getBoundingClientRect().top));
    const [top, scrolled] = [await tileTop(), await page.evaluate(() => window.scrollY)];
    assert.ok(scrolled > 0, "the page is scrolled");
    startWorks(fix);
    await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
    await page.locator("nav.rail a[href='#/insights']").waitFor();
    await page.waitForTimeout(300);
    assert.equal(await page.locator("header.page-title h1").innerText(), "Overview");
    assert.deepEqual(
      await page.evaluate(() => [location.hash, window.__tile.isConnected, document.querySelectorAll(".ins-page").length]),
      ["", true, 0],
      "the same page, not a new one",
    );
    assert.equal(await link.evaluate((el) => document.activeElement === el), true, "the focus is not taken away");
    // The line of the message above the page goes away; nothing else may move what is being read.
    const moved = (await tileTop()) - top;
    assert.ok(Math.abs(moved) <= 60, `the page moved by ${moved} px`);
    assert.equal(await page.getByText("could not be loaded").count(), 0);
    // The new pages are one click away, and the next start without an address opens Today.
    await page.locator("nav.rail a[href='#/insights']").click();
    await page.locator(".ins-page h1", { hasText: "Today" }).waitFor();
    await assertClean("r7:recovery stays");
    await context.close();
    const fresh = makeFixture({});
    const second = await openApp(browser, fresh, { hash: "" });
    await second.page.locator(".ins-page h1", { hasText: "Today" }).waitFor();
    await second.context.close();
  }],

  ["r7-5 a shell without the module asks once and says nothing", async (browser) => {
    const fix = makeFixture({ moduleMode: "404", expectedFailPaths: START_PATHS });
    const { context, page, assertClean } = await openApp(browser, fix, { hash: "#/" });
    await page.locator("header.page-title h1", { hasText: "Overview" }).waitFor();
    await page.clock.fastForward(120_000);
    await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
    await page.waitForTimeout(200);
    assert.equal(fix.state.requests.filter((r) => r.pathname === START_PATHS[0]).length, 1);
    assert.equal(await page.getByText("could not be loaded").count(), 0);
    await assertClean("r7:switched-off");
    await context.close();
  }],

  ["r7-6 after a successful start-up Retry the keyboard goes on in the page", async (browser) => {
    for (const hash of ["#/insights/wealth", "#/insights/spending/personal", ""]) {
      const fix = makeFixture({ moduleMode: "503", expectedFailPaths: START_PATHS });
      const { context, page, assertClean } = await openApp(browser, fix, { hash });
      const retry = page.getByRole("button", { name: "Retry" });
      await retry.waitFor();
      startWorks(fix);
      await retry.focus();
      await page.keyboard.press("Enter");
      await page.waitForSelector(".ins-page h1");
      await settled(page);
      assert.equal(await page.evaluate(() => document.activeElement?.tagName), "MAIN", `${hash}: focus on the main part`);
      await page.keyboard.press("Tab");
      assert.equal(await page.evaluate(() => Boolean(document.activeElement?.closest("main .ins-page"))), true, `${hash}: Tab enters the page`);
      await assertClean("r7:start-focus");
      await context.close();
    }
  }],

  ["r7-7 Retry stays on one line in Needs attention", async (browser) => {
    for (const width of [390, 768, 1024, 1440]) {
      const fix = makeFixture({});
      const { context, page } = await openApp(browser, fix, { hash: "#/insights", width });
      await page.waitForSelector(".ins-page h1");
      await settled(page);
      fix.state.customInsightsHandler = ({ pathname }) =>
        pathname.endsWith("/sources") ? { status: 503, body: { error: "The database cannot be reached.", code: "unavailable" } } : null;
      fix.state.expectedFailPaths.add("/api/v1/insights/sources");
      await refreshNow(page);
      const notice = page.locator(".ins-warn", { hasText: "Could not refresh source status" }).first();
      await notice.waitFor();
      const lines = await notice.getByRole("button", { name: "Retry" }).evaluate((el) => {
        const range = document.createRange();
        range.selectNodeContents(el);
        return new Set([...range.getClientRects()].map((r) => Math.round(r.top))).size;
      });
      assert.equal(lines, 1, `${width}: Retry on ${lines} lines`);
      await assertNoOverflow(page, `r7-7 ${width}`);
      await context.close();
    }
  }],

  ["r8-1 no separator stands on a line of its own", async (browser) => {
    let boxes = 0;
    for (const width of [390, 1024, 1280, 1440]) {
      for (const hash of ["#/insights", "#/insights/spending/work", "#/insights/wealth"]) {
        const fix = makeFixture({ overlay: "combined-insights" });
        const { context, page } = await openApp(browser, fix, { hash, width });
        await page.waitForSelector(".ins-page h1");
        await settled(page);
        await page.locator(".ins-fragments").first().waitFor();
        // The separator is generated after an item: its line is a line of the item below everything the item holds.
        const items = await page.locator(".ins-fragments > span:not(:last-child)").evaluateAll((spans) =>
          spans.filter((span) => span.getClientRects().length).map((span) => {
            const range = document.createRange();
            range.selectNodeContents(span);
            const content = Math.max(...[...range.getClientRects()].map((r) => r.bottom));
            return { text: span.innerText, box: Boolean(span.firstElementChild), below: Math.max(...[...span.getClientRects()].map((r) => r.bottom)) - content };
          }),
        );
        boxes += items.filter((i) => i.box).length;
        assert.deepEqual(items.filter((i) => i.below > 8), [], `${hash} at ${width} px`);
        await assertNoOverflow(page, `r8-1 ${hash} ${width}`);
        await context.close();
      }
    }
    assert.ok(boxes >= 12, `only ${boxes} items that are boxes were seen`);
  }],

  ["r8-2 a failed start at the root keeps the saved room too", async (browser) => {
    const room = () => sessionStorage.getItem("penatia.overview.at");
    const fix = makeFixture({ moduleMode: "503", expectedFailPaths: START_PATHS });
    const { context, page, assertClean } = await openApp(browser, fix, { hash: "", preSession: { "penatia.overview.at": "10/20" } });
    await page.locator("header.page-title h1", { hasText: "Overview" }).waitFor();
    await page.waitForTimeout(300);
    assert.equal(await page.evaluate(room), "10/20", "while the module is missing");
    startWorks(fix);
    await page.getByRole("button", { name: "Retry" }).click();
    await page.locator(".ins-page h1", { hasText: "Today" }).waitFor();
    assert.equal(await page.evaluate(room), "10/20", "after Retry");
    await assertClean("r8:failed-start-room");
    await context.close();
  }],
];

const REGRESSION_WORKERS = 5;

async function runRegressionSuite(browser) {
  console.log("Suite 10: Review regressions (privacy search, CSV binding, conflicts, races, coverage, focus, allocation, source status)");
  const pattern = process.env.INSIGHTS_ONLY_CASE ? new RegExp(process.env.INSIGHTS_ONLY_CASE) : null;
  const queue = regressionCases.filter(([name]) => !pattern || pattern.test(name));
  const total = queue.length;
  assert.ok(total > 0, "No regression case matched INSIGHTS_ONLY_CASE");
  const failures = [];
  // Cases share nothing but the browser process, so several run at a time. Every failure is reported.
  await Promise.all(
    Array.from({ length: REGRESSION_WORKERS }, async () => {
      for (let next = queue.shift(); next; next = queue.shift()) {
        const [name, fn] = next;
        const fixtures = [];
        const unanswered = () => [...new Set(fixtures.flatMap((f) => f.protocolErrors))];
        try {
          await caseFixtures.run(fixtures, () => fn(browser));
          assert.deepEqual(unanswered(), [], "requests the fixtures could not answer");
          console.log(`  ok   ${name}`);
        } catch (err) {
          failures.push(name);
          console.log(`  FAIL ${name}\n       ${String(err?.message ?? err).split("\n").slice(0, 8).join("\n       ")}`);
          for (const message of unanswered()) console.log(`       request problem: ${message}`);
        }
      }
    }),
  );
  assert.deepEqual(failures, [], `${failures.length} of ${total} regression cases failed`);
}

async function main() {
  assert.ok(fs.existsSync(path.join(DIST_DIR, "index.html")), "Run `npm run build` before running insights.cjs");
  assert.ok(fs.existsSync(path.join(PRIVATE_DIR, "module.js")), "Missing dist-private/module.js");
  assert.ok(fs.existsSync(path.join(PRIVATE_DIR, "module.css")), "Missing dist-private/module.css");

  const browser = await launchBrowser();
  const only = process.env.INSIGHTS_ONLY_SUITE
    ? new Set(process.env.INSIGHTS_ONLY_SUITE.split(",").map((s) => s.trim()))
    : null;
  const run = async (id, fn) => {
    if (!only || only.has(String(id))) await fn(browser);
  };

  try {
    await run(1, runDiscoverySuite);
    await run(2, runBaseAndResponsiveSuite);
    await run(3, runPrivacySuite);
    await run(4, runNavigationPlaceAndKeyboardSuite);
    await run(5, runUnifiedCountAndBlockErrorSuite);
    await run(6, runOverlaysSuite);
    await run(7, runWriteFlowsSuite);
    await run(8, runAccessLossAndRacesSuite);
    await run(9, runBackendInteropSuite);
    await run(10, runRegressionSuite);
    console.log(only ? `Selected suites passed: ${[...only].join(", ")}.` : "All 10 Penatia Insights browser suites passed.");
  } finally {
    await browser.close();
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
