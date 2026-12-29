// Browser end-to-end suite for Penatia Insights (CONTRACT.md §§5.1–5.4, §6.3, §§8.1–8.9).
// Run after `npm run build` with Playwright available (NODE_PATH set; never a project dependency).
// Optional argv[2]: directory to write screenshots across widths and colour schemes.

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { chromium } = require("playwright");
const { canonicalQuery, loadManifest } = require("./fixtures/insights/manifest.cjs");

const ORIGIN = "http://127.0.0.1";
const CLOCK_T = new Date("2026-12-28T01:12:00Z");
const DIST_DIR = path.join(__dirname, "../dist");
const PRIVATE_DIR = path.join(__dirname, "../dist-private");
const FIXTURE_DIR = path.join(__dirname, "fixtures/insights");
const SHOTS_DIR = process.argv[2] ? path.resolve(process.argv[2]) : null;

const manifestLoader = loadManifest(FIXTURE_DIR);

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

function makeFixture(opts = {}) {
  const state = {
    overlay: opts.overlay ?? "base",
    role: opts.role ?? "owner",
    moduleMode: opts.moduleMode ?? "owner", // owner | abort | 404 | empty-obj | html-200 | empty-modules | malformed | 401
    ticket: opts.ticket ?? VALID_TICKET,
    cssStatus: opts.cssStatus ?? 200,
    cssDelayMs: opts.cssDelayMs ?? 0,
    jsStatus: opts.jsStatus ?? 200,
    jsDelayMs: opts.jsDelayMs ?? 0,
    devices: opts.devices !== undefined ? opts.devices : makeBaseDevices({ staleClimate: opts.staleClimate, noDataOnFirst: opts.noDataOnFirst }),
    devicesStatus: opts.devicesStatus ?? 200,
    catalog: opts.catalog !== undefined ? opts.catalog : makeBaseCatalog(),
    catalogStatus: opts.catalogStatus ?? 200,
    staleClimate: opts.staleClimate ?? false,
    emptyTelemetry: opts.emptyTelemetry ?? false,
    updatesEnabled: opts.updatesEnabled ?? true,
    gone: opts.gone ?? false,
    todayDelayMs: opts.todayDelayMs ?? 0,
    heldToday: null,
    holdToday: opts.holdToday ?? false,
    // Ordered script steps: array of { method, path, query?, step, overlay?, statusOverride?, bodyOverride?, delayMs?, hold? }
    stepQueue: [...(opts.stepQueue ?? [])],
    // Sticky response overrides after write completes (map "METHOD path?canonQ" -> { status, body })
    stickyGets: new Map(),
    expectedFailPaths: new Set(opts.expectedFailPaths ?? []),
    requests: [],
    externalRequests: [],
    orderLog: [],
    heldCallbacks: [],
  };

  function releaseHeld() {
    const cbs = state.heldCallbacks.splice(0);
    for (const fn of cbs) fn();
  }

  async function waitIfHeld(tag) {
    await new Promise((resolve) => {
      state.heldCallbacks.push(() => {
        state.orderLog.push(`released:${tag}`);
        resolve();
      });
    });
  }

  async function handleRoute(routeObj) {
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
    try {
      postText = req.postData();
    } catch {
      postText = null;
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
      // Valid owner descriptor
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
      if (pathname.endsWith("/module.js")) {
        state.orderLog.push("m2:js:start");
        if (state.jsDelayMs > 0) await new Promise((r) => setTimeout(r, state.jsDelayMs));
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

    // Insights API endpoints (strictly via manifest.cjs!)
    if (pathname.startsWith("/api/v1/insights/")) {
      state.orderLog.push(`insights:${method}:${pathname}`);
      if (state.gone) {
        return routeObj.fulfill({ status: 404, json: { error: "not found" } });
      }
      if (pathname === "/api/v1/insights/today" && state.holdToday) {
        state.holdToday = false;
        await waitIfHeld("today");
      } else if (pathname === "/api/v1/insights/today" && state.todayDelayMs > 0) {
        await new Promise((r) => setTimeout(r, state.todayDelayMs));
      }

      const canonQ = canonicalQuery(pathname, rawQuery);

      // Check step queue first (ordered write scripts & controlled errors)
      if (state.stepQueue.length > 0) {
        const idx = state.stepQueue.findIndex(
          (s) => s.method === method && s.path === pathname && (s.query === undefined || s.query === canonQ),
        );
        if (idx >= 0) {
          const stepSpec = state.stepQueue.splice(idx, 1)[0];
          if (stepSpec.hold) await waitIfHeld(stepSpec.step || pathname);
          if (stepSpec.delayMs) await new Promise((r) => setTimeout(r, stepSpec.delayMs));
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
          if (stepSpec.stickyAfter) {
            const afterHit = manifestLoader.lookup({
              overlay: stepSpec.stickyAfter.overlay ?? state.overlay,
              role: state.role,
              method: "GET",
              path: stepSpec.stickyAfter.path,
              query: stepSpec.stickyAfter.query,
              step: stepSpec.stickyAfter.step,
            });
            const k = `GET ${stepSpec.stickyAfter.path}?${canonicalQuery(stepSpec.stickyAfter.path, stepSpec.stickyAfter.query)}`;
            state.stickyGets.set(k, { status: afterHit.entry.status, body: afterHit.body });
          }
          return routeObj.fulfill({ status: hit.entry.status, json: hit.body });
        }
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

  return { state, handleRoute, releaseHeld };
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
    // Client-side AbortController cancellation (route change / StrictMode cleanup / unmount)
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
    assert.equal(fixture.state.externalRequests.length, 0, `${label}: external requests: ${fixture.state.externalRequests.join(", ")}`);
    assert.equal(pageErrors.length, 0, `${label}: page errors: ${pageErrors.join(" | ")}`);
    // Filter expected browser resource load console messages only when failure was explicitly provoked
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
    const idb = typeof indexedDB.databases === "function" ? await indexedDB.databases() : [];
    return {
      lsKeys,
      historyState: window.history.state,
      idbNames: idb.map((d) => d.name),
    };
  });

  for (const { k, v } of audit.lsKeys) {
    assert.ok(!/insight|wealth|spending|ledger|hide|money/i.test(k), `${label}: forbidden localStorage key ${k}`);
    assert.ok(!/burnt ends|toast box|298179|468\.90/i.test(v || ""), `${label}: forbidden localStorage value in ${k}`);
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

// ---- SUITE 1: Discovery negative states & CSS/JS failures (§5.1, §6.3) ----
async function runDiscoverySuite(browser) {
  console.log("Suite 1: Discovery negative states, CSS/JS failures & public shell preservation");

  for (const mode of ["abort", "404", "empty-obj", "html-200", "empty-modules", "malformed"]) {
    const expectedFails = mode === "abort" || mode === "404" ? ["/api/v1/modules"] : [];
    const fix = makeFixture({ moduleMode: mode, expectedFailPaths: expectedFails });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 390,
      height: 844,
      hash: "#/insights",
    });

    // Wait for Overview to render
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

    // Phone switcher must remain visible when no module page is rendered
    const switcherVisible = await page.locator(".switcher-row").isVisible();
    assert.equal(switcherVisible, true, `mode=${mode}: .switcher-row must stay visible without module`);

    await assertClean(`discovery:${mode}`);
    await context.close();
  }

  // Failed CSS (404 on module.css) must dispose cleanly and show Overview with no private stylesheet
  {
    const fix = makeFixture({
      cssStatus: 404,
      expectedFailPaths: [`/api/v1/modules/a/${VALID_TICKET}/module.css`],
    });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1280, height: 800, hash: "#/insights" });
    await page.waitForSelector("header.page-title h1", { timeout: 5000 });
    await page.waitForTimeout(150);
    const hasLink = await page.locator('link[href*="/api/v1/modules/a/"]').count();
    assert.equal(hasLink, 0, "failed CSS link must be removed");
    const hasInsPage = await page.locator(".ins-page").count();
    assert.equal(hasInsPage, 0, "failed CSS must not mount Insights page");
    await assertClean("discovery:css-404");
    await context.close();
  }

  // Delayed CSS must settle BEFORE Insights mounts
  {
    const fix = makeFixture({ cssDelayMs: 250 });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1280, height: 800 });
    await page.waitForSelector(".ins-page h1", { timeout: 5000 });
    const h1 = await page.locator(".ins-page h1").textContent();
    assert.equal(h1?.trim(), "Today");
    const cssIdx = fix.state.orderLog.indexOf("m2:css:200");
    const firstInsIdx = fix.state.orderLog.findIndex((x) => x.startsWith("insights:"));
    assert.ok(cssIdx >= 0 && firstInsIdx > cssIdx, `CSS must finish before Insights API calls: ${fix.state.orderLog.join(",")}`);
    await assertClean("discovery:delayed-css");
    await context.close();
  }
}

// ---- SUITE 2: Base headlines, calculations, responsive matrix & screenshots (§§8.3–8.6) ----
async function runBaseAndResponsiveSuite(browser) {
  console.log("Suite 2: Base headlines, calculations, navigation, responsive matrix & screenshots");

  // Desktop 1440 dark full tour + screenshots
  {
    const fix = makeFixture({ overlay: "base" });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1440, height: 900, colorScheme: "dark" });

    // Empty hash redirects to #/insights (Today)
    await page.waitForSelector(".ins-page h1", { timeout: 6000 });
    assert.equal(await page.locator(".ins-page h1").textContent(), "Today");
    assert.equal(await page.evaluate(() => location.hash), "#/insights");
    assert.equal(await page.title(), "Today · Penatia");

    // Verify Today headlines (§8.3–8.6)
    await page.waitForFunction(() => document.body.innerText.includes("US$488.29"), null, { timeout: 5000 });
    const todayText = await page.locator("main").innerText();
    for (const expected of ["US$488.29", "S$2,066.25", "S$298,179.55", "Spending pace", "Needs attention", "Shipped", "Machines"]) {
      assert.ok(todayText.includes(expected), `Today missing "${expected}"`);
    }
    // Check rail review badge = 6
    const railBadge = await page.locator(".rail .ins-count").textContent();
    assert.equal(railBadge?.trim(), "6", "Rail review badge must show 6");
    // Top-bar Sources button shows "1 to check" (CPF overdue)
    const topBtnText = await page.locator(".ins-sources-btn").innerText();
    assert.ok(topBtnText.includes("1 to check"), `Expected 1 to check in top bar, got: ${topBtnText}`);

    // Pace switch Personal -> Work & View as table
    await page.getByRole("button", { name: "Work" }).click();
    await page.waitForTimeout(50);
    await page.locator(".ins-disclosure summary").first().click();
    assert.ok((await page.locator(".ins-table-region").first().isVisible()), "Pace table should open");
    await page.locator(".ins-disclosure summary").first().click();
    await page.getByRole("button", { name: "Personal" }).click();

    await assertNoOverflow(page, "today-1440-dark");
    await assertStorageBoundary(page, "today-1440-dark");
    await shot(page, "today-1440-dark");

    // Open Source status dialog & screenshot
    await page.locator(".ins-sources-btn").click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    const dlgText = await page.locator(".ins-dialog").innerText();
    assert.ok(dlgText.includes("Source status") && dlgText.includes("Gateway") && dlgText.includes("CPF"));
    await shot(page, "sources-dialog-1440-dark");
    await page.keyboard.press("Escape");
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), { timeout: 2000 });

    // Activity view
    await page.locator('.rail a[href^="#/insights/activity"]').click();
    await page.waitForFunction(() => document.querySelector(".ins-page h1")?.textContent === "Activity", null, { timeout: 5000 });
    await page.waitForFunction(() => document.body.innerText.includes("94"), null, { timeout: 5000 });
    const actText = await page.locator("main").innerText();
    for (const expected of ["94", "92%", "penatia", "Pull requests", "Latest runs"]) {
      assert.ok(actText.includes(expected), `Activity missing "${expected}"`);
    }
    await assertNoOverflow(page, "activity-1440-dark");
    await shot(page, "activity-1440-dark");

    // Expand repo row, click "Show 8 runs", select a day on heatmap
    await page.getByRole("button", { name: /Show all 8|Show 8/i }).click();
    await page.locator('button[aria-label*="2026-12-27"], rect[data-day="2026-12-27"]').first().click({ force: true }).catch(() => {});
    // Navigate directly to day=2026-12-27 to verify Day events + PR/Run dialog
    await page.evaluate(() => { location.hash = "#/insights/activity?range=30d&day=2026-12-27"; });
    await page.waitForFunction(() => document.body.innerText.includes("27 Dec") && document.body.innerText.includes("Clear"), null, { timeout: 5000 });

    // Spending · Work
    await page.evaluate(() => { location.hash = "#/insights/spending/work"; });
    await page.waitForFunction(() => document.body.innerText.includes("US$535.15"), null, { timeout: 5000 });
    const workText = await page.locator("main").innerText();
    for (const expected of ["US$488.29", "US$535.15", "US$69.76", "Anthropic", "OpenAI", "OpenRouter", "AWS", "Fixed bills", "S$634.90", "24 Dec FX"]) {
      assert.ok(workText.includes(expected), `Spending Work missing "${expected}"`);
    }
    await assertNoOverflow(page, "work-1440-dark");
    await shot(page, "work-1440-dark");

    // Expand Anthropic & open forecast explainer
    await page.getByRole("button", { name: /Anthropic/i }).first().click();
    await page.waitForFunction(() => document.body.innerText.includes("claude-opus"), null, { timeout: 3000 });
    await page.getByRole("button", { name: /How estimates work/i }).click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    await page.keyboard.press("Escape");

    // Spending · Personal
    await page.evaluate(() => { location.hash = "#/insights/spending/personal"; });
    await page.waitForFunction(() => document.body.innerText.includes("Bank data covered through 26 Dec"), null, { timeout: 5000 });
    const persText = await page.locator("main").innerText();
    for (const expected of ["S$2,066.25", "S$7,200.00", "Income recorded", "To review", "Simply Fitness", "S$92.88"]) {
      assert.ok(persText.includes(expected), `Spending Personal missing "${expected}"`);
    }
    await assertNoOverflow(page, "personal-1440-dark");
    await shot(page, "personal-1440-dark");

    // Wealth
    await page.locator('.rail a[href^="#/insights/wealth"]').click();
    await page.waitForFunction(() => document.body.innerText.includes("S$298,179.55"), null, { timeout: 5000 });
    const wealthText = await page.locator("main").innerText();
    for (const expected of ["S$298,179.55", "Allocation", "Holdings", "CPF", "Yahoo", "CoinGecko"]) {
      assert.ok(wealthText.includes(expected), `Wealth missing "${expected}"`);
    }
    await assertNoOverflow(page, "wealth-1440-dark");
    await shot(page, "wealth-1440-dark");

    // Switch scope -> Liquid, back to All, and currency -> USD
    await page.getByRole("button", { name: "Liquid", exact: true }).click();
    await page.waitForFunction(() => location.hash.includes("scope=liquid"), null, { timeout: 3000 });
    await assertNoOverflow(page, "wealth-liquid");
    await page.getByRole("button", { name: "All", exact: true }).click();
    await page.waitForFunction(() => !location.hash.includes("scope=liquid"), null, { timeout: 3000 });
    await page.getByRole("button", { name: "USD", exact: true }).click();
    await page.waitForFunction(() => location.hash.includes("ccy=USD"), null, { timeout: 3000 });
    await assertNoOverflow(page, "wealth-usd");

    await assertClean("base-1440-dark");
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

  // Responsive width matrix: 360, 390, 768, 1024, 1920 in both dark & light
  for (const [w, h, scheme] of [
    [360, 780, "dark"],
    [360, 780, "light"],
    [390, 844, "dark"],
    [390, 844, "light"],
    [768, 1024, "dark"],
    [768, 1024, "light"],
    [1024, 900, "dark"],
    [1920, 1080, "dark"],
    [1920, 1080, "light"],
  ]) {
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
      if ((w === 360 && slug === "today") || (w === 390 && (slug === "today" || slug === "personal")) || (w === 768 && slug === "today")) {
        await shot(page, `${slug}-${w}-${scheme}`);
      }
    }

    // On phone widths (360 & 390): verify .switcher-row hidden on Insights, Monitoring drawer works, .switcher-row visible on Overview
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
      await page.locator('.ins-drawer-nav a', { hasText: "Overview" }).click();
      await page.waitForSelector("header.page-title h1", { timeout: 5000 });
      assert.equal(await page.locator(".switcher-row").isVisible(), true, `${w}px: .switcher-row must reappear on Overview`);
    }

    await assertClean(`responsive-${w}-${scheme}`);
    await context.close();
  }
}

// ---- SUITE 3: Hide amounts (§5.2) & Storage/History boundary ----
async function runPrivacySuite(browser) {
  console.log("Suite 3: Hide amounts across all views & storage boundary");
  const fix = makeFixture({ overlay: "base" });
  const { context, page, assertClean } = await openApp(browser, fix, { width: 1440, height: 900, hash: "#/insights/spending/personal" });
  await page.waitForFunction(() => document.body.innerText.includes("S$2,066.25"), { timeout: 5000 });

  // Type a search query before hiding
  const searchInput = page.locator('input[type="search"]');
  await searchInput.fill("Burnt Ends");
  assert.equal(await searchInput.inputValue(), "Burnt Ends");

  // Toggle Hide amounts ON
  await page.locator(".ins-privacy-btn").click();
  await page.waitForTimeout(100);
  assert.equal(await page.locator(".ins-privacy-btn").getAttribute("aria-pressed"), "true");
  assert.equal(await searchInput.inputValue(), "", "Hide amounts must clear in-memory search");

  // Check Personal, Today, Work, Wealth — no sensitive figures or aria-labels leak
  const forbiddenAmounts = ["2,066.25", "7,200.00", "488.29", "535.15", "634.90", "298,179.55", "1.30025", "69.76"];
  for (const [slug, hash] of [
    ["personal", "#/insights/spending/personal"],
    ["today", "#/insights"],
    ["work", "#/insights/spending/work"],
    ["wealth", "#/insights/wealth"],
  ]) {
    await page.evaluate((h) => { location.hash = h; }, hash);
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
  await page.waitForFunction(() => document.body.innerText.includes("S$298,179.55"), { timeout: 3000 });
  await assertStorageBoundary(page, "privacy");
  await assertClean("privacy");
  await context.close();
}

// ---- SUITE 4: URL restore, Rail resume, Place links & Keyboard paths ----
async function runNavigationPlaceAndKeyboardSuite(browser) {
  console.log("Suite 4: URL restore, rail resume, place links & keyboard paths");

  // URL restore + rail resume + place links with Overview resume key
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

    // Reload preserves exact route
    await page.reload({ waitUntil: "domcontentloaded" });
    await page.waitForFunction(() => document.body.innerText.includes("claude-opus"), null, { timeout: 5000 });
    assert.equal(await page.evaluate(() => location.hash), "#/insights/spending/work?range=mtd&provider=anthropic&fixed=0");

    // Navigate to Today via rail, then check Spending rail href resumes last query
    await page.locator('.rail a[href="#/insights"]').click();
    await page.waitForFunction(() => document.querySelector(".ins-page h1")?.textContent === "Today", null, { timeout: 5000 });
    const spendingHref = await page.locator('.rail a', { hasText: "Spending" }).getAttribute("href");
    assert.equal(spendingHref, "#/insights/spending/work?range=mtd&provider=anthropic&fixed=0", "Rail link must resume last query");

    // Browser Back returns to Work
    await page.goBack();
    await page.waitForFunction(() => location.hash.includes("provider=anthropic"), { timeout: 5000 });
    await page.goForward();
    await page.waitForFunction(() => document.querySelector(".ins-page h1")?.textContent === "Today", { timeout: 5000 });

    // Place links on Today Machines (§5.2)
    await page.waitForSelector('a[href="#/locations/10/20"]', { timeout: 5000 });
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
    const focusInDialog = await page.evaluate(() => !!document.activeElement?.closest(".ins-dialog"));
    assert.equal(focusInDialog, true, "Tab must stay trapped inside dialog");
    await page.keyboard.press("Escape");
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), { timeout: 2000 });
    const focusedBack = await page.evaluate(() => document.activeElement?.classList.contains("ins-sources-btn"));
    assert.equal(focusedBack, true, "Escape must return focus to dialog opener");

    // Keyboard: Chart arrow/Home/End/Escape on Today pace chart
    const chartSvg = page.locator(".ins-charts svg[tabindex='0']").first();
    await chartSvg.focus();
    await page.keyboard.press("ArrowRight");
    await page.keyboard.press("End");
    await page.keyboard.press("Home");
    await page.keyboard.press("Escape");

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

  // catalog-fail: no place links rendered on Today Machines
  {
    const fix = makeFixture({ overlay: "base", catalogStatus: 500, expectedFailPaths: ["/api/v1/locations"] });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1440, height: 900 });
    await page.waitForSelector(".ins-page h1", { timeout: 5000 });
    await page.waitForTimeout(250);
    assert.equal(await page.locator('main a.ins-place-link, main a[href^="#/locations/"]').count(), 0, "catalog-fail must render zero place links");
    const topText = await page.locator(".ins-sources-btn").innerText();
    assert.ok(topText.includes("2 to check"), `catalog-fail + CPF should be 2 to check, got: ${topText}`);
    await assertClean("catalog-fail");
    await context.close();
  }
}

// ---- SUITE 5: Unified issue count agreement & Block errors (§5.2, §8.7, §8.9) ----
async function runUnifiedCountAndBlockErrorSuite(browser) {
  console.log("Suite 5: Unified issue count agreement & block errors");

  const scenarios = [
    { name: "base (CPF overdue)", opts: { overlay: "base" }, expectedCount: 1, expectClear: false },
    { name: "stale-aws", opts: { overlay: "stale-aws" }, expectedCount: 2, expectClear: false },
    { name: "partial-qqq", opts: { overlay: "partial-qqq" }, expectedCount: 2, expectClear: false },
    { name: "rows-only-alias", opts: { overlay: "rows-only-alias" }, expectedCount: 2, expectClear: false },
    {
      name: "offline device",
      opts: {
        overlay: "clear",
        devices: makeBaseDevices().map((d) => (d.id === 1 ? { ...d, availability: "unavailable" } : d)),
      },
      expectedCount: 1,
      expectClear: false,
    },
    {
      name: "stale climate device",
      opts: { overlay: "clear", staleClimate: true },
      expectedCount: 1,
      expectClear: false,
    },
    {
      name: "unavailable catalogue",
      opts: { overlay: "clear", catalogStatus: 500, expectedFailPaths: ["/api/v1/locations"] },
      expectedCount: 1,
      expectClear: false,
    },
    {
      name: "empty device list",
      opts: { overlay: "clear", devices: [], catalog: { can_manage: true, revision: 1, sites: [], rooms: [], placements: [] } },
      expectedCount: 0,
      expectClear: true,
    },
    {
      name: "connected without data",
      opts: { overlay: "clear", noDataOnFirst: true, emptyTelemetry: true },
      expectedCount: 1,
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
      expectedCount: 5, // aws + qqq + cpf + offline workstation + catalog unavailable
      expectClear: false,
    },
    { name: "clear", opts: { overlay: "clear" }, expectedCount: 0, expectClear: true },
  ];

  for (const sc of scenarios) {
    const fix = makeFixture(sc.opts);
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1440, height: 900 });
    await page.waitForSelector(".ins-page h1", { timeout: 5000 });
    await page.waitForTimeout(300);

    const topText = await page.locator(".ins-sources-btn").innerText();
    if (sc.expectedCount === 0) {
      assert.ok(topText.includes("Sources current"), `${sc.name}: expected Sources current, got "${topText}"`);
    } else {
      assert.ok(topText.includes(`${sc.expectedCount} to check`), `${sc.name}: expected ${sc.expectedCount} to check, got "${topText}"`);
    }

    // Check Source status dialog agrees
    await page.locator(".ins-sources-btn").click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    const flaggedRows = await page.locator('.ins-dialog [data-to-check="1"]').count();
    assert.equal(flaggedRows, sc.expectedCount, `${sc.name}: dialog flagged rows=${flaggedRows} != expected ${sc.expectedCount}`);
    await page.keyboard.press("Escape");
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), { timeout: 2000 });

    // Check "Nothing needs you" appears ONLY when expectClear is true
    const mainText = await page.locator("main").innerText();
    if (sc.expectClear) {
      assert.ok(mainText.includes("Nothing needs you"), `${sc.name}: expected "Nothing needs you"`);
    } else {
      assert.ok(!mainText.includes("Nothing needs you"), `${sc.name}: must NOT show "Nothing needs you"`);
    }

    await assertClean(`count:${sc.name}`);
    await context.close();
  }

  // Block error: shipped unavailable shows local Retry ONLY in Shipped
  {
    const fix = makeFixture({ overlay: "block-error-shipped" });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1440, height: 900 });
    await page.waitForFunction(() => document.body.innerText.includes("US$488.29"), null, { timeout: 5000 });
    const mainText = await page.locator("main").innerText();
    assert.ok(mainText.includes("Shipped") && mainText.includes("Retry"), "Shipped block error must show Retry");
    assert.ok(mainText.includes("S$298,179.55") && mainText.includes("Spending pace"), "Other Today blocks must still render");
    await assertClean("block-error-shipped");
    await context.close();
  }
}

// ---- SUITE 6: All §8.7 overlays & §8.9 UI cases ----
async function runOverlaysSuite(browser) {
  console.log("Suite 6: All §8.7 overlays & §8.9 UI cases");

  const cases = [
    { overlay: "stale-aws", hash: "#/insights/spending/work", mustInclude: ["Partial", "AWS", "Stale"] },
    { overlay: "error-openai", hash: "#/insights/spending/work", mustInclude: ["OpenAI", "Check the token", "Fetch failed"] },
    { overlay: "unset-openrouter", hash: "#/insights/spending/work", mustInclude: ["Not configured", "OpenRouter"] },
    { overlay: "partial-qqq", hash: "#/insights/wealth?holding=qqq", mustInclude: ["Partial", "QQQ", "No price", "Set price"] },
    { overlay: "no-github", hash: "#/insights/activity", mustInclude: ["GitHub", "not configured"] },
    { overlay: "no-prs", hash: "#/insights/spending/work", mustInclude: ["No merged PRs"] },
    { overlay: "pr-earlier", hash: "#/insights/activity", mustInclude: ["opened earlier"] },
    { overlay: "ci-mixed", hash: "#/insights/activity", mustInclude: ["91%", "Timed out"], openTableAndCheck: ["No runs"] },
    { overlay: "no-csv", hash: "#/insights/spending/personal", mustInclude: ["Import CSV"] },
    { overlay: "empty-db", hash: "#/insights", mustInclude: ["Today"] },
    { overlay: "awaiting-github", hash: "#/insights/activity", mustInclude: ["Waiting for the first run"] },
    { overlay: "first-failure", hash: "#/insights/activity", mustInclude: ["connection refused"] },
    { overlay: "new-repo", hash: "#/insights/activity", mustInclude: ["No coverage"] },
    { overlay: "partial-search", hash: "#/insights/activity?range=30d&day=2026-12-27", mustInclude: ["Event lists may be incomplete", "At least 1 commit", "27 Dec"] },
    { overlay: "missing-usage", hash: "#/insights/spending/work?provider=openai", mustInclude: ["gpt-5", "—"] },
    { overlay: "gap-day", hash: "#/insights/spending/work", mustInclude: ["Partial", "Anthropic"] },
    { overlay: "missing-fx", hash: "#/insights/wealth", mustInclude: ["No rate"] },
    { overlay: "zero-wealth", hash: "#/insights/wealth", mustInclude: ["S$0.00"] },
    { overlay: "no-balance-holding", hash: "#/insights/wealth", mustInclude: ["no balance entered yet"] },
  ];

  for (const c of cases) {
    const fix = makeFixture({ overlay: c.overlay });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1280, height: 850, hash: c.hash });
    await page.waitForSelector(".ins-page", { timeout: 5000 });
    await page.waitForTimeout(250);
    const txt = await page.locator("main").innerText();
    for (const needle of c.mustInclude) {
      assert.ok(
        txt.toLowerCase().includes(needle.toLowerCase()),
        `overlay=${c.overlay} (${c.hash}): expected "${needle}" in rendered page`,
      );
    }
    if (c.openTableAndCheck) {
      const summaries = page.locator(".ins-disclosure summary");
      const cnt = await summaries.count();
      for (let i = 0; i < cnt; i++) await summaries.nth(i).click();
      const expandedTxt = await page.locator("main").innerText();
      for (const needle of c.openTableAndCheck) {
        assert.ok(
          expandedTxt.toLowerCase().includes(needle.toLowerCase()),
          `overlay=${c.overlay}: expected "${needle}" in expanded chart tables`,
        );
      }
    }
    if (c.overlay === "missing-fx") {
      // Also verify Work omits indicative FX footer when fx is null
      await page.evaluate(() => { location.hash = "#/insights/spending/work"; });
      await page.waitForFunction(() => document.body.innerText.includes("US$488.29"), null, { timeout: 5000 });
      const wt = await page.locator("main").innerText();
      assert.ok(!wt.includes("24 Dec FX"), "missing-fx: Work must omit FX footer when fx is null");
    }
    await assertClean(`overlay:${c.overlay}`);
    await context.close();
  }

  // awaiting-fixed: expand Fixed bills row to verify "Waiting for the first run" and "—"
  {
    const fix = makeFixture({ overlay: "awaiting-fixed" });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1280,
      height: 850,
      hash: "#/insights/spending/work?provider=fixed",
    });
    await page.waitForFunction(() => document.body.innerText.includes("Waiting for the first run"), { timeout: 5000 });
    const txt = await page.locator("main").innerText();
    assert.ok(txt.includes("Claude Max") && txt.includes("—"), "awaiting-fixed must show bills with —");
    await assertClean("overlay:awaiting-fixed");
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
    await page.waitForFunction(() => document.body.innerText.includes("S$0.00"), { timeout: 5000 });
    await page.evaluate(() => { location.hash = "#/insights/spending/personal?month=2026-10"; });
    await page.waitForFunction(() => document.body.innerText.includes("No transactions in October"), null, { timeout: 5000 });
    const octText = await page.locator("main").innerText();
    assert.ok(octText.includes("no spending total") && !octText.includes("S$0.00"), "Oct uncertified empty must show empty state, not S$0.00");
    await assertClean("overlay:empty-month");
    await context.close();
  }

  // Loading state (hold /today): shows skeleton and never flashes "Nothing needs you"
  {
    const fix = makeFixture({ overlay: "clear", holdToday: true });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1280, height: 850 });
    await page.waitForSelector('.ins-page[aria-busy="true"]', { timeout: 5000 });
    const loadingText = await page.locator("main").innerText();
    assert.ok(!loadingText.includes("Nothing needs you"), "Loading state must never flash 'Nothing needs you'");
    fix.releaseHeld();
    await page.waitForFunction(() => document.body.innerText.includes("Nothing needs you"), { timeout: 5000 });
    await assertClean("overlay:loading");
    await context.close();
  }
}

// ---- SUITE 7: All Write Flows, Conflicts & Errors (§2.3, §8.5) ----
async function runWriteFlowsSuite(browser) {
  console.log("Suite 7: All write flows, conflicts, errors & CSV imports");

  // 1. Add transaction (a09-success) + Retry reusing client_id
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
          stickyAfter: { path: "/api/v1/insights/spending/personal", query: "month=2026-12", step: "a09-success/003" },
        },
      ],
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/spending/personal",
    });
    await page.waitForFunction(() => document.body.innerText.includes("S$2,066.25"), { timeout: 5000 });
    await page.getByRole("button", { name: "Add transaction" }).click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    await page.locator('.ins-dialog input[name="merchant"], .ins-dialog input[placeholder*="Toast" i], .ins-dialog input').first().fill("Toast Box");
    const amtInput = page.locator('.ins-dialog input[inputmode="decimal"]').first();
    await amtInput.fill("6.40");
    await page.locator('.ins-dialog button[type="submit"]').click();
    // First attempt fails (503) — dialog stays open & figures unchanged
    await page.waitForFunction(() => !!document.querySelector(".ins-dialog .ins-crit, .ins-dialog [role='alert']"), { timeout: 3000 });
    assert.ok((await page.locator("main").innerText()).includes("S$2,066.25"), "Failed write must leave figures unchanged");
    // Retry click
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), { timeout: 4000 });
    await page.waitForFunction(() => document.body.innerText.includes("S$2,072.65"), { timeout: 5000 });

    const posts = fix.state.requests.filter((r) => r.method === "POST" && r.pathname === "/api/v1/insights/ledger/transactions");
    assert.equal(posts.length, 2, "Expected 2 POSTs for retry-add");
    const b1 = JSON.parse(posts[0].postText);
    const b2 = JSON.parse(posts[1].postText);
    assert.equal(b1.client_id, b2.client_id, "Retried add MUST reuse identical client_id");
    assert.equal(b2.merchant, "Toast Box");
    assert.equal(b2.amount, "6.40");
    await assertClean("write:a09-retry");
    await context.close();
  }

  // 2. Edit tx 108: conflict (keeps draft), invalid_transition, then a10-success
  {
    const fix = makeFixture({
      overlay: "base",
      expectedFailPaths: ["/api/v1/insights/ledger/transactions/108"],
      stepQueue: [
        { method: "PATCH", path: "/api/v1/insights/ledger/transactions/108", step: "browser-conflict/001" },
        { method: "PATCH", path: "/api/v1/insights/ledger/transactions/108", step: "browser-invalid-transition/001" },
        {
          method: "PATCH",
          path: "/api/v1/insights/ledger/transactions/108",
          step: "a10-success/002",
          stickyAfter: { path: "/api/v1/insights/spending/personal", query: "month=2026-12", step: "a10-success/003" },
        },
      ],
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/spending/personal?all=1",
    });
    await page.waitForFunction(() => document.body.innerText.includes("AMZN MKTP SG"), { timeout: 5000 });
    const row108 = page.locator("tr", { hasText: "AMZN MKTP SG" }).first();
    await row108.locator("button.ins-expand").click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    const noteInput = page.locator('.ins-dialog input[name="note"], .ins-dialog textarea').last();
    await noteInput.fill("Gift");
    // 1st submit -> 409 conflict: draft "Gift" must remain in input!
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForFunction(() => document.querySelector(".ins-dialog")?.innerText.includes("changed elsewhere"), null, { timeout: 3000 });
    assert.equal(await noteInput.inputValue(), "Gift", "409 conflict must preserve user draft");
    // 2nd submit -> 422 invalid_transition
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForFunction(() => document.querySelector(".ins-dialog")?.innerText.includes("debit bank row"), null, { timeout: 3000 });
    // 3rd submit -> 200 success
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), null, { timeout: 4000 });
    const patches = fix.state.requests.filter((r) => r.method === "PATCH" && r.pathname === "/api/v1/insights/ledger/transactions/108");
    const lastBody = JSON.parse(patches[patches.length - 1].postText);
    assert.equal(lastBody.expected_version, 1);
    assert.equal(lastBody.note, "Gift");
    await assertClean("write:a10-conflict-transition");
    await context.close();
  }

  // 3. Categorise tx 93: preview_changed, rule_exists (category & flow), then a11-success
  {
    const fix = makeFixture({
      overlay: "base",
      expectedFailPaths: ["/api/v1/insights/ledger/transactions/93/category"],
      stepQueue: [
        { method: "POST", path: "/api/v1/insights/ledger/transactions/93/category", step: "browser-preview-changed/001" },
        { method: "POST", path: "/api/v1/insights/ledger/transactions/93/category", step: "browser-rule-exists-cat/001" },
        { method: "POST", path: "/api/v1/insights/ledger/transactions/93/category", step: "browser-rule-exists-flow/001" },
        {
          method: "POST",
          path: "/api/v1/insights/ledger/transactions/93/category",
          step: "a11-success/003",
          stickyAfter: { path: "/api/v1/insights/spending/personal", query: "month=2026-12", step: "a11-success/004" },
        },
      ],
    });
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
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/spending/personal",
    });
    await page.waitForFunction(() => document.body.innerText.includes("SQ *KIOSK 0174"), null, { timeout: 5000 });
    const revRow = page.locator(".ins-row", { hasText: "SQ *KIOSK 0174" }).first();
    await revRow.getByRole("button", { name: /Choose category/i }).click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    await page.locator(".ins-dialog select").first().selectOption("Dining");
    await page.locator('.ins-dialog input[type="checkbox"]').check();
    await page.waitForFunction(() => document.querySelector(".ins-dialog")?.innerText.includes("SQ *KIOSK"), null, { timeout: 3000 });
    const previewsBefore = fix.state.requests.filter((r) => r.pathname === "/api/v1/insights/ledger/rules/preview").length;

    // Submit 1 -> preview_changed (automatically refreshes preview)
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForTimeout(200);
    const previewsAfter = fix.state.requests.filter((r) => r.pathname === "/api/v1/insights/ledger/rules/preview").length;
    assert.ok(previewsAfter > previewsBefore, "409 preview_changed must refresh the rule preview");
    // Submit 2 -> rule_exists (category: Transport)
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForFunction(() => document.querySelector(".ins-dialog")?.innerText.includes("Transport"), null, { timeout: 3000 });
    // Submit 3 -> rule_exists (flow: transfer)
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForFunction(() => document.querySelector(".ins-dialog")?.innerText.includes("transfer"), null, { timeout: 3000 });
    // Submit 4 -> a11-success
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), null, { timeout: 4000 });
    await page.waitForFunction(() => document.body.innerText.includes("S$389.50"), null, { timeout: 5000 });

    const catPosts = fix.state.requests.filter((r) => r.method === "POST" && r.pathname === "/api/v1/insights/ledger/transactions/93/category");
    const lastBody = JSON.parse(catPosts[catPosts.length - 1].postText);
    assert.equal(lastBody.category, "Dining");
    assert.equal(lastBody.rule, true);
    assert.equal(lastBody.preview, "b6007eb82d0cacd878b74ecd76f3ff6ddeadbe40467c2ec7d1e78f2e63b04d24");
    await assertClean("write:a11-categorise");
    await context.close();
  }

  // 4. Duplicate resolve (a12-success) & Subscription confirm (a13-success)
  {
    const fix = makeFixture({
      overlay: "base",
      stepQueue: [
        {
          method: "POST",
          path: "/api/v1/insights/ledger/transactions/116/duplicate",
          step: "a12-success/002",
          stickyAfter: { path: "/api/v1/insights/spending/personal", query: "month=2026-12", step: "a12-success/003" },
        },
        {
          method: "PUT",
          path: "/api/v1/insights/ledger/subscriptions/SIMPLY%20FITNESS",
          step: "a13-success/002",
          stickyAfter: { path: "/api/v1/insights/spending/personal", query: "month=2026-12", step: "a13-success/003" },
        },
      ],
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/spending/personal",
    });
    await page.waitForFunction(() => document.body.innerText.includes("Burnt Ends"), { timeout: 5000 });
    await page.locator(".ins-row", { hasText: "Burnt Ends" }).first().getByRole("button", { name: "Compare" }).click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    await page.locator(".ins-dialog").getByRole("button", { name: /Same purchase/i }).click();
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), { timeout: 4000 });

    const dupPost = fix.state.requests.find((r) => r.pathname === "/api/v1/insights/ledger/transactions/116/duplicate");
    assert.deepEqual(JSON.parse(dupPost.postText), {
      resolution: "same",
      expected_version: 1,
      original_expected_version: 1,
    });

    // Subscription confirm
    await page.getByRole("button", { name: "Confirm" }).click();
    await page.waitForFunction(() => document.body.innerText.includes("S$122.78"), { timeout: 5000 });
    const subPut = fix.state.requests.find((r) => r.method === "PUT" && r.pathname.includes("/subscriptions/"));
    assert.ok(subPut && subPut.rawQuery.includes("month=2026-12"), "Subscription PUT must carry month=2026-12");
    assert.deepEqual(JSON.parse(subPut.postText), { decision: "confirmed" });
    await assertClean("write:a12-a13");
    await context.close();
  }

  // 5. CSV Import: clean (a15-success), dirty (rejected_rows), unsupported (unknown_layout)
  {
    const fix = makeFixture({
      overlay: "base",
      expectedFailPaths: ["/api/v1/insights/ledger/imports/preview"],
      stepQueue: [
        { method: "POST", path: "/api/v1/insights/ledger/imports/preview", step: "browser-unsupported-csv/001" },
        { method: "POST", path: "/api/v1/insights/ledger/imports/preview", step: "browser-dirty-import/001" },
        { method: "POST", path: "/api/v1/insights/ledger/imports", step: "browser-dirty-import/002" },
        { method: "POST", path: "/api/v1/insights/ledger/imports/preview", step: "a15-success/002" },
        {
          method: "POST",
          path: "/api/v1/insights/ledger/imports",
          step: "a15-success/003",
          stickyAfter: { path: "/api/v1/insights/spending/personal", query: "month=2026-12", step: "a15-success/004" },
        },
      ],
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/spending/personal",
    });
    await page.waitForFunction(() => document.body.innerText.includes("Income recorded"), { timeout: 5000 });
    await page.getByRole("button", { name: "Import CSV" }).click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });

    const fileInput = page.locator('.ins-dialog input[type="file"]');

    // Unsupported layout (rows-only mode) -> shows columns found
    await fileInput.setInputFiles(path.join(FIXTURE_DIR, "requests/unsupported-format.csv"));
    await page.locator('.ins-dialog input[type="checkbox"]').uncheck();
    await page.locator(".ins-dialog").getByRole("button", { name: /Preview/i }).click();
    await page.waitForFunction(() => document.querySelector(".ins-dialog")?.innerText.includes("Posting Dt"), null, { timeout: 3000 });
    await page.locator(".ins-dialog").getByRole("button", { name: /Choose another file|Back|Try another/i }).click();

    // Dirty CSV with period -> rejected_rows notice
    await page.locator('.ins-dialog input[type="file"]').setInputFiles(path.join(FIXTURE_DIR, "requests/dbs-savings-dec.csv"));
    const periodCheck = page.locator('.ins-dialog input[type="checkbox"]');
    if (!(await periodCheck.isChecked())) await periodCheck.check();
    await page.locator('.ins-dialog input[name="period_from"]').fill("2026-12-24");
    await page.locator('.ins-dialog input[name="period_to"]').fill("2026-12-28");
    await page.locator(".ins-dialog").getByRole("button", { name: /Preview/i }).click();
    await page.waitForFunction(() => document.querySelector(".ins-dialog")?.innerText.includes("not recorded") || document.querySelector(".ins-dialog")?.innerText.includes("rejected"), null, { timeout: 3000 });
    await page.locator(".ins-dialog").getByRole("button", { name: /Import \d+ new|Confirm import/i }).click();
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), null, { timeout: 4000 });
    await page.waitForFunction(() => document.body.innerText.includes("not recorded"), null, { timeout: 3000 });

    // Clean CSV -> verified income S$7,200.00!
    await page.getByRole("button", { name: "Import CSV" }).click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    await page.locator('.ins-dialog input[type="file"]').setInputFiles(path.join(FIXTURE_DIR, "requests/dbs-savings-dec-clean.csv"));
    const periodCheck2 = page.locator('.ins-dialog input[type="checkbox"]');
    if (!(await periodCheck2.isChecked())) await periodCheck2.check();
    await page.locator('.ins-dialog input[name="period_from"]').fill("2026-12-24");
    await page.locator('.ins-dialog input[name="period_to"]').fill("2026-12-28");
    await page.locator(".ins-dialog").getByRole("button", { name: /Preview/i }).click();
    await page.waitForFunction(() => document.querySelector(".ins-dialog")?.innerText.includes("dbs-savings-dec-clean.csv"), null, { timeout: 3000 });
    await page.locator(".ins-dialog").getByRole("button", { name: /Import \d+ new|Confirm import/i }).click();
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), null, { timeout: 4000 });
    await page.waitForFunction(() => document.body.innerText.includes("S$7,200.00"), null, { timeout: 5000 });
    const afterText = await page.locator("main").innerText();
    assert.ok(afterText.includes("S$2,122.15"), "Clean import must update spent to S$2,122.15");
    assert.ok(!afterText.includes("Income recorded"), "Verified income must no longer say 'Income recorded'");

    await assertClean("write:a15-imports");
    await context.close();
  }

  // 6. Wealth manual balance (a17-success)
  {
    const fix = makeFixture({
      overlay: "base",
      stepQueue: [
        {
          method: "POST",
          path: "/api/v1/insights/wealth/balances",
          step: "a17-success/002",
          stickyAfter: { path: "/api/v1/insights/wealth", query: "ccy=SGD&range=12m&scope=all", step: "a17-success/003" },
        },
      ],
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/wealth",
    });
    await page.waitForFunction(() => document.body.innerText.includes("S$298,179.55"), { timeout: 5000 });
    await page.getByRole("button", { name: /Update CPF|Update.*balance/i }).first().click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    await page.locator('.ins-dialog input[inputmode="decimal"]').fill("52000.00");
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), { timeout: 4000 });
    await page.waitForFunction(() => document.body.innerText.includes("S$299,179.55"), { timeout: 5000 });
    const post = fix.state.requests.find((r) => r.method === "POST" && r.pathname === "/api/v1/insights/wealth/balances");
    assert.deepEqual(JSON.parse(post.postText), { holding_id: "cpf", amount: "52000.00", day: "2026-12-28" });
    await assertClean("write:a17-balance");
    await context.close();
  }

  // 7. Wealth Set price (a18-success on partial-qqq)
  {
    const fix = makeFixture({
      overlay: "partial-qqq",
      stepQueue: [
        {
          method: "POST",
          path: "/api/v1/insights/wealth/prices",
          overlay: "partial-qqq",
          step: "a18-success/002",
          stickyAfter: { overlay: "partial-qqq", path: "/api/v1/insights/wealth", query: "ccy=SGD&range=12m&scope=all", step: "a18-success/003" },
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
    await page.waitForFunction(() => !document.querySelector(".ins-dialog"), { timeout: 4000 });
    await page.waitForFunction(() => document.body.innerText.includes("S$298,179.55"), { timeout: 5000 });
    const post = fix.state.requests.find((r) => r.method === "POST" && r.pathname === "/api/v1/insights/wealth/prices");
    assert.deepEqual(JSON.parse(post.postText), { holding_id: "qqq", price: "677.26", day: "2026-12-28" });
    await assertClean("write:a18-price");
    await context.close();
  }
}

// ---- SUITE 8: Access loss, gone, token replacement & late responses (§5.1, §6.3) ----
async function runAccessLossAndRacesSuite(browser) {
  console.log("Suite 8: Access loss, gone, token replacement & late responses");

  // 1. gone (404 without code) removes all Insights UI & CSS immediately
  {
    const fix = makeFixture({
      overlay: "base",
      expectedFailPaths: ["/api/v1/insights/activity", "/api/v1/insights/sources"],
    });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1440, height: 900 });
    await page.waitForFunction(() => document.body.innerText.includes("US$488.29"), null, { timeout: 5000 });
    fix.state.gone = true;
    await page.evaluate(() => { location.hash = "#/insights/activity"; });
    await page.waitForSelector("header.page-title h1", { timeout: 5000 });
    assert.equal(await page.locator(".ins-page").count(), 0, "gone must unmount Insights page");
    assert.equal(await page.locator('link[href*="/api/v1/modules/a/"]').count(), 0, "gone must remove private stylesheet");
    await assertClean("race:gone");
    await context.close();
  }

  // 2. Sign-out while on Personal with search text + held write -> Back restores nothing & late write does nothing
  {
    const fix = makeFixture({
      overlay: "base",
      stepQueue: [
        { method: "POST", path: "/api/v1/insights/ledger/transactions", step: "a09-success/002", hold: true },
      ],
    });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/spending/personal",
    });
    await page.waitForFunction(() => document.body.innerText.includes("S$2,066.25"), { timeout: 5000 });
    await page.locator('input[type="search"]').fill("Secret Merchant");

    // Start a write that stays in flight
    await page.getByRole("button", { name: "Add transaction" }).click();
    await page.waitForSelector(".ins-dialog", { timeout: 3000 });
    await page.locator(".ins-dialog input").first().fill("Toast Box");
    await page.locator('.ins-dialog input[inputmode="decimal"]').first().fill("6.40");
    await page.locator('.ins-dialog button[type="submit"]').click();
    await page.waitForTimeout(100);

    // Close dialog via Sign out button in Gateway menu
    await page.keyboard.press("Escape");
    await page.locator("details.menu summary").click();
    await page.getByRole("button", { name: /Sign out/i }).click();
    await page.waitForSelector('input[type="password"], form', { timeout: 5000 });

    // Release the held write after sign-out — nothing should mount or change
    fix.releaseHeld();
    await page.waitForTimeout(200);
    assert.equal(await page.locator(".ins-page").count(), 0, "Late write after sign-out must not mount Insights");

    // Browser Back must restore no Insights content and no search text
    await page.goBack();
    await page.waitForTimeout(200);
    const bodyText = await page.locator("body").innerText();
    assert.ok(!bodyText.includes("Secret Merchant") && !bodyText.includes("S$2,066.25"), "Back after sign-out must restore nothing");
    await assertClean("race:signout-back");
    await context.close();
  }

  // 3. Token replacement (owner -> non-owner admin) tears down Insights cleanly
  {
    const fix = makeFixture({ overlay: "base" });
    const { context, page, assertClean } = await openApp(browser, fix, {
      width: 1440,
      height: 900,
      hash: "#/insights/spending/personal",
    });
    await page.waitForFunction(() => document.body.innerText.includes("S$2,066.25"), { timeout: 5000 });

    // Sign out and sign in with non-owner token (M1 returns empty-modules)
    fix.state.moduleMode = "empty-modules";
    await page.locator("details.menu summary").click();
    await page.getByRole("button", { name: /Sign out/i }).click();
    await page.waitForSelector('input[type="password"], input[type="text"]', { timeout: 5000 });
    await page.locator('input[type="password"], input[type="text"]').first().fill("admin-non-owner-token");
    await page.locator('button[type="submit"]').click();
    await page.waitForSelector("header.page-title h1", { timeout: 5000 });
    assert.equal(await page.locator(".ins-page").count(), 0, "Non-owner must not see Insights");
    assert.equal(await page.locator('link[href*="/api/v1/modules/a/"]').count(), 0, "Non-owner must have zero private CSS");
    await assertClean("race:token-replacement");
    await context.close();
  }

  // 4. Response delayed past a route change is discarded
  {
    const fix = makeFixture({ overlay: "base", holdToday: true });
    const { context, page, assertClean } = await openApp(browser, fix, { width: 1440, height: 900 });
    await page.waitForSelector('.ins-page[aria-busy="true"]', { timeout: 5000 });
    await page.evaluate(() => { location.hash = "#/insights/activity"; });
    await page.waitForFunction(() => document.querySelector(".ins-page h1")?.textContent === "Activity", null, { timeout: 5000 });
    await page.waitForFunction(() => document.body.innerText.includes("94"), null, { timeout: 5000 });
    // Release late /today response — Activity must stay intact
    fix.releaseHeld();
    await page.waitForTimeout(200);
    assert.equal(await page.locator(".ins-page h1").textContent(), "Activity");
    await assertClean("race:late-response");
    await context.close();
  }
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
    console.log("All Penatia Insights browser suites passed.");
  } finally {
    await browser.close();
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
