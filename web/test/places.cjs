// Comprehensive Playwright browser suite for penatia#18 (Locations web).
// Run after `npm run build` with Playwright on NODE_PATH.
// Uses strict §8.1 manifest replay for base scenarios plus targeted fault/clock/overlay suites.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { chromium } = require("playwright");
const { createWorld, T, KNOWN_SINCE, SGT } = require("./fixtures/places/engine.cjs");
const { canonicalQuery, loadManifest, lookupResponse, verifyContractCheckValues } = require("./fixtures/places/manifest.cjs");

const DIST_DIR = path.join(__dirname, "../dist");
const FIXTURE_ORIGIN = "https://fixture.invalid";
const SHOTS_DIR = process.argv[2] || "/home/tony/.cache/penatia-swarm/shots-18";

async function launchBrowser() {
  const channel = process.env.PLAYWRIGHT_CHANNEL;
  if (channel) return chromium.launch({ channel, headless: true });
  try {
    return await chromium.launch({ channel: "chrome", headless: true });
  } catch {
    return chromium.launch({ headless: true });
  }
}

/**
 * Strict Contract §8.1 manifest-backed replayer.
 * Serves exact recorded manifest entries by (overlay, role, method, path, canonicalQuery, step).
 * Fails immediately on any unrecorded Contract C request (never rewrites windows/limits).
 */
function makeManifestHarness(overlay = "base", role = "admin", opts = {}) {
  const manifest = loadManifest();
  const worldFallback = createWorld(overlay, role); // Only for legacy non-Contract-C device telemetry & provisioning
  const requests = [];
  const externalRequests = [];
  const unrecordedRequests = [];
  const expectedFailedUrls = new Set(opts.allowFailurePaths || []);
  const stepQueue = [...(opts.steps || [])];

  async function routeHandler(route) {
    const req = route.request();
    const url = new URL(req.url());
    if (url.origin !== FIXTURE_ORIGIN) {
      externalRequests.push(req.url());
      return route.abort();
    }
    const pathname = url.pathname;
    if (!pathname.startsWith("/api/")) {
      const rel = pathname === "/" ? "index.html" : pathname.slice(1);
      const fullPath = path.join(DIST_DIR, rel);
      if (!fs.existsSync(fullPath)) return route.abort();
      return route.fulfill({ path: fullPath });
    }

    const method = req.method();
    const queryStr = canonicalQuery(url.searchParams);
    const queryObj = Object.fromEntries(url.searchParams.entries());
    const postBody = method === "POST" ? req.postDataJSON() : null;
    requests.push({ method, pathname, query: queryObj, canonicalQuery: queryStr, body: postBody });

    const reply = (res) => route.fulfill({ status: res.status, json: res.json });

    if (pathname === "/api/v1/provisioning") {
      return reply({ status: 200, json: { discovered: [], paired: [] } });
    }
    if (pathname === "/api/v1/audit") {
      return reply({ status: 200, json: { audit: [] } });
    }
    const devTelemMatch = /^\/api\/v1\/devices\/(\d+)\/telemetry$/.exec(pathname);
    if (devTelemMatch) {
      return reply(worldFallback.handleDeviceTelemetry(Number(devTelemMatch[1]), queryObj));
    }

    // Strict manifest lookup for all Contract C + base locations/devices endpoints!
    let step = "";
    if (method === "POST" && stepQueue.length > 0) {
      step = stepQueue.shift();
    }
    try {
      const found = lookupResponse(manifest, { overlay, role, method, path: pathname, query: queryStr, step });
      if (method === "POST") {
        assert.equal(req.headers()["content-type"], found.entry.request.content_type, `POST content-type mismatch on ${step}`);
        assert.deepEqual(postBody, found.entry.request.body, `POST body mismatch on ${step}`);
      }
      return reply({ status: found.status, json: found.json });
    } catch (err) {
      unrecordedRequests.push(`${method} ${pathname}?${queryStr} (overlay=${overlay}, role=${role}, step=${step}): ${err.message}`);
      return reply({ status: 500, json: { error: `UNRECORDED_MANIFEST_REQUEST: ${method} ${pathname}?${queryStr}` } });
    }
  }

  return { manifest, requests, externalRequests, unrecordedRequests, expectedFailedUrls, routeHandler };
}

/**
 * Dynamic fixture harness for fault injection, clock/delay tests, multi-step mutations,
 * and overlays whose dynamic interactions aren't static GET snapshots.
 */
function makeDynamicHarness(overlay = "base", role = "admin", opts = {}) {
  const world = createWorld(overlay, role);
  const requests = [];
  const externalRequests = [];
  const expectedFailedUrls = new Set(opts.allowFailurePaths || []);

  async function routeHandler(route) {
    const req = route.request();
    const url = new URL(req.url());
    if (url.origin !== FIXTURE_ORIGIN) {
      externalRequests.push(req.url());
      return route.abort();
    }
    const pathname = url.pathname;
    if (!pathname.startsWith("/api/")) {
      const rel = pathname === "/" ? "index.html" : pathname.slice(1);
      const fullPath = path.join(DIST_DIR, rel);
      if (!fs.existsSync(fullPath)) return route.abort();
      return route.fulfill({ path: fullPath });
    }

    const queryObj = Object.fromEntries(url.searchParams.entries());
    const method = req.method();
    const postBody = method === "POST" ? req.postDataJSON() : null;
    const rec = { method, pathname, query: queryObj, canonicalQuery: canonicalQuery(url.searchParams), body: postBody };
    requests.push(rec);

    const reply = (res) => route.fulfill({ status: res.status, json: res.json });

    if (opts.onRequest) {
      const custom = await opts.onRequest(rec, world);
      if (custom) return reply(custom);
    }

    if (pathname === "/api/v1/provisioning") {
      return reply({ status: 200, json: { discovered: [], paired: [] } });
    }
    if (pathname === "/api/v1/devices") {
      return reply(world.getDevices());
    }
    if (pathname === "/api/v1/locations") {
      if (method === "GET") return reply(world.getLocations(role));
      return reply(world.handleCatalogWrite(postBody, role));
    }
    if (pathname === "/api/v1/locations/placements") {
      if (opts.forcePreHistoryFrom && queryObj.place) queryObj.from = String(opts.forcePreHistoryFrom);
      if (opts.forceWindowFrom && queryObj.device_id) queryObj.from = String(opts.forceWindowFrom);
      return reply(world.handlePlacements(queryObj, role));
    }
    if (pathname === "/api/v1/locations/telemetry") {
      if (opts.forcePreHistoryFrom && queryObj.from && !queryObj.at) queryObj.from = String(opts.forcePreHistoryFrom);
      if (opts.forceWindowFrom && queryObj.from && !queryObj.at) queryObj.from = String(opts.forceWindowFrom);
      return reply(world.handleTelemetry(queryObj, role));
    }
    if (pathname === "/api/v1/locations/audit") {
      if (opts.auditPageLimit && (queryObj.after === "0" || queryObj.before)) {
        queryObj.limit = String(opts.auditPageLimit);
      }
      return reply(world.handleAudit(queryObj, role));
    }
    const measMatch = /^\/api\/v1\/devices\/(\d+)\/measurements$/.exec(pathname);
    if (measMatch) return reply(world.handleMeasurements(Number(measMatch[1]), queryObj));
    const devTelemMatch = /^\/api\/v1\/devices\/(\d+)\/telemetry$/.exec(pathname);
    if (devTelemMatch) return reply(world.handleDeviceTelemetry(Number(devTelemMatch[1]), queryObj));
    if (pathname === "/api/v1/audit") return reply({ status: 200, json: { audit: [] } });
    return reply({ status: 404, json: { error: "not found" } });
  }

  return { world, requests, externalRequests, expectedFailedUrls, routeHandler };
}

async function openContext(
  browser,
  harness,
  { width = 1440, height = 900, colorScheme = "dark", plantLegacyStorage = false, runningClock = false, fixedTime = T } = {},
) {
  const context = await browser.newContext({
    viewport: { width, height },
    colorScheme,
    reducedMotion: "reduce",
    timezoneId: "Asia/Singapore",
    locale: "en-GB",
  });
  const page = await context.newPage();
  page.setDefaultTimeout(20_000);
  if (runningClock) {
    await page.clock.install({ time: fixedTime });
  } else {
    await page.clock.setFixedTime(fixedTime);
  }

  const consoleErrors = [];
  const pageErrors = [];
  const unexpectedFailures = [];

  page.on("pageerror", (e) => pageErrors.push(e.message));
  page.on("console", (msg) => {
    if (msg.type() === "error") {
      const text = msg.text();
      if (harness.expectedFailedUrls.size > 0 && /status of (403|404|409|500|503)/.test(text)) return;
      consoleErrors.push(text);
    }
  });
  page.on("response", (res) => {
    if (res.status() >= 400) {
      const p = new URL(res.url()).pathname;
      if (!harness.expectedFailedUrls.has(p)) {
        unexpectedFailures.push(`${res.status()} ${res.url()}`);
      }
    }
  });

  await page.route("**/*", harness.routeHandler);
  await page.addInitScript((plant) => {
    localStorage.setItem("penatia.token", "fixture-token");
    if (plant) {
      sessionStorage.setItem("penatia.locations.filter", "room-2");
      sessionStorage.setItem("penatia.locations.grouped", "1");
      sessionStorage.setItem("unrelated.keep", "preserved");
    }
  }, plantLegacyStorage);

  const assertClean = (label) => {
    assert.deepEqual(harness.externalRequests, [], `${label}: external requests must be empty`);
    if (harness.unrecordedRequests) {
      assert.deepEqual(harness.unrecordedRequests, [], `${label}: unrecorded manifest requests`);
    }
    assert.deepEqual(pageErrors, [], `${label}: page errors must be empty`);
    assert.deepEqual(consoleErrors, [], `${label}: console errors must be empty`);
    assert.deepEqual(unexpectedFailures, [], `${label}: unexpected failed HTTP responses`);
  };

  return { context, page, assertClean };
}

async function runSuite() {
  verifyContractCheckValues();
  fs.mkdirSync(SHOTS_DIR, { recursive: true });
  const browser = await launchBrowser();
  const passedCases = [];
  const runCase = async (name, fn) => {
    await fn();
    passedCases.push(name);
  };

  try {
    // 1. Verify §8.1 manifest lookup including 409 conflict & repeat-POST entries
    await runCase("manifest-contract-check", async () => {
      const m = loadManifest();
      const baseAdminLoc = lookupResponse(m, { overlay: "base", role: "admin", method: "GET", path: "/api/v1/locations", query: "", step: "" });
      assert.equal(baseAdminLoc.json.revision, 12);
      const baseReaderLoc = lookupResponse(m, { overlay: "base", role: "reader", method: "GET", path: "/api/v1/locations", query: "", step: "" });
      assert.equal(baseReaderLoc.json.can_manage, false);
      assert.equal(baseReaderLoc.json.rooms.length, 3);
      const c1 = lookupResponse(m, { overlay: "move-nas", role: "admin", method: "POST", path: "/api/v1/locations", query: "", step: "conflict/001" });
      assert.equal(c1.status, 409);
      const c2 = lookupResponse(m, { overlay: "move-nas", role: "admin", method: "POST", path: "/api/v1/locations", query: "", step: "conflict/002" });
      assert.equal(c2.status, 200);
      const c3 = lookupResponse(m, { overlay: "move-nas", role: "admin", method: "POST", path: "/api/v1/locations", query: "", step: "conflict/003" });
      assert.equal(c3.status, 409);
    });

    // 2. Strict §8.1 Manifest Replay: Base map, Find, Studio, Living room, Home exact peaks, Inspector keyboard, 1h 13-instants, query round-trips
    await runCase("strict-manifest-base-walkthrough", async () => {
      const h = makeManifestHarness("base", "admin");
      const { context, page, assertClean } = await openContext(browser, h, {
        width: 1440,
        height: 900,
        colorScheme: "dark",
        plantLegacyStorage: true,
      });

      await page.goto(`${FIXTURE_ORIGIN}/#/locations`);
      await page.getByText("6 of 7 placed").waitFor();
      await page.getByText("1 of 4 rooms with current climate data").waitFor();
      await page.locator('[data-tile-state="loaded"]').first().waitFor();
      await page.getByText(/24h bucket avg/).first().waitFor();

      // Legacy sessionStorage cleanup
      const storageState = await page.evaluate(() => ({
        filter: sessionStorage.getItem("penatia.locations.filter"),
        grouped: sessionStorage.getItem("penatia.locations.grouped"),
        unrelated: sessionStorage.getItem("unrelated.keep"),
      }));
      assert.equal(storageState.filter, null);
      assert.equal(storageState.grouped, null);
      assert.equal(storageState.unrelated, "preserved");

      // Find: L2 single Escape with text, Enter opens NAS
      await page.getByRole("button", { name: "Find a place or device" }).click();
      const findDlg = page.getByRole("dialog");
      const searchBox = findDlg.getByRole("searchbox");
      await searchBox.fill("nas");
      await page.keyboard.press("Escape");
      await findDlg.waitFor({ state: "hidden" });

      await page.getByRole("button", { name: "Find a place or device" }).click();
      await page.getByRole("dialog").getByRole("searchbox").fill("nas");
      await page.keyboard.press("Enter");
      await page.waitForFunction(() => location.hash.startsWith("#/devices/5"));
      await page.locator("h1", { hasText: "NAS" }).waitFor();
      // Default 24h place link carries metric=CPU and opens 24h range on device page (A12)
      assert.equal(await page.evaluate(() => location.hash), "#/devices/5?metric=CPU");
      await page.getByText("Placed 26 Dec, 11:34").waitFor();
      await page.locator(".plc-neighbours").getByText("zspace-t2").waitFor();
      // C3 table includes Endpoint column (A7)
      await page.locator(".plc-place-strip details summary").click();
      await page.locator(".plc-place-strip table th", { hasText: "Endpoint" }).waitFor();
      await page.screenshot({ path: path.join(SHOTS_DIR, "places-device-1440-dark.png"), fullPage: true });

      // Navigate to Studio via breadcrumb
      await page.locator('.plc-crumbs a', { hasText: "Studio" }).click();
      await page.locator("h1", { hasText: "Studio" }).waitFor();
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      await page.getByText("3 of 3 devices here report CPU").waitFor();
      await page.locator(".plc-extreme").first().getByText("24%").waitFor();
      await page.locator(".plc-extreme").first().getByText("zspace-t2").waitFor();
      // Assert Changes here C5 request intercepted with limit=4&place=1/2
      assert.ok(
        h.requests.some((r) => r.pathname === "/api/v1/locations/audit" && r.query.limit === "4" && r.query.place === "1/2"),
        "Changes here must call GET /api/v1/locations/audit?limit=4&place=1/2",
      );

      // Open Moment Inspector (25 ascending instants) + keyboard navigation + Temp unsupported on host (A5)
      await page.getByRole("button", { name: "Compare readings" }).click();
      const inspDlg = page.getByRole("dialog");
      await inspDlg.getByText("Each device's last reading at or before this moment.").waitFor();
      await inspDlg.getByText(/3 of 3 devices here report CPU/).waitFor();
      await inspDlg.locator('[data-device-id="2"]').getByText(/24%/).first().waitFor();
      await inspDlg.locator('[data-device-id="2"]').getByText(/09:12, 0 min before/).first().waitFor();

      const ptReq24 = h.requests.find((r) => r.pathname === "/api/v1/locations/telemetry" && r.query.at && r.query.at.split(",").length === 25);
      assert.ok(ptReq24, "24h Inspector must send 25-instant C2 point request");
      const instants24 = ptReq24.query.at.split(",").map(Number);
      for (let i = 1; i < instants24.length; i++) assert.ok(instants24[i] > instants24[i - 1], "25 instants must be strictly ascending");

      // Keyboard: ArrowLeft, Home, End update displayed time
      const timeAtEnd = await inspDlg.locator("#plc-moment-time").innerText();
      await page.keyboard.press("ArrowLeft");
      const timeAfterLeft = await inspDlg.locator("#plc-moment-time").innerText();
      assert.notEqual(timeAfterLeft, timeAtEnd, "ArrowLeft must step to earlier moment");
      await page.keyboard.press("Home");
      const timeAtHome = await inspDlg.locator("#plc-moment-time").innerText();
      assert.notEqual(timeAtHome, timeAfterLeft, "Home must jump to oldest moment");
      await page.keyboard.press("End");
      assert.equal(await inspDlg.locator("#plc-moment-time").innerText(), timeAtEnd, "End must return to latest moment");

      // Selecting Temp in Studio MUST show "Not measured by this device" on NAS (A5)
      await inspDlg.getByRole("button", { name: "Temp", exact: true }).click();
      await inspDlg.getByText(/0 of 3 devices here report Temperature/).waitFor();
      await inspDlg.locator('[data-device-id="5"]').getByText("Not measured by this device").waitFor();
      await inspDlg.getByRole("button", { name: "CPU", exact: true }).click();

      await page.screenshot({ path: path.join(SHOTS_DIR, "places-inspector-1440-dark.png") });
      await page.keyboard.press("Escape");
      await inspDlg.waitFor({ state: "hidden" });

      // 1h view on Studio: verify 13 ascending instants in Inspector
      await page.locator('.plc-host-history').getByRole("button", { name: "1h", exact: true }).click();
      await page.locator('.plc-host-history[data-state="loaded"][data-hours="1"]').waitFor();
      await page.getByRole("button", { name: "Compare readings" }).click();
      await page.getByRole("dialog").getByText(/3 of 3 devices here report CPU/).waitFor();
      const ptReq1 = h.requests.find((r) => r.pathname === "/api/v1/locations/telemetry" && r.query.at && r.query.at.split(",").length === 13);
      assert.ok(ptReq1, "1h Inspector must send 13-instant C2 point request");
      const instants1 = ptReq1.query.at.split(",").map(Number);
      for (let i = 1; i < instants1.length; i++) assert.ok(instants1[i] > instants1[i - 1], "13 instants must be strictly ascending");
      await page.keyboard.press("Escape");

      // Living room: 0 of 1 CPU coverage, 14 populated buckets, 10 Outside placement, "from 20:14", 13 of 25 moments inside, Daikin CPU unsupported
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/3`);
      await page.locator("h1", { hasText: "Living room" }).waitFor();
      await page.locator('.plc-climate-history[data-state="loaded"]').waitFor();
      await page.getByText("0 of 1 devices here report CPU").waitFor();
      await page.locator(".plc-climate-history details summary").click();
      const lrTable = page.locator(".plc-climate-history table");
      await lrTable.getByText(/from 20:14/).first().waitFor();
      assert.equal(await lrTable.locator("tbody").getByText("Outside placement").count(), 10, "Living room 24h must have 10 Outside placement buckets");
      assert.equal(await lrTable.locator("tbody").getByText(/Average during/).count(), 14, "Living room 24h must have 14 populated buckets");

      await page.getByRole("button", { name: "Compare readings" }).click();
      const lrDlg = page.getByRole("dialog");
      await lrDlg.getByRole("button", { name: "CPU", exact: true }).click();
      await lrDlg.getByText("0 of 1 devices here report CPU").waitFor();
      await lrDlg.locator('[data-device-id="7"]').getByText("Not measured by this device").waitFor();
      // Step across all 25 moments via slider and count inside moments in rendered UI!
      let lrInsideCount = 0;
      const lrSlider = lrDlg.getByRole("slider", { name: "Moment time" });
      for (let i = 0; i < 25; i++) {
        await lrSlider.fill(String(i));
        const cov = await lrDlg.locator("#plc-moment-coverage").innerText();
        if (cov.includes("0 of 1 devices here report CPU")) lrInsideCount++;
      }
      assert.equal(lrInsideCount, 13, "Living room sensor must be inside at 13 of 25 moments in UI");
      await page.keyboard.press("Escape");

      // Study 24h: Mac mini not listed in roster or history
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/1`);
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      assert.equal(await page.locator(".plc-roster").getByText("Mac mini").count(), 0);
      assert.equal(await page.locator(".plc-host-history").getByText("Mac mini").count(), 0);

      // Home site: opening 00:12 peak MUST send exact single-instant point request (A1)
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1`);
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      const peak0012 = page.locator(".plc-peak", { hasText: "00:12" }).first();
      await peak0012.waitFor();
      await peak0012.click();
      await page.getByRole("dialog").locator("#plc-moment-time").getByText(/00:12/).waitFor();
      const exactPeakReq = h.requests.find(
        (r) => r.pathname === "/api/v1/locations/telemetry" && r.query.place === "1" && r.query.at === String(T - 540 * 60_000),
      );
      assert.ok(exactPeakReq, "Opening 00:12 peak must issue exact single-instant C2 point request");
      await page.keyboard.press("Escape");

      // Disk ratio request check
      await page.locator(".plc-host-history").getByRole("button", { name: "Disk", exact: true }).click();
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      assert.ok(
        h.requests.some((r) => r.pathname === "/api/v1/locations/telemetry" && r.query.ratios === "x.host.disk-used:x.host.disk-total"),
        "Disk must be requested as ratio x.host.disk-used:x.host.disk-total",
      );

      // Query state: direct link #/devices/4?hours=1&metric=RAM survives reload, host= dropped
      await page.goto(`${FIXTURE_ORIGIN}/#/devices/4?hours=1&metric=RAM&host=5`);
      await page.locator("h1", { hasText: "Mac mini" }).waitFor();
      assert.equal(await page.evaluate(() => location.hash), "#/devices/4?hours=1&metric=RAM");
      await page.reload();
      await page.locator("h1", { hasText: "Mac mini" }).waitFor();
      assert.equal(await page.evaluate(() => location.hash), "#/devices/4?hours=1&metric=RAM");
      // Removing hours=1 while keeping metric=RAM switches to 24h without reload (A12)
      await page.evaluate(() => { location.hash = "#/devices/4?metric=RAM"; });
      await page.locator('button[aria-pressed="true"]', { hasText: "24 h" }).waitFor();
      // Scoped Overview screenshot
      await page.goto(`${FIXTURE_ORIGIN}/#/devices?at=1/2`);
      await page.getByText("3 of 7 devices · Home › Studio").waitFor();
      await page.screenshot({ path: path.join(SHOTS_DIR, "places-overview-scoped-1440-dark.png"), fullPage: true });

      assertClean("strict-manifest-base");
      await context.close();
    });

    // 3. BLOCKING #1 / A1: Running clock + 1.5s delayed C2 point response + off-grid stepping + missing exact moment
    await runCase("blocking-inspector-slow-link-and-offgrid", async () => {
      let pointGridCalls = 0;
      let forceEmptyExact = false;
      const h = makeDynamicHarness("base", "admin", {
        onRequest: async (rec, world) => {
          if (rec.pathname === "/api/v1/locations/telemetry" && rec.query.at) {
            const count = rec.query.at.split(",").length;
            if (count > 1) {
              pointGridCalls++;
              // Simulate 1.5s network latency using real timer while virtual clock ticks!
              await new Promise((r) => setTimeout(r, 1500));
            } else if (forceEmptyExact) {
              return { status: 200, json: { mode: "points", format: "compact-v1", place: rec.query.place, moments: [], next_after_device: null } };
            }
          }
          return null;
        },
      });
      const { context, page, assertClean } = await openContext(browser, h, { runningClock: true });
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      await page.getByRole("button", { name: "Compare readings" }).click();
      const dlg = page.getByRole("dialog");

      // Advance running clock by 1s every 300ms over 6 ticks while 1.5s request is in flight!
      for (let t = 0; t < 6; t++) {
        await page.waitForTimeout(350);
        await page.clock.fastForward(1000);
      }
      // Rows MUST load and ONLY 1 grid point request was sent (old code sent 6+ and never loaded!)
      await dlg.locator('[data-device-id="2"]').getByText(/24%/).first().waitFor();
      assert.equal(pointGridCalls, 1, `Inspector must send exactly 1 grid request over 6s, got ${pointGridCalls}`);

      // Step to an earlier moment, advance clock 60s -> selected timestamp must NOT drift (A1)!
      await dlg.getByRole("button", { name: "Earlier moment" }).click();
      const chosenTime = await dlg.locator("#plc-moment-time").innerText();
      assert.match(chosenTime, /08:12/);
      await page.clock.fastForward(60_000);
      assert.equal(await dlg.locator("#plc-moment-time").innerText(), chosenTime, "Selected moment must not drift with wall clock");
      await page.keyboard.press("Escape");

      // Off-grid stepping: click 10:00-11:00 bucket (ends at 11:00, between 10:12 and 11:12) -> Later MUST land on 11:12, NOT 12:12 (A1)
      await page.locator('.plc-host-history rect[data-bucket-index="1"]').click();
      const offDlg = page.getByRole("dialog");
      await offDlg.locator("#plc-moment-time").getByText(/11:00|12:00/).waitFor();
      const offText = await offDlg.locator("#plc-moment-time").innerText();
      await offDlg.getByRole("button", { name: "Later moment" }).click();
      const laterText = await offDlg.locator("#plc-moment-time").innerText();
      // Clock was fast-forwarded 60s above, so grid instants are :13; Later from 12:00 MUST land on 12:13 (same hour, never skipping an hour!)
      const offHour = Number(offText.match(/(\d{2}):00/)?.[1]);
      const laterHour = Number(laterText.match(/(\d{2}):\d{2}/)?.[1]);
      assert.equal(laterHour, offHour, `Later from ${offText} must land in hour ${offHour}, got ${laterText}`);
      await page.keyboard.press("Escape");

      // Missing exact moment in response must show explicit unavailable state (never fallback to moments[0], A1)
      forceEmptyExact = true;
      await page.locator(".plc-peak").first().click();
      await page.getByRole("dialog").getByText("Readings for this moment are unavailable.").waitFor();
      await page.keyboard.press("Escape");

      assertClean("blocking-inspector-slow");
      await context.close();
    });

    // 4. REQUIRED #2, #3 / A3: Failing C2 503 + Delayed 24h->1h switch + Unresolved Overview scope + External move poll
    await runCase("honest-loading-error-stale-and-scope", async () => {
      // 4a. C2 503 on PlacePage and PlaceIndex -> "Readings could not be loaded." + Retry, NO "No host readings"
      let failC2 = true;
      const h = makeDynamicHarness("base", "admin", {
        allowFailurePaths: ["/api/v1/locations/telemetry"],
        onRequest: async (rec) => {
          if (failC2 && rec.pathname === "/api/v1/locations/telemetry") {
            return { status: 503, json: { error: "unavailable" } };
          }
          return null;
        },
      });
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/locations`);
      await page.getByText("Readings could not be loaded.").first().waitFor();
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await page.locator('.plc-host-history[data-state="error"]').waitFor();
      await page.locator(".plc-host-history").getByText("Readings could not be loaded.").waitFor();
      assert.equal(await page.locator(".plc-host-history").getByText("No host readings").count(), 0, "Failed C2 must not claim No host readings");
      assert.equal(await page.getByText("unavailable", { exact: true }).count(), 0, "Must not show raw server message");
      // Click Retry after C2 recovers
      failC2 = false;
      await page.locator(".plc-host-history").getByRole("button", { name: "Retry" }).click();
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      await page.locator(".plc-peaks").getByText("NAS").first().waitFor();
      assertClean("c2-503-recovery");
      await context.close();

      // 4b. Delayed 24h -> 1h switch on offline-nas: NEVER show 24h 34.1% peak under 1h heading!
      let release1h;
      const wait1h = new Promise((r) => { release1h = r; });
      const hSlow = makeDynamicHarness("offline-nas", "admin", {
        onRequest: async (rec) => {
          if (rec.pathname === "/api/v1/locations/telemetry" && rec.query.buckets === "12") {
            await wait1h;
          }
          return null;
        },
      });
      const s2 = await openContext(browser, hSlow);
      await s2.page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await s2.page.locator('.plc-host-history[data-state="loaded"][data-hours="24"]').waitFor();
      await s2.page.locator(".plc-peaks").getByText(/34\.1%/).waitFor();
      await s2.page.locator(".plc-host-history").getByRole("button", { name: "1h", exact: true }).click();
      // While 1h is in flight: must be loading and show ZERO 24h peaks!
      await s2.page.locator('.plc-host-history[data-state="loading"][data-hours="1"]').waitFor();
      assert.equal(await s2.page.locator(".plc-peaks").count(), 0, "Stale 24h peaks must not appear while 1h is loading");
      release1h();
      await s2.page.locator('.plc-host-history[data-state="loaded"][data-hours="1"]').waitFor();
      assert.equal(await s2.page.locator(".plc-peaks").getByText("NAS").count(), 0, "offline-nas must have 0 NAS peaks in 1h");
      s2.assertClean("slow-window-switch");
      await s2.context.close();

      // 4c. Unresolved Overview scope when catalogue fails -> NEVER show all 7 fleet devices (A3)
      const hCatFail = makeDynamicHarness("catalog-fail", "admin", { allowFailurePaths: ["/api/v1/locations"] });
      const s3 = await openContext(browser, hCatFail);
      await s3.page.goto(`${FIXTURE_ORIGIN}/#/devices?at=1/2`);
      await s3.page.getByText("Locations could not be loaded for this scope.").waitFor();
      assert.equal(await s3.page.locator(".tile").count(), 0, "Failed catalogue must not render full fleet under a scoped Overview");
      s3.assertClean("scoped-overview-catalog-fail");
      await s3.context.close();

      // 4d. External move + visibility poll reloads Studio roster AND history (A3)
      const hExt = makeDynamicHarness("base", "admin");
      const s4 = await openContext(browser, hExt);
      await s4.page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await s4.page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      await s4.page.locator(".plc-roster").getByText("NAS").first().waitFor();
      const bucketCallsBefore = hExt.requests.filter((r) => r.pathname === "/api/v1/locations/telemetry" && !r.query.at).length;
      // Another client moves NAS out of Studio to Study at revision 13
      hExt.world.handleCatalogWrite({ op: "place_many", revision: 12, placements: [{ device_id: 5, site_id: 1, room_id: 1 }] }, "admin");
      await s4.page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
      await s4.page.waitForFunction(
        () => !document.querySelector(".plc-roster")?.textContent?.includes("NAS"),
      );
      await s4.page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      const bucketCallsAfter = hExt.requests.filter((r) => r.pathname === "/api/v1/locations/telemetry" && !r.query.at).length;
      assert.ok(bucketCallsAfter > bucketCallsBefore, "External move poll must invalidate and refetch PlacePage C2 buckets");
      s4.assertClean("external-move-invalidation");
      await s4.context.close();
    });

    // 5. BLOCKING A4 & F8: Revision pinning on open local dialog + 409 conflict notice inside <main> (no top-bar shift)
    await runCase("blocking-concurrent-edit-and-409-ux", async () => {
      // 5a. Concurrent edit while Move dialog is open: dialog blocks save instead of silently sending newer revision (A4)
      const h1 = makeDynamicHarness("base", "admin");
      const s1 = await openContext(browser, h1);
      await s1.page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await s1.page.locator("h1", { hasText: "Studio" }).waitFor();
      await s1.page.getByRole("button", { name: "Move for NAS" }).click();
      const dlg1 = s1.page.getByRole("dialog");
      // External move happens at revision 12 -> 13 and visibility poll refreshes catalog
      h1.world.handleCatalogWrite({ op: "place_many", revision: 12, placements: [{ device_id: 5, site_id: 1, room_id: 1 }] }, "admin");
      await s1.page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
      await dlg1.getByText(/Locations changed while this form was open/).waitFor();
      assert.equal(await dlg1.getByRole("button", { name: "Save" }).isDisabled(), true, "Save must disable after concurrent move");
      await dlg1.getByRole("button", { name: "Cancel" }).click();
      s1.assertClean("concurrent-move-pin");
      await s1.context.close();

      // 5b. Real 409 stale_revision on Move: single POST (no retry), dialog closes, notice inside <main>, top bar y === 0 (F8, A4)
      let posts = 0;
      const h2 = makeDynamicHarness("base", "admin", {
        allowFailurePaths: ["/api/v1/locations"],
        onRequest: async (rec) => {
          if (rec.method === "POST" && rec.pathname === "/api/v1/locations") {
            posts++;
            return { status: 409, json: { code: "stale_revision", error: "revision mismatch" } };
          }
          return null;
        },
      });
      const s2 = await openContext(browser, h2);
      await s2.page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await s2.page.locator("h1", { hasText: "Studio" }).waitFor();
      const topBefore = await s2.page.locator("header.top").evaluate((el) => el.getBoundingClientRect().top);
      await s2.page.getByRole("button", { name: "Move for NAS" }).click();
      const dlg2 = s2.page.getByRole("dialog");
      await dlg2.getByRole("combobox", { name: "Room" }).selectOption("1");
      await dlg2.getByRole("button", { name: "Save" }).click();
      await dlg2.waitFor({ state: "hidden" });
      await s2.page.locator("main .location-notice").getByText(/Locations changed\. Review the refreshed list/).waitFor();
      assert.equal(posts, 1, "409 must send exactly one POST with no automatic retry");
      const topAfter = await s2.page.locator("header.top").evaluate((el) => el.getBoundingClientRect().top);
      assert.equal(topAfter, topBefore, "Conflict notice inside <main> must not shift header.top");
      s2.assertClean("conflict-409-ux");
      await s2.context.close();
    });

    // 6. Walkthroughs: Single Move NAS + move-nas 24/1/25 & 278/1/279 + Undo focus/confirm + Bulk Out + 65-device cap + Rename keeps history + Find "Studio" vs "Studio Annex" + Catalogue delete lock & ever_occupied + Audit paging
    await runCase("moves-undo-bulk-manage-audit-and-find-exact", async () => {
      const h = makeDynamicHarness("base", "admin", { auditPageLimit: 2 });
      const { context, page, assertClean } = await openContext(browser, h);

      // Single Move NAS from Studio -> Study
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      await page.getByRole("button", { name: "Move for NAS" }).click();
      const moveDlg = page.getByRole("dialog");
      await moveDlg.getByRole("combobox", { name: "Room" }).selectOption("1");
      await moveDlg.getByRole("button", { name: "Save" }).click();
      await moveDlg.waitFor({ state: "hidden" });
      await page.locator("#plc-move-result").getByText(/NAS/).waitFor();

      const singlePost = h.requests.find((r) => r.method === "POST" && r.pathname === "/api/v1/locations");
      assert.equal(singlePost.body.op, "place_many");
      assert.equal(singlePost.body.placements.length, 1);

      // Verify move-nas counts IN THE UI: Study 1 moment (6% at 09:12, 0 min before) & 1 sample; Studio 24 moments & 278 samples; Home 25 moments & 279 samples
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/1`);
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      await page.locator(".plc-host-history details summary").click();
      await page.locator(".plc-host-history table").getByText(/1 reading/).first().waitFor();
      await page.getByRole("button", { name: "Compare readings" }).click();
      const stDlg = page.getByRole("dialog");
      await stDlg.locator('[data-device-id="5"]').getByText(/6%/).first().waitFor();
      await stDlg.locator('[data-device-id="5"]').getByText(/09:12, 0 min before/).first().waitFor();
      const stSlider = stDlg.getByRole("slider", { name: "Moment time" });
      let studyNasInside = 0;
      for (let i = 0; i < 25; i++) {
        await stSlider.fill(String(i));
        const rowTxt = await stDlg.locator('[data-device-id="5"]').innerText();
        if (!rowTxt.includes("Not here then")) studyNasInside++;
      }
      assert.equal(studyNasInside, 1, "move-nas: Study NAS inside moments must be 1");
      await page.keyboard.press("Escape");

      // Studio still has 34.1% peak and 24 NAS inside moments
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      await page.locator(".plc-peaks").getByText(/34\.1%/).waitFor();
      await page.getByRole("button", { name: "Compare readings" }).click();
      const stuDlg = page.getByRole("dialog");
      await stuDlg.locator('[data-device-id="5"]').waitFor();
      const stuSlider = stuDlg.getByRole("slider", { name: "Moment time" });
      let studioNasInside = 0;
      for (let i = 0; i < 25; i++) {
        await stuSlider.fill(String(i));
        const rowTxt = await stuDlg.locator('[data-device-id="5"]').innerText();
        if (!rowTxt.includes("Not here then")) studioNasInside++;
      }
      assert.equal(studioNasInside, 24, "move-nas: Studio NAS inside moments must be 24");
      await page.keyboard.press("Escape");

      // Home has 25 NAS inside moments
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1`);
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      await page.getByRole("button", { name: "Compare readings" }).click();
      const homeDlg = page.getByRole("dialog");
      await homeDlg.locator('[data-device-id="5"]').waitFor();
      const homeSlider = homeDlg.getByRole("slider", { name: "Moment time" });
      let homeNasInside = 0;
      for (let i = 0; i < 25; i++) {
        await homeSlider.fill(String(i));
        const rowTxt = await homeDlg.locator('[data-device-id="5"]').innerText();
        if (!rowTxt.includes("Not here then")) homeNasInside++;
      }
      assert.equal(homeNasInside, 25, "move-nas: Home NAS inside moments must be 25");
      await page.keyboard.press("Escape");

      // Undo: restores NAS to Studio, shows "Previous locations restored", focus not on BODY, and Study keeps 09:12 reading!
      await page.locator("#plc-move-result").getByRole("button", { name: "Undo" }).click();
      await page.getByText("Previous locations restored").waitFor();
      const activeAfterUndo = await page.evaluate(() => document.activeElement?.tagName);
      assert.notEqual(activeAfterUndo, "BODY", "Focus must not fall to BODY after Undo");
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/1`);
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      assert.equal(await page.locator(".plc-roster").getByText("NAS").count(), 0);
      await page.locator(".plc-peaks").getByText(/NAS/).waitFor();

      // Bulk move OUT (Studio -> Bedroom) + Undo
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await page.locator("h1", { hasText: "Studio" }).waitFor();
      await page.locator(".plc-roster").getByRole("button", { name: "Move devices" }).click();
      const bulkOut = page.getByRole("dialog");
      await bulkOut.getByRole("combobox", { name: "Site" }).selectOption("1");
      await bulkOut.getByRole("combobox", { name: "Room" }).selectOption("4");
      await bulkOut.getByLabel(/Mac mini/).check();
      await bulkOut.getByLabel(/NAS/).check();
      await bulkOut.getByRole("button", { name: /Move 2 devices/ }).click();
      await bulkOut.waitFor({ state: "hidden" });
      await page.locator("#plc-move-result").getByText(/2 devices/).waitFor();
      await page.locator("#plc-move-result").getByRole("button", { name: "Undo" }).click();
      await page.getByText("Previous locations restored").waitFor();

      // Rename room keeps history AND Find exact match "Studio" beats "Studio Annex" (F5, A11, A13)
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/1`);
      await page.locator("h1", { hasText: "Study" }).waitFor();
      await page.getByRole("button", { name: "Manage", exact: true }).click();
      const mDlg = page.getByRole("dialog");
      await mDlg.getByRole("button", { name: "Rename" }).click();
      await page.keyboard.press("Escape"); // Escape steps back to Manage menu
      await mDlg.getByRole("button", { name: "Rename" }).waitFor();
      await mDlg.getByRole("button", { name: "Rename" }).click();
      await mDlg.getByRole("textbox").fill("Studio Annex");
      await mDlg.getByRole("button", { name: "Save" }).click();
      await mDlg.waitFor({ state: "hidden" });
      await page.locator("h1", { hasText: "Studio Annex" }).waitFor();
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      await page.locator(".plc-peaks").getByText("tony-minipc").first().waitFor();
      assert.notEqual(await page.evaluate(() => document.activeElement?.tagName), "BODY", "Focus must not fall to BODY after rename");

      // Find "Studio" with "Studio Annex" present MUST open exact "Studio" (1/2), NOT "Studio Annex" (1/1) (A13)
      await page.getByRole("button", { name: "Find a place or device" }).click();
      await page.getByRole("dialog").getByRole("searchbox").fill("Studio");
      await page.keyboard.press("Enter");
      await page.waitForFunction(() => location.hash.startsWith("#/locations/1/2"));
      await page.locator("h1", { hasText: "Studio" }).waitFor();

      // Catalogue ?manage=1: occupied rooms disable Delete with lock reason; empty Bedroom shows ever_occupied check (F19, A11)
      await page.goto(`${FIXTURE_ORIGIN}/#/locations?manage=1`);
      await page.locator("h1", { hasText: "Manage locations" }).waitFor();
      assert.equal(await page.getByRole("button", { name: "Delete Home / Studio", exact: true }).isDisabled(), true, "Occupied room Delete must be disabled");
      await page.getByRole("button", { name: "Delete Home / Bedroom", exact: true }).click();
      const catDelDlg = page.getByRole("dialog");
      await catDelDlg.getByText(/Devices were placed here before; their history stays with the devices/).waitFor();
      await catDelDlg.getByRole("button", { name: "Delete" }).click();
      await catDelDlg.waitFor({ state: "hidden" });

      // Audit paging: after=0 then before=
      await page.goto(`${FIXTURE_ORIGIN}/#/locations?audit=1`);
      await page.locator("h1", { hasText: "Location audit" }).waitFor();
      await page.getByRole("button", { name: "Load older" }).click();
      assert.ok(h.requests.some((r) => r.pathname === "/api/v1/locations/audit" && r.query.after === "0"));
      assert.ok(h.requests.some((r) => r.pathname === "/api/v1/locations/audit" && r.query.before !== undefined));

      assertClean("moves-manage-audit");
      await context.close();

      // 65-device bulk selection limit refused BEFORE filtering unchanged items (A9)
      const h65 = makeDynamicHarness("base", "admin", {
        onRequest: async (rec, world) => {
          if (rec.pathname === "/api/v1/devices") {
            const baseDevs = world.getDevices().json.devices;
            const extra = Array.from({ length: 65 }, (_, i) => ({
              ...baseDevs[0],
              id: 100 + i,
              name: `node-${String(i).padStart(2, "0")}`,
            }));
            return { status: 200, json: { devices: [...baseDevs, ...extra] } };
          }
          if (rec.method === "GET" && rec.pathname === "/api/v1/locations") {
            const cat = world.getLocations("admin").json;
            const extraP = Array.from({ length: 65 }, (_, i) => ({ device_id: 100 + i, site_id: 1, room_id: 2 }));
            return { status: 200, json: { ...cat, placements: [...cat.placements, ...extraP] } };
          }
          if (/^\/api\/v1\/devices\/1\d\d\/measurements$/.test(rec.pathname)) {
            return { status: 200, json: { device: Number(rec.pathname.split("/")[4]), from: T - 86_400_000, to: T, measurements: [] } };
          }
          if (/^\/api\/v1\/devices\/1\d\d\/telemetry$/.test(rec.pathname)) {
            const id = Number(rec.pathname.split("/")[4]);
            return { status: 200, json: { format: "compact-v1", device: id, from: Number(rec.query.from || T - 300_000), to: Number(rec.query.to || T), bucket_ms: 10_000, series: [] } };
          }
          return null;
        },
      });
      const s65 = await openContext(browser, h65);
      await s65.page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await s65.page.locator("h1", { hasText: "Studio" }).waitFor();
      await s65.page.locator(".plc-roster").getByRole("button", { name: "Move devices" }).click();
      const b65 = s65.page.getByRole("dialog");
      await b65.getByRole("combobox", { name: "Site" }).selectOption("1");
      await b65.getByRole("combobox", { name: "Room" }).selectOption("2"); // same destination (unchanged) + 65 checked!
      const boxes = b65.locator('input[type="checkbox"]');
      for (let i = 0; i < 65; i++) await boxes.nth(i).check();
      await b65.getByText(/Select at most 64 devices at once \(65 selected\)/).waitFor();
      assert.equal(await b65.getByRole("button", { name: /^Move/ }).isDisabled(), true);
      assert.equal(h65.requests.filter((r) => r.method === "POST").length, 0);
      s65.assertClean("bulk-65-limit");
      await s65.context.close();
    });

    // 7. Overlays & honesty matrix (offline-nas 21/24 & 22/25 & 3 stale ages & 0/13, nodata-nas, stale-daikin Overview, offline sensor map, unreachable devices rail, readonly, real reader-hidden Inspector + omitted redaction, pre-history, empty-catalog, same-name, two-climate-endpoints, mixed-units, combined-devices)
    await runCase("overlays-and-honesty-matrix", async () => {
      // offline-nas: 21 of 24 buckets, 22 of 25 fresh, 3 latest moments with ages, 0 of 13 in 1h, map shows Offline · 06:42
      {
        const h = makeDynamicHarness("offline-nas", "admin");
        const { context, page, assertClean } = await openContext(browser, h);
        await page.goto(`${FIXTURE_ORIGIN}/#/locations`);
        await page.getByText("Offline · 06:42").first().waitFor();
        await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
        await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
        await page.getByText("2 of 3 devices here report CPU").waitFor();
        await page.locator(".plc-host-history details summary").click();
        // Count populated NAS buckets in 24h table (select NAS trace to inspect NAS column cleanly)
        await page.locator("#plc-trace-select").selectOption("5:1");
        const nasPopulated = await page.locator(".plc-host-history table tbody td").filter({ hasText: /Average during/ }).count();
        assert.equal(nasPopulated, 21, "offline-nas must have 21 populated buckets in 24h");

        await page.getByRole("button", { name: "Compare readings" }).click();
        const dlg = page.getByRole("dialog");
        const slider = dlg.getByRole("slider", { name: "Moment time" });
        let freshCount = 0;
        for (let i = 0; i < 25; i++) {
          await slider.fill(String(i));
          const nasTxt = await dlg.locator('[data-device-id="5"]').innerText();
          if (!nasTxt.includes("last reading 06:42")) freshCount++;
        }
        assert.equal(freshCount, 22, "offline-nas must be fresh at 22 of 25 moments");
        await slider.fill("22");
        await dlg.locator('[data-device-id="5"]').getByText(/last reading 06:42, 30 min before/).first().waitFor();
        await slider.fill("23");
        await dlg.locator('[data-device-id="5"]').getByText(/last reading 06:42, 1 h 30 min before/).first().waitFor();
        await slider.fill("24");
        await dlg.locator('[data-device-id="5"]').getByText(/last reading 06:42, 2 h 30 min before/).first().waitFor();
        await dlg.locator('[data-device-id="5"]').getByText("Offline now").waitFor();
        await page.keyboard.press("Escape");

        await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2?hours=1`);
        await page.locator('.plc-host-history[data-state="loaded"][data-hours="1"]').waitFor();
        assert.equal(await page.locator(".plc-peaks").getByText("NAS").count(), 0);
        await page.getByRole("button", { name: "Compare readings" }).click();
        const d1h = page.getByRole("dialog");
        const s1h = d1h.getByRole("slider", { name: "Moment time" });
        let fresh1h = 0;
        for (let i = 0; i < 13; i++) {
          await s1h.fill(String(i));
          const txt = await d1h.locator('[data-device-id="5"]').innerText();
          if (!txt.includes("last reading 06:42")) fresh1h++;
        }
        assert.equal(fresh1h, 0, "offline-nas must have 0 of 13 fresh moments in 1h");
        await page.keyboard.press("Escape");
        assertClean("offline-nas");
        await context.close();
      }

      // stale-daikin: Overview scoped to Living room MUST NOT say "all healthy" (A10), and 1h climate table auto-opens
      {
        const h = makeDynamicHarness("stale-daikin", "admin");
        const { context, page, assertClean } = await openContext(browser, h);
        await page.goto(`${FIXTURE_ORIGIN}/#/devices?at=1/3`);
        await page.getByText("1 of 7 devices · Home › Living room").waitFor();
        await page.getByText(/1 needs attention/).waitFor();
        assert.equal(await page.getByText(/all healthy/i).count(), 0, "Stale climate sensor must never be reported as all healthy");
        await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/3?hours=1`);
        await page.locator('.plc-climate-history[data-state="loaded"]').waitFor();
        await page.getByText("Stale · 07:12").first().waitFor();
        await page.locator(".plc-climate-history table").waitFor();
        assertClean("stale-daikin");
        await context.close();
      }

      // Offline climate sensor on map: NEVER show temperature/humidity under "Now" (F6)
      {
        const h = makeDynamicHarness("base", "admin", {
          onRequest: async (rec, world) => {
            if (rec.pathname === "/api/v1/devices") {
              const devs = world.getDevices().json.devices.map((d) =>
                d.id === 7 ? { ...d, availability: "unavailable" } : d,
              );
              return { status: 200, json: { devices: devs } };
            }
            return null;
          },
        });
        const { context, page, assertClean } = await openContext(browser, h);
        await page.goto(`${FIXTURE_ORIGIN}/#/locations`);
        await page.getByText("0 of 4 rooms with current climate data").waitFor();
        const lrTile = page.locator(".plc-room-tile", { hasText: "Living room" });
        await lrTile.getByText(/Offline · last report/).waitFor();
        assert.equal(await lrTile.getByText(/24\.6/).count(), 0, "Offline climate sensor must not display temperature under Now");
        assertClean("offline-climate-map");
        await context.close();
      }

      // Unreachable /api/v1/devices: rail shows "Devices" without "· 0" (F7)
      {
        const h = makeDynamicHarness("base", "admin", {
          allowFailurePaths: ["/api/v1/devices"],
          onRequest: async (rec) => {
            if (rec.pathname === "/api/v1/devices") return { status: 503, json: { error: "unreachable" } };
            return null;
          },
        });
        const { context, page, assertClean } = await openContext(browser, h);
        await page.goto(`${FIXTURE_ORIGIN}/#/devices`);
        await page.getByText(/The gateway is unreachable/).waitFor();
        const railBtn = await page.locator(".plc-rail-disclosure").innerText();
        assert.equal(railBtn.trim(), "Devices", `Rail must say "Devices" when list unknown, got "${railBtn}"`);
        assertClean("unreachable-devices-rail");
        await context.close();
      }

      // reader-hidden: REAL Inspector UI at 26 Dec 12:00 shows "Not known" and separate numerator/denominator/unknown count (F5, A5)
      {
        const from26 = SGT(26, 11, 0);
        const h = makeDynamicHarness("reader-hidden", "reader", {
          forceWindowFrom: from26,
          onRequest: async (rec, world) => {
            // Also inject a single-instant request at 26 Dec 12:00 when opening the first bucket!
            if (rec.pathname === "/api/v1/locations/telemetry" && rec.query.at) {
              const target = SGT(26, 12, 0);
              const res = world.handleTelemetry(
                { place: rec.query.place, capabilities: rec.query.capabilities, ratios: rec.query.ratios, at: String(target), max_age_ms: 900_000 },
                "reader",
              );
              const reqInstants = rec.query.at.split(",").map(Number);
              return {
                status: 200,
                json: {
                  ...res.json,
                  moments: reqInstants.map((at) => ({ ...res.json.moments[0], at })),
                },
              };
            }
            return null;
          },
        });
        const { context, page, assertClean } = await openContext(browser, h);
        await page.goto(`${FIXTURE_ORIGIN}/#/devices/4`);
        await page.getByText("Earlier placement history: Not known").waitFor();
        await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
        await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
        await page.locator("#plc-trace-select").selectOption("4:1");
        await page.locator(".plc-host-history details summary").click();
        await page.locator(".plc-host-history table").getByText("Not known").first().waitFor();
        // Open REAL Inspector UI as reader -> verify "Not known" row AND "1 not known" separate from inside denominator!
        await page.getByRole("button", { name: "Compare readings" }).click();
        const rDlg = page.getByRole("dialog");
        await rDlg.locator('[data-device-id="4"]').getByText("Not known").first().waitFor();
        // Inside denominator MUST be 2 (zspace-t2 & NAS), NOT 5; 3 hidden devices counted separately as "3 not known"!
        await rDlg.locator("#plc-moment-coverage").getByText(/of 2 devices here report CPU · 3 not known/).waitFor();
        await page.keyboard.press("Escape");
        assertClean("reader-hidden");
        await context.close();
      }

      // Redacted empty readings in Inspector must NOT say "No reading" (A5)
      {
        const h = makeDynamicHarness("base", "reader", {
          onRequest: async (rec) => {
            if (rec.pathname === "/api/v1/locations/telemetry" && rec.query.at) {
              const ats = rec.query.at.split(",").map(Number);
              return {
                status: 200,
                json: {
                  mode: "points",
                  format: "compact-v1",
                  place: "1/2",
                  next_after_device: null,
                  moments: ats.map((at) => ({
                    at,
                    devices: [{ device: 2, retired: false, inside: true, visit: { from: KNOWN_SINCE, to: null }, readings: [] }],
                  })),
                },
              };
            }
            return null;
          },
        });
        const { context, page, assertClean } = await openContext(browser, h);
        await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
        await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
        await page.getByRole("button", { name: "Compare readings" }).click();
        const dlg = page.getByRole("dialog");
        await dlg.locator('[data-device-id="2"]').getByText("No readable measurements").waitFor();
        assert.equal(await dlg.locator('[data-device-id="2"]').getByText("No reading").count(), 0);
        await page.keyboard.press("Escape");
        assertClean("redacted-omitted-readings");
        await context.close();
      }

      // Other overlays: nodata-nas, readonly (L4), pre-history (25 Dec), empty-catalog, same-name, two-climate-endpoints, mixed-units, combined-devices
      for (const [ov, role, fn] of [
        ["nodata-nas", "admin", async (page) => {
          await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
          await page.locator(".plc-roster").getByText("No data").first().waitFor();
          await page.getByText(/connected, telemetry unavailable/).first().waitFor();
        }],
        ["readonly", "reader", async (page) => {
          await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
          await page.locator("h1", { hasText: "Studio" }).waitFor();
          assert.equal(await page.locator('.plc-roster [role="columnheader"]').count(), 6);
          assert.equal(await page.locator(".plc-local-changes").count(), 0);
          assert.equal(await page.getByRole("button", { name: /Manage|Add devices|Move/ }).count(), 0);
        }],
        ["empty-catalog", "admin", async (page) => {
          await page.goto(`${FIXTURE_ORIGIN}/#/locations`);
          await page.getByText("No sites yet").waitFor();
          await page.getByRole("button", { name: "New site" }).waitFor();
        }],
        ["same-name", "admin", async (page) => {
          await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
          await page.locator(".plc-local-changes").waitFor();
          const txt = await page.locator(".plc-local-changes").innerText();
          assert.ok(!txt.includes("Office") && !txt.includes("Music"));
        }],
        ["two-climate-endpoints", "admin", async (page) => {
          await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
          await page.locator('.plc-climate-history[data-state="loaded"]').waitFor();
          // Target visible climate values & hybrid roster (never closed table <th>, fixes F4!)
          await page.locator(".plc-climate-values").getByText(/Desk probe/).first().waitFor();
          await page.locator(".plc-climate-values").getByText(/Rack probe/).first().waitFor();
          await page.locator(".plc-roster").getByText(/Desk probe/).first().waitFor();
        }],
        ["mixed-units", "admin", async (page) => {
          await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
          await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
          await page.getByText(/different unit, not compared/).first().waitFor();
          await page.locator(".plc-roster").getByText(/0\.8\s+load/).first().waitFor();
        }],
        ["combined-devices", "admin", async (page) => {
          await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/1`);
          await page.locator(".plc-roster").getByText("NAS").first().waitFor();
          await page.locator(".plc-roster").getByText("Offline").first().waitFor();
        }],
      ]) {
        const h = makeDynamicHarness(ov, role);
        const { context, page, assertClean } = await openContext(browser, h);
        await fn(page);
        assertClean(ov);
        await context.close();
      }

      // Pre-history (25 Dec)
      {
        const h = makeDynamicHarness("base", "admin", { forcePreHistoryFrom: SGT(25, 0, 0) });
        const { context, page, assertClean } = await openContext(browser, h);
        await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
        await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
        await page.locator("#plc-trace-select").selectOption("4:1");
        await page.locator(".plc-host-history details summary").click();
        await page.locator(".plc-host-history table").getByText("Not known").first().waitFor();
        assertClean("pre-history");
        await context.close();
      }
    });

    // 8. Responsive sweep across 10 widths × dark/light + phone 44px targets, readable SVG text, Inspector row fit, and overflow on ALL views
    await runCase("responsive-sweep-10-widths-dark-and-light", async () => {
      const widths = [360, 390, 680, 681, 768, 859, 860, 1024, 1440, 1920];
      for (const colorScheme of ["dark", "light"]) {
        for (const width of widths) {
          const h = makeDynamicHarness("base", "admin");
          const { context, page, assertClean } = await openContext(browser, h, { width, height: 900, colorScheme });

          await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
          await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
          assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > window.innerWidth), false, `Studio overflow at ${width}px ${colorScheme}`);
          assert.equal(await page.locator('.plc-roster [role="columnheader"]').count(), 7);

          // L1: assert non-empty host rows BEFORE measuring track diffs (cannot vacuously pass, A16)
          const trackDiffs = await page.evaluate(() => {
            const rows = [...document.querySelectorAll('.plc-member[data-member]')];
            const diffs = [];
            for (const row of rows) {
              const tracks = [...row.querySelectorAll(".plc-reading .plc-track")].map((el) => el.getBoundingClientRect().width);
              if (tracks.length === 3) diffs.push(Math.max(...tracks) - Math.min(...tracks));
            }
            return diffs;
          });
          assert.equal(trackDiffs.length, 3, `Studio must measure 3 host rows with 3 tracks each at ${width}px`);
          for (const d of trackDiffs) assert.ok(d <= 0.5, `L1 track width mismatch (${d}px) at ${width}px ${colorScheme}`);

          if (width === 360 || width === 390) {
            const targetStats = await page.evaluate(() => {
              const els = [...document.querySelectorAll(".plc-roster .button, .plc-crumbs a, .plc-seg button, .plc-table-disclosure summary, .plc-switcher-row .switcher-home, .plc-switcher-row .switcher summary")];
              return { count: els.length, minHeight: els.length ? Math.min(...els.map((e) => e.getBoundingClientRect().height)) : 0 };
            });
            assert.ok(targetStats.count > 0, `Expected measurable phone touch targets at ${width}px`);
            assert.ok(targetStats.minHeight >= 43.5, `Phone touch target too small (${targetStats.minHeight}px) at ${width}px ${colorScheme}`);

            // Inspector at 390px: Earlier & Later on same horizontal row (F17/A14)
            if (width === 390 && colorScheme === "dark") {
              await page.getByRole("button", { name: "Compare readings" }).click();
              const dlg = page.getByRole("dialog");
              await dlg.locator("#plc-moment-time").waitFor();
              const rowAligned = await dlg.evaluate(() => {
                const prev = document.querySelector('.plc-scrub button[aria-label="Earlier moment"]')?.getBoundingClientRect();
                const next = document.querySelector('.plc-scrub button[aria-label="Later moment"]')?.getBoundingClientRect();
                return Boolean(prev && next && Math.abs(prev.top - next.top) <= 6 && next.left > prev.right);
              });
              assert.equal(rowAligned, true, "Inspector Earlier/Later buttons must sit on one horizontal row at 390px");
              await page.keyboard.press("Escape");
            }
          }

          // Unassigned: L3 "Set location" stays on one line
          await page.goto(`${FIXTURE_ORIGIN}/#/locations/unassigned`);
          await page.locator("h1", { hasText: "Unassigned" }).waitFor();
          const setLocBtn = page.getByRole("button", { name: "Set location for MacBook Pro" });
          const lines = await setLocBtn.evaluate((el) => {
            const r = document.createRange();
            r.selectNodeContents(el);
            return r.getClientRects().length;
          });
          assert.equal(lines, 1, `L3 Set location wrapped at ${width}px ${colorScheme}`);
          assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > window.innerWidth), false, `Unassigned overflow at ${width}px ${colorScheme}`);

          // Check overflow on every remaining route at key breakpoints (F5)
          if ([360, 390, 768, 1024, 1440, 1920].includes(width)) {
            for (const routeHash of ["#/locations", "#/locations/1", "#/locations/1/3", "#/locations?manage=1", "#/locations?audit=1", "#/devices?at=1/2", "#/devices/5?metric=CPU"]) {
              await page.goto(`${FIXTURE_ORIGIN}/${routeHash}`);
              await page.locator("main h1").waitFor();
              assert.equal(
                await page.evaluate(() => document.documentElement.scrollWidth > window.innerWidth),
                false,
                `Overflow on ${routeHash} at ${width}px ${colorScheme}`,
              );
            }
          }

          // Refresh screenshots for human inspection at 390, 768, 1440
          if ([390, 768, 1440].includes(width)) {
            await page.goto(`${FIXTURE_ORIGIN}/#/locations`);
            await page.getByText("6 of 7 placed").waitFor();
            await page.screenshot({ path: path.join(SHOTS_DIR, `places-map-${width}-${colorScheme}.png`), fullPage: true });
            await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
            await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
            await page.screenshot({ path: path.join(SHOTS_DIR, `places-studio-${width}-${colorScheme}.png`), fullPage: true });
          }

          assertClean(`responsive-${width}-${colorScheme}`);
          await context.close();
        }
      }
    });

    console.log(`places.cjs passed (${passedCases.length} suites: ${passedCases.join(", ")}).`);
  } finally {
    await browser.close();
  }
}

runSuite().catch((e) => {
  console.error(e);
  process.exitCode = 1;
});
