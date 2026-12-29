// Comprehensive Playwright browser suite for penatia#18 (Locations web).
// Run after `npm run build` with Playwright on NODE_PATH.
// Uses strict §8.1 manifest replay for ALL §8.8/§8.9 scenarios plus targeted fault/clock/regression suites.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { chromium } = require("playwright");
const { createWorld, T, KNOWN_SINCE, SGT } = require("./fixtures/places/engine.cjs");
const { canonicalQuery, loadManifest, lookupResponse, verifyContractCheckValues } = require("./fixtures/places/manifest.cjs");

// PENATIA_PLACES_DIST: another build to test (for example an older commit, to prove a regression test fails there).
const DIST_DIR = process.env.PENATIA_PLACES_DIST || path.join(__dirname, "../dist");
// PENATIA_PLACES_CASES: comma-separated case-name prefixes, so independent cases can run side by side.
const CASE_FILTER = (process.env.PENATIA_PLACES_CASES || "").split(",").filter(Boolean);
// PENATIA_PLACES_KEEP_GOING=1: report every failing case instead of stopping at the first.
const KEEP_GOING = process.env.PENATIA_PLACES_KEEP_GOING === "1";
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
 * Validates POST content-type and JSON body, never rewrites windows/limits, and fails on any unrecorded call.
 */
function makeManifestHarness(overlay = "base", role = "admin", opts = {}) {
  const manifest = loadManifest();
  const worldFallback = createWorld(overlay, role); // Only for legacy non-Contract-C device telemetry & provisioning
  const requests = [];
  const externalRequests = [];
  const unrecordedRequests = [];
  const expectedFailedUrls = new Set(opts.allowFailurePaths || []);
  const postSteps = [...(opts.postSteps || [])];
  let currentStep = opts.initialStep || "";
  const pointGrids = new Map(); // place -> latest 25/13-instant point response served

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

    let step = currentStep;
    let nextAfterPost = null;
    if (opts.stepForRequest) {
      const customStep = opts.stepForRequest({ method, pathname, query: queryObj, currentStep });
      if (customStep !== undefined) step = customStep;
    } else if (method === "POST" && postSteps.length > 0) {
      const transition = postSteps.shift();
      step = transition.postStep;
      nextAfterPost = transition.afterStep;
    } else if (pathname === "/api/v1/devices") {
      step = "";
    }

    try {
      const found = lookupResponse(manifest, { overlay, role, method, path: pathname, query: queryStr, step });
      if (method === "POST") {
        assert.equal(req.headers()["content-type"], found.entry.request.content_type, `POST content-type mismatch on ${step}`);
        assert.deepEqual(postBody, found.entry.request.body, `POST body mismatch on ${step}`);
        if (nextAfterPost !== null) currentStep = nextAfterPost;
      }
      if (found.json?.mode === "points" && found.json.moments.length > 1) pointGrids.set(queryObj.place, found.json);
      return reply({ status: found.status, json: found.json });
    } catch (err) {
      unrecordedRequests.push(`${method} ${pathname}?${queryStr} (overlay=${overlay}, role=${role}, step=${step}): ${err.message}`);
      return reply({ status: 500, json: { error: `UNRECORDED_MANIFEST_REQUEST: ${method} ${pathname}?${queryStr}` } });
    }
  }

  return { manifest, pointGrids, requests, externalRequests, unrecordedRequests, expectedFailedUrls, routeHandler };
}

/**
 * Dynamic fixture harness ONLY for fault injection, latency/clock races, dynamic concurrent mutations,
 * and interactive multi-step flows outside the static §8.1 manifest snapshots.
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
      return reply(world.handlePlacements(queryObj, role));
    }
    if (pathname === "/api/v1/locations/telemetry") {
      return reply(world.handleTelemetry(queryObj, role));
    }
    if (pathname === "/api/v1/locations/audit") {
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

/** Sum the exact sample counts shown in the bucket data table for the currently selected trace. */
async function sumBucketTableReadings(page, sectionSelector) {
  return page.locator(`${sectionSelector} table tbody`).evaluate((tbody) => {
    let total = 0;
    for (const td of tbody.querySelectorAll("td")) {
      const firstLine = td.firstElementChild ? td.firstElementChild.textContent || "" : td.textContent || "";
      const m = /·\s*(\d+)\s+readings?\b/.exec(firstLine);
      if (m) total += Number(m[1]);
    }
    return total;
  });
}

const SGT_CLOCK = new Intl.DateTimeFormat("en-GB", { timeZone: "Asia/Singapore", hour: "2-digit", minute: "2-digit", hourCycle: "h23" });

/** The rendered row must state exactly the recorded value, sample time and age (or non-membership) of that moment. */
function assertMomentRow(h, place, index, deviceId, capability, rowText, label) {
  const moment = h.pointGrids.get(place).moments[index];
  const device = moment.devices.find((d) => d.device === deviceId);
  if (!device || device.inside === false) {
    assert.ok(rowText.includes("Not here then"), `${label} ${index}: expected "Not here then", got ${rowText}`);
    return;
  }
  const reading = device.readings.find((r) => r.capability === capability);
  assert.equal(reading.reason, "ok");
  assert.equal(reading.sample_at, moment.at - reading.age_ms);
  assert.equal(reading.age_ms, 0, `${label} ${index}: these scenarios sample exactly at the moment`);
  const value = reading.unit === "%" ? `${Math.round(reading.value * 10) / 10}%` : `${reading.value.toFixed(1)} ${reading.unit}`;
  const text = rowText.replace(/\s+/g, " ");
  assert.ok(text.includes(` ${value} `), `${label} ${index}: expected value ${value} in ${text}`);
  const when = `${SGT_CLOCK.format(reading.sample_at)}, 0 min before`;
  assert.ok(text.includes(when), `${label} ${index}: expected "${when}" in ${text}`);
}

/** Hash navigation stays in one document, so wait for the views themselves: nothing on screen may still be loading. */
async function contentLoaded(page) {
  await page.waitForTimeout(100); // let the new view mount and start its requests
  await page.waitForFunction(
    () =>
      !document.querySelector('[data-state="loading"], [data-tile-state="loading"]') &&
      !/Loading|Checking/.test(document.querySelector("main")?.innerText ?? "") &&
      !/Loading|Checking/.test(document.querySelector("dialog[open]")?.innerText ?? ""),
  );
}

/** Visible interactive elements inside `root` that are smaller than 44 x 44 CSS px (half a pixel of rounding allowed). */
async function smallTargets(page, root) {
  return page.locator(root).first().evaluate((el) => {
    const bad = [];
    for (const t of el.querySelectorAll('a[href], button, summary, select, input, [role="button"]')) {
      // A checkbox or radio is operated through its whole label row.
      const box = (t.matches('input[type="checkbox"], input[type="radio"]') && t.closest("label")) || t;
      const r = box.getBoundingClientRect();
      if (r.width === 0 || r.height === 0 || !t.checkVisibility({ visibilityProperty: true })) continue;
      if (r.width < 43.5 || r.height < 43.5) {
        bad.push(`${t.tagName}.${t.className}:${(t.getAttribute("aria-label") || t.textContent || "").trim().slice(0, 24)} (${Math.round(r.width)}x${Math.round(r.height)})`);
      }
    }
    return bad;
  });
}

async function runSuite() {
  verifyContractCheckValues();
  fs.mkdirSync(SHOTS_DIR, { recursive: true });
  const browser = await launchBrowser();
  const passedCases = [];
  const failedCases = [];
  const runCase = async (name, fn) => {
    if (CASE_FILTER.length > 0 && !CASE_FILTER.some((prefix) => name.startsWith(prefix))) return;
    try {
      await fn();
    } catch (e) {
      if (!KEEP_GOING) throw e;
      console.log(`FAIL ${name}: ${String(e.message).split("\n").slice(0, 6).join(" | ")}`);
      failedCases.push(name);
      return;
    }
    passedCases.push(name);
  };

  try {
    // 1. Verify §8.1 manifest lookup including 409 conflict, repeat-POST, catalog-fail step, and A15 Study [25 Dec noon, T]
    await runCase("manifest-contract-check", async () => {
      const m = loadManifest();
      const baseAdminLoc = lookupResponse(m, { overlay: "base", role: "admin", method: "GET", path: "/api/v1/locations", query: "", step: "" });
      assert.equal(baseAdminLoc.json.revision, 12);
      const baseReaderLoc = lookupResponse(m, { overlay: "base", role: "reader", method: "GET", path: "/api/v1/locations", query: "", step: "" });
      assert.equal(baseReaderLoc.json.can_manage, false);
      assert.equal(baseReaderLoc.json.rooms.length, 3);
      const catFail = lookupResponse(m, { overlay: "catalog-fail", role: "admin", method: "GET", path: "/api/v1/locations", query: "", step: "catalog-fail/001" });
      assert.equal(catFail.status, 503);
      const c1 = lookupResponse(m, { overlay: "move-nas", role: "admin", method: "POST", path: "/api/v1/locations", query: "", step: "conflict/001" });
      assert.equal(c1.status, 409);
      const c2 = lookupResponse(m, { overlay: "move-nas", role: "admin", method: "POST", path: "/api/v1/locations", query: "", step: "conflict/002" });
      assert.equal(c2.status, 200);
      const c3 = lookupResponse(m, { overlay: "move-nas", role: "admin", method: "POST", path: "/api/v1/locations", query: "", step: "conflict/003" });
      assert.equal(c3.status, 409);

      // A15: Verify engine.cjs Study point mode at [25 Dec noon, T] excludes non-current Mac mini
      const w = createWorld("base", "admin");
      const studyRes = w.handleTelemetry({ place: "1/1", capabilities: "x.host.cpu-percent", at: `${SGT(25, 12, 0)},${T}`, max_age_ms: 900_000 });
      assert.equal(studyRes.json.moments[0].devices.some((d) => d.device === 4), false);
      assert.equal(studyRes.json.moments[1].devices.some((d) => d.device === 4), false);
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
      await page.getByText("6 of 6 hosts online · 6 of 6 reporting CPU").waitFor();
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
      assert.equal(await page.evaluate(() => location.hash), "#/devices/5?metric=CPU");
      await page.getByText("Placed 26 Dec, 11:34").waitFor();
      await page.locator(".plc-neighbours").getByText("zspace-t2").waitFor();
      await page.locator(".plc-place-strip details summary").click();
      await page.locator(".plc-place-strip table th", { hasText: "Endpoint" }).waitFor();
      await page.screenshot({ path: path.join(SHOTS_DIR, "places-device-1440-dark.png"), fullPage: true });

      // Navigate to Studio via breadcrumb
      await page.locator(".plc-crumbs a", { hasText: "Studio" }).click();
      await page.locator("h1", { hasText: "Studio" }).waitFor();
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      await page.getByText("3 of 3 devices here report CPU").waitFor();
      await page.locator(".plc-extreme").first().getByText("24%").waitFor();
      await page.locator(".plc-extreme").first().getByText("zspace-t2").waitFor();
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

      await inspDlg.getByRole("button", { name: "Temp", exact: true }).click();
      await inspDlg.getByText(/0 of 3 devices here report Temperature/).waitFor();
      await inspDlg.locator('[data-device-id="5"]').getByText("Not measured by this device").waitFor();
      await inspDlg.getByRole("button", { name: "CPU", exact: true }).click();

      await page.screenshot({ path: path.join(SHOTS_DIR, "places-inspector-1440-dark.png") });
      await page.keyboard.press("Escape");
      await inspDlg.waitFor({ state: "hidden" });

      // 1h view on Studio: verify 13 ascending instants in Inspector
      await page.locator(".plc-host-history").getByRole("button", { name: "1h", exact: true }).click();
      await page.locator('.plc-host-history[data-state="loaded"][data-hours="1"]').waitFor();
      await page.getByRole("button", { name: "Compare readings" }).click();
      await page.getByRole("dialog").getByText(/3 of 3 devices here report CPU/).waitFor();
      const ptReq1 = h.requests.find((r) => r.pathname === "/api/v1/locations/telemetry" && r.query.at && r.query.at.split(",").length === 13);
      assert.ok(ptReq1, "1h Inspector must send 13-instant C2 point request");
      const instants1 = ptReq1.query.at.split(",").map(Number);
      for (let i = 1; i < instants1.length; i++) assert.ok(instants1[i] > instants1[i - 1], "13 instants must be strictly ascending");
      await page.keyboard.press("Escape");

      // Living room: 0 of 1 CPU coverage, 14 populated buckets, 156 total samples, 10 Outside placement, "from 20:14", 13 of 25 moments inside
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/3`);
      await page.locator("h1", { hasText: "Living room" }).waitFor();
      await page.locator('.plc-climate-history[data-state="loaded"]').waitFor();
      await page.getByText("0 of 1 devices here report CPU").waitFor();
      await page.locator(".plc-climate-history details summary").click();
      const lrTable = page.locator(".plc-climate-history table");
      await lrTable.getByText(/from 20:14/).first().waitFor();
      assert.equal(await lrTable.locator("tbody").getByText("Outside placement").count(), 10, "Living room 24h must have 10 Outside placement buckets");
      assert.equal(await lrTable.locator("tbody").getByText(/Average during/).count(), 14, "Living room 24h must have 14 populated buckets");
      assert.equal(await sumBucketTableReadings(page, ".plc-climate-history"), 156, "Living room 24h temperature must sum to 156 samples");

      await page.getByRole("button", { name: "Compare readings" }).click();
      const lrDlg = page.getByRole("dialog");
      await lrDlg.getByRole("button", { name: "CPU", exact: true }).click();
      await lrDlg.getByText("0 of 1 devices here report CPU").waitFor();
      await lrDlg.locator('[data-device-id="7"]').getByText("Not measured by this device").waitFor();
      await lrDlg.getByRole("button", { name: "Temp", exact: true }).click();
      let lrInsideCount = 0;
      let lrOutsideCount = 0;
      const lrSlider = lrDlg.getByRole("slider", { name: "Moment time" });
      for (let i = 0; i < 25; i++) {
        await lrSlider.fill(String(i));
        const rowTxt = await lrDlg.locator('[data-device-id="7"]').innerText();
        assertMomentRow(h, "1/3", i, 7, "0x0402/0x0000", rowTxt, "Living room");
        const cov = await lrDlg.locator("#plc-moment-coverage").innerText();
        if (rowTxt.includes("Not here then")) {
          lrOutsideCount++;
          assert.ok(cov.includes("No devices placed here at this moment"), `Unexpected outside coverage: ${cov}`);
        } else {
          assert.match(rowTxt, /\d+\.\d\s*°C/, "Inside Living room moment must render positive temperature");
          assert.match(rowTxt, /\d{2}:\d{2},\s*0 min before/, "Inside Living room moment must render sample time and age");
          assert.ok(cov.includes("1 of 1 devices here report Temperature"));
          lrInsideCount++;
        }
      }
      assert.equal(lrInsideCount, 13, "Living room sensor must be inside at 13 of 25 moments in UI");
      assert.equal(lrOutsideCount, 12, "Living room sensor must be outside at 12 of 25 moments in UI");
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
      await page.evaluate(() => { location.hash = "#/devices/4?metric=RAM"; });
      await page.locator('button[aria-pressed="true"]', { hasText: "24 h" }).waitFor();

      // Scoped Overview screenshot
      await page.goto(`${FIXTURE_ORIGIN}/#/devices?at=1/2`);
      await page.getByText("3 of 7 devices · Home › Studio").waitFor();
      await page.screenshot({ path: path.join(SHOTS_DIR, "places-overview-scoped-1440-dark.png"), fullPage: true });

      assertClean("strict-manifest-base");
      await context.close();
    });

    // 3. Strict §8.1 Manifest Replay of move-nas (24/1/25 moments with positive values/times/ages, 278/1/279 bucket totals, Study retains 6% at 09:12 age 0 after Undo!)
    await runCase("strict-manifest-move-nas-and-undo", async () => {
      const h = makeManifestHarness("move-nas", "admin", {
        postSteps: [
          { postStep: "move-nas/001", afterStep: "move-nas/002" },
          { postStep: "move-nas/003", afterStep: "move-nas/004" },
        ],
      });
      const { context, page, assertClean } = await openContext(browser, h);

      // Move NAS Studio (1/2) -> Study (1/1) via Move dialog (strictly validated against move-nas/001)
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      await page.getByRole("button", { name: "Move for NAS" }).click();
      const moveDlg = page.getByRole("dialog");
      await moveDlg.getByRole("combobox", { name: "Room" }).selectOption("1");
      await moveDlg.getByRole("button", { name: "Save" }).click();
      await moveDlg.waitFor({ state: "hidden" });
      await page.locator("#plc-move-result").getByText(/NAS/).waitFor();

      // Study (1/1): exact 1 sample in NAS bucket table + exact 1 inside moment (6% at 09:12, 0 min before) & 24 outside
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/1`);
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      await page.locator("#plc-trace-select").selectOption("5:1");
      await page.locator(".plc-host-history details summary").click();
      assert.equal(await sumBucketTableReadings(page, ".plc-host-history"), 1, "move-nas: Study NAS bucket table must sum to 1 reading");
      await page.getByRole("button", { name: "Compare readings" }).click();
      const stDlg = page.getByRole("dialog");
      const stSlider = stDlg.getByRole("slider", { name: "Moment time" });
      let studyInside = 0;
      let studyOutside = 0;
      for (let i = 0; i < 25; i++) {
        await stSlider.fill(String(i));
        const rowTxt = await stDlg.locator('[data-device-id="5"]').innerText();
        assertMomentRow(h, "1/1", i, 5, "x.host.cpu-percent", rowTxt, "Study NAS");
        if (rowTxt.includes("Not here then")) {
          studyOutside++;
        } else {
          assert.equal(i, 24, `Study NAS must only be inside at index 24 (09:12), got ${i}`);
          assert.match(rowTxt, /\b6%/, "Study NAS at 09:12 must show 6%");
          assert.match(rowTxt, /09:12,\s*0 min before/, "Study NAS at 09:12 must show 09:12, 0 min before");
          studyInside++;
        }
      }
      assert.equal(studyInside, 1, "move-nas: Study NAS inside moments must be 1");
      assert.equal(studyOutside, 24, "move-nas: Study NAS outside moments must be 24");
      await page.keyboard.press("Escape");

      // Studio (1/2): exact 278 samples in NAS bucket table + 24 inside moments (positive % & time/age) & 1 outside
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      await page.locator(".plc-peaks").getByText(/34\.1%/).waitFor();
      await page.locator("#plc-trace-select").selectOption("5:1");
      await page.locator(".plc-host-history details summary").click();
      assert.equal(await sumBucketTableReadings(page, ".plc-host-history"), 278, "move-nas: Studio NAS bucket table must sum to 278 readings");
      await page.getByRole("button", { name: "Compare readings" }).click();
      const stuDlg = page.getByRole("dialog");
      await stuDlg.locator('[data-device-id="5"]').waitFor();
      const stuSlider = stuDlg.getByRole("slider", { name: "Moment time" });
      let studioInside = 0;
      let studioOutside = 0;
      for (let i = 0; i < 25; i++) {
        await stuSlider.fill(String(i));
        const rowTxt = await stuDlg.locator('[data-device-id="5"]').innerText();
        assertMomentRow(h, "1/2", i, 5, "x.host.cpu-percent", rowTxt, "Studio NAS");
        if (rowTxt.includes("Not here then")) {
          assert.equal(i, 24, `Studio NAS must only be outside at index 24 (09:12), got ${i}`);
          studioOutside++;
        } else {
          assert.match(rowTxt, /\d+(?:\.\d)?%/, `Studio NAS inside moment ${i} must show positive CPU%`);
          assert.match(rowTxt, /\d{2}:\d{2},\s*0 min before/, `Studio NAS inside moment ${i} must show time and 0 min before`);
          studioInside++;
        }
      }
      assert.equal(studioInside, 24, "move-nas: Studio NAS inside moments must be 24");
      assert.equal(studioOutside, 1, "move-nas: Studio NAS outside moments must be 1");
      await page.keyboard.press("Escape");

      // Home (1): exact 279 samples in NAS bucket table + 25 inside moments (0 outside)
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1`);
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      await page.locator("#plc-trace-select").selectOption("5:1");
      await page.locator(".plc-host-history details summary").click();
      assert.equal(await sumBucketTableReadings(page, ".plc-host-history"), 279, "move-nas: Home NAS bucket table must sum to 279 readings");
      await page.getByRole("button", { name: "Compare readings" }).click();
      const homeDlg = page.getByRole("dialog");
      await homeDlg.locator('[data-device-id="5"]').waitFor();
      const homeSlider = homeDlg.getByRole("slider", { name: "Moment time" });
      let homeInside = 0;
      for (let i = 0; i < 25; i++) {
        await homeSlider.fill(String(i));
        const rowTxt = await homeDlg.locator('[data-device-id="5"]').innerText();
        assertMomentRow(h, "1", i, 5, "x.host.cpu-percent", rowTxt, "Home NAS");
        assert.equal(rowTxt.includes("Not here then"), false, `Home NAS must be inside at moment ${i}`);
        assert.match(rowTxt, /\d+(?:\.\d)?%/);
        assert.match(rowTxt, /\d{2}:\d{2},\s*0 min before/);
        homeInside++;
      }
      assert.equal(homeInside, 25, "move-nas: Home NAS inside moments must be 25");
      await page.keyboard.press("Escape");

      // Undo (strictly validated against move-nas/003 -> move-nas/004): Study STILL retains 6% at 09:12, 0 min before AND 1 reading!
      await page.locator("#plc-move-result").getByRole("button", { name: "Undo" }).click();
      await page.getByText("Previous locations restored").waitFor();
      assert.notEqual(await page.evaluate(() => document.activeElement?.tagName), "BODY", "Focus must not fall to BODY after Undo");

      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/1`);
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      assert.equal(await page.locator(".plc-roster").getByText("NAS").count(), 0);
      await page.locator("#plc-trace-select").selectOption("5:1");
      await page.locator(".plc-host-history details summary").click();
      assert.equal(await sumBucketTableReadings(page, ".plc-host-history"), 1, "After Undo, Study NAS bucket table must retain 1 reading");
      await page.getByRole("button", { name: "Compare readings" }).click();
      const afterUndoDlg = page.getByRole("dialog");
      await afterUndoDlg.locator('[data-device-id="5"]').getByText(/\b6%/).first().waitFor();
      await afterUndoDlg.locator('[data-device-id="5"]').getByText(/09:12,\s*0 min before/).first().waitFor();
      await page.keyboard.press("Escape");

      assertClean("strict-manifest-move-nas");
      await context.close();
    });

    // 4. Strict §8.1 Manifest Replay of ALL §8.8/§8.9 Overlays (offline-nas, nodata-nas, stale-daikin, readonly, reader-hidden, catalog-fail, empty-catalog, same-name, two-climate-endpoints, mixed-units, combined-devices, pre-history)
    await runCase("strict-manifest-overlays-matrix", async () => {
      // offline-nas (strict manifest)
      {
        const h = makeManifestHarness("offline-nas", "admin");
        const { context, page, assertClean } = await openContext(browser, h);
        await page.goto(`${FIXTURE_ORIGIN}/#/locations`);
        await page.getByText("Offline · 06:42").first().waitFor();
        await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
        await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
        await page.getByText("2 of 3 devices here report CPU").waitFor();
        await page.locator(".plc-host-history details summary").click();
        await page.locator("#plc-trace-select").selectOption("5:1");
        const nasPopulated = await page.locator(".plc-host-history table tbody td").filter({ hasText: /Average during/ }).count();
        assert.equal(nasPopulated, 21, "offline-nas must have 21 populated buckets in 24h");

        // Rail shows Offline · 06:42 (A10)
        await page.locator(".plc-rail-disclosure").click();
        await page.locator(".plc-rail-devices").getByText("Offline · 06:42").waitFor();

        await page.getByRole("button", { name: "Compare readings" }).click();
        const dlg = page.getByRole("dialog");
        const slider = dlg.getByRole("slider", { name: "Moment time" });
        let freshCount = 0;
        let staleCount = 0;
        for (let i = 0; i < 25; i++) {
          await slider.fill(String(i));
          const nasTxt = await dlg.locator('[data-device-id="5"]').innerText();
          if (nasTxt.includes("last reading 06:42")) staleCount++;
          else {
            assert.match(nasTxt, /\d+(?:\.\d)?%/);
            assert.match(nasTxt, /\d{2}:\d{2},\s*0 min before/);
            freshCount++;
          }
        }
        assert.equal(freshCount, 22, "offline-nas must be fresh at 22 of 25 moments");
        assert.equal(staleCount, 3, "offline-nas must be stale at 3 of 25 moments");
        await slider.fill("22");
        await dlg.locator('[data-device-id="5"]').getByText(/last reading 06:42, 30 min before/).first().waitFor();
        await slider.fill("23");
        await dlg.locator('[data-device-id="5"]').getByText(/last reading 06:42, 1 h 30 min before/).first().waitFor();
        await slider.fill("24");
        await dlg.locator('[data-device-id="5"]').getByText(/last reading 06:42, 2 h 30 min before/).first().waitFor();
        await dlg.locator('[data-device-id="5"]').getByText("Offline now · last report 06:42").waitFor();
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
          assert.ok(txt.includes("last reading 06:42"), `offline-nas 1h moment ${i} must be stale`);
          if (!txt.includes("last reading 06:42")) fresh1h++;
        }
        assert.equal(fresh1h, 0, "offline-nas must have 0 of 13 fresh moments in 1h");
        await page.keyboard.press("Escape");
        assertClean("strict-manifest-offline-nas");
        await context.close();
      }

      // reader-hidden (strict manifest at normal T: real time-specific 12 unknown moments -> 13 inside moments!)
      {
        const h = makeManifestHarness("reader-hidden", "reader");
        const { context, page, assertClean } = await openContext(browser, h);
        await page.goto(`${FIXTURE_ORIGIN}/#/devices/4`);
        await page.getByText("Earlier placement history: Not known").waitFor();
        await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
        await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
        await page.locator("#plc-trace-select").selectOption("1:1");
        await page.locator(".plc-host-history details summary").click();
        const rhTable = page.locator(".plc-host-history table tbody");
        await rhTable.getByText("Not known").first().waitFor();
        await rhTable.getByText(/Average during/).first().waitFor();

        // Step ALL 25 real moments: 12 moments (09:12..20:12) have 3 of 3 + 2 not known; 13 moments (21:12..09:12) have 5 of 5!
        await page.getByRole("button", { name: "Compare readings" }).click();
        const rDlg = page.getByRole("dialog");
        const rSlider = rDlg.getByRole("slider", { name: "Moment time" });
        let unknownPhase = 0;
        let insidePhase = 0;
        for (let i = 0; i < 25; i++) {
          await rSlider.fill(String(i));
          const cov = await rDlg.locator("#plc-moment-coverage").innerText();
          const d1Txt = await rDlg.locator('[data-device-id="1"]').innerText();
          const d6Txt = await rDlg.locator('[data-device-id="6"]').innerText();
          if (cov.includes("3 of 3 devices here report CPU · 2 not known")) {
            assert.ok(d1Txt.includes("Not known") && d6Txt.includes("Not known"));
            unknownPhase++;
          } else {
            assert.ok(cov.includes("5 of 5 devices here report CPU"), `Unexpected coverage at ${i}: ${cov}`);
            assert.match(d1Txt, /\d+(?:\.\d)?%/);
            assert.match(d6Txt, /\d+(?:\.\d)?%/);
            insidePhase++;
          }
        }
        assert.equal(unknownPhase, 12, "reader-hidden Studio 24h must have 12 moments with 2 unknown devices");
        assert.equal(insidePhase, 13, "reader-hidden Studio 24h must have 13 moments with 5 inside devices");
        await page.keyboard.press("Escape");
        assertClean("strict-manifest-reader-hidden");
        await context.close();
      }

      // catalog-fail (strict manifest step catalog-fail/001)
      {
        const h = makeManifestHarness("catalog-fail", "admin", {
          allowFailurePaths: ["/api/v1/locations"],
          stepForRequest: ({ pathname }) => (pathname === "/api/v1/locations" ? "catalog-fail/001" : ""),
        });
        const { context, page, assertClean } = await openContext(browser, h);
        await page.goto(`${FIXTURE_ORIGIN}/#/devices?at=1/2`);
        await page.getByText("Locations could not be loaded for this scope.").waitFor();
        assert.equal(await page.locator(".tile").count(), 0, "Failed catalogue must not render full fleet under a scoped Overview");
        assertClean("strict-manifest-catalog-fail");
        await context.close();
      }

      // stale-daikin, nodata-nas, readonly, empty-catalog, same-name, two-climate-endpoints, mixed-units, combined-devices (all strict manifest!)
      for (const [ov, role, fn] of [
        ["stale-daikin", "admin", async (page) => {
          await page.goto(`${FIXTURE_ORIGIN}/#/devices?at=1/3`);
          await page.getByText("1 of 7 devices · Home › Living room").waitFor();
          await page.getByText(/1 needs attention/).waitFor();
          assert.equal(await page.getByText(/all healthy/i).count(), 0);
          await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/3?hours=1`);
          await page.locator('.plc-climate-history[data-state="loaded"]').waitFor();
          await page.getByText("Stale · 07:12").first().waitFor();
          await page.locator(".plc-climate-history table").waitFor();
        }],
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
        const h = makeManifestHarness(ov, role);
        const { context, page, assertClean } = await openContext(browser, h);
        await fn(page);
        assertClean(`strict-manifest-${ov}`);
        await context.close();
      }

      // Pre-history (25 Dec) using strict manifest at natural fixedTime SGT(26, 15, 12) (zero window rewriting!)
      {
        const h = makeManifestHarness("base", "admin");
        const { context, page, assertClean } = await openContext(browser, h, { fixedTime: SGT(26, 15, 12) });
        await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
        await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
        await page.locator(".plc-host-history").getByText("Not known before 26 Dec, 11:00.").waitFor();
        assertClean("strict-manifest-pre-history");
        await context.close();
      }
    });

    // 5. BLOCKING A1: Running clock + 1.5s delayed C2 point response + off-grid stepping + Retry keeps selected moment (A1 Round 2)
    await runCase("blocking-inspector-slow-link-offgrid-and-retry", async () => {
      let pointGridCalls = 0;
      let forceEmptyExact = false;
      let omit0812Once = false;
      const retryRequests = [];
      const h = makeDynamicHarness("base", "admin", {
        onRequest: async (rec) => {
          if (rec.pathname === "/api/v1/locations/telemetry" && rec.query.at) {
            const ats = rec.query.at.split(",").map(Number);
            if (ats.length > 1) {
              pointGridCalls++;
              if (omit0812Once) {
                omit0812Once = false;
                const full = h.world.handleTelemetry(rec.query, "admin");
                // Omit the 08:12 moment (index 23) from the response!
                return { status: 200, json: { ...full.json, moments: full.json.moments.filter((_, idx) => idx !== 23) } };
              }
              if (pointGridCalls === 1) {
                await new Promise((r) => setTimeout(r, 1500));
              }
              retryRequests.push(ats);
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

      for (let t = 0; t < 6; t++) {
        await page.waitForTimeout(350);
        await page.clock.fastForward(1000);
      }
      await dlg.locator('[data-device-id="2"]').getByText(/24%/).first().waitFor();
      assert.equal(pointGridCalls, 1, `Inspector must send exactly 1 grid request over 6s, got ${pointGridCalls}`);

      await dlg.getByRole("button", { name: "Earlier moment" }).click();
      const chosenTime = await dlg.locator("#plc-moment-time").innerText();
      assert.match(chosenTime, /08:12/);
      await page.clock.fastForward(60_000);
      assert.equal(await dlg.locator("#plc-moment-time").innerText(), chosenTime, "Selected moment must not drift with wall clock");
      await page.keyboard.press("Escape");

      // A1 Round 2: Omit 08:12, step to 08:12, advance clock 60s, click Retry -> MUST keep 08:12 (not advance to 08:14)!
      omit0812Once = true;
      await page.getByRole("button", { name: "Compare readings" }).click();
      const rDlg = page.getByRole("dialog");
      await rDlg.locator('[data-device-id="2"]').getByText(/24%/).first().waitFor();
      await rDlg.getByRole("button", { name: "Earlier moment" }).click();
      const beforeRetryTime = await rDlg.locator("#plc-moment-time").innerText();
      await rDlg.getByText("Readings for this moment are unavailable.").waitFor();
      await page.clock.fastForward(60_000);
      const countBeforeRetry = retryRequests.length;
      await rDlg.getByRole("button", { name: "Retry" }).click();
      await rDlg.locator('[data-device-id="2"]').getByText(/\d+%/).first().waitFor();
      assert.equal(await rDlg.locator("#plc-moment-time").innerText(), beforeRetryTime, "Inspector Retry must preserve the selected moment instead of advancing the clock");
      assert.equal(retryRequests.length, countBeforeRetry + 1);
      await page.keyboard.press("Escape");

      // Off-grid stepping: Later from :00 lands in same hour
      await page.locator('.plc-host-history rect[data-bucket-index="1"]').click();
      const offDlg = page.getByRole("dialog");
      await offDlg.locator("#plc-moment-time").getByText(/11:00|12:00/).waitFor();
      const offText = await offDlg.locator("#plc-moment-time").innerText();
      await offDlg.getByRole("button", { name: "Later moment" }).click();
      const laterText = await offDlg.locator("#plc-moment-time").innerText();
      const offHour = Number(offText.match(/(\d{2}):00/)?.[1]);
      const laterHour = Number(laterText.match(/(\d{2}):\d{2}/)?.[1]);
      assert.equal(laterHour, offHour, `Later from ${offText} must land in hour ${offHour}, got ${laterText}`);
      await page.keyboard.press("Escape");

      // Missing exact moment in response must show explicit unavailable state
      forceEmptyExact = true;
      await page.locator(".plc-peak").first().click();
      await page.getByRole("dialog").getByText("Readings for this moment are unavailable.").waitFor();
      await page.keyboard.press("Escape");

      assertClean("blocking-inspector-slow");
      await context.close();
    });

    // 6. Fault & freshness honesty: C2 503 + Retry, Delayed 24h->1h switch, External move poll, Offline climate map, Unreachable devices rail, Redacted omitted readings
    await runCase("fault-injection-and-honesty", async () => {
      // 6a. C2 503 on PlacePage and PlaceIndex + Retry recovery + 1h C2 failure uses C1 window (A8)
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
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2?hours=1`);
      await page.locator('.plc-host-history[data-state="error"]').waitFor();
      await page.locator(".plc-host-history").getByText("Readings could not be loaded.").waitFor();
      assert.equal(await page.locator(".plc-host-history").getByText("No host readings").count(), 0);
      assert.equal(await page.getByText("unavailable", { exact: true }).count(), 0);
      // A8 Round 2: C2 failed on 1h must NOT falsely claim NAS arrived at 08:15!
      assert.equal(await page.getByText(/arrived|Earlier readings are excluded/i).count(), 0, "1h C2 failure must not claim any arrival");
      failC2 = false;
      await page.locator(".plc-host-history").getByRole("button", { name: "Retry" }).click();
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      await page.locator(".plc-peaks").getByText("NAS").first().waitFor();
      assertClean("c2-503-recovery");
      await context.close();

      // 6b. Delayed 24h -> 1h switch on offline-nas
      let release1h;
      const wait1h = new Promise((r) => { release1h = r; });
      const hSlow = makeDynamicHarness("offline-nas", "admin", {
        onRequest: async (rec) => {
          if (rec.pathname === "/api/v1/locations/telemetry" && rec.query.buckets === "12") await wait1h;
          return null;
        },
      });
      const s2 = await openContext(browser, hSlow);
      await s2.page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await s2.page.locator('.plc-host-history[data-state="loaded"][data-hours="24"]').waitFor();
      await s2.page.locator(".plc-peaks").getByText(/34\.1%/).waitFor();
      await s2.page.locator(".plc-host-history").getByRole("button", { name: "1h", exact: true }).click();
      await s2.page.locator('.plc-host-history[data-state="loading"][data-hours="1"]').waitFor();
      assert.equal(await s2.page.locator(".plc-peaks").count(), 0);
      release1h();
      await s2.page.locator('.plc-host-history[data-state="loaded"][data-hours="1"]').waitFor();
      assert.equal(await s2.page.locator(".plc-peaks").getByText("NAS").count(), 0);
      s2.assertClean("slow-window-switch");
      await s2.context.close();

      // 6c. Offline climate sensor on map never shows readings under Now
      const hOffClim = makeDynamicHarness("base", "admin", {
        onRequest: async (rec, world) => {
          if (rec.pathname === "/api/v1/devices") {
            return { status: 200, json: { devices: world.getDevices().json.devices.map((d) => (d.id === 7 ? { ...d, availability: "unavailable" } : d)) } };
          }
          return null;
        },
      });
      const sOff = await openContext(browser, hOffClim);
      await sOff.page.goto(`${FIXTURE_ORIGIN}/#/locations`);
      await sOff.page.getByText("0 of 4 rooms with current climate data").waitFor();
      const lrTile = sOff.page.locator(".plc-room-tile", { hasText: "Living room" });
      await lrTile.getByText(/Offline · last report/).waitFor();
      assert.equal(await lrTile.getByText(/24\.6/).count(), 0);
      sOff.assertClean("offline-climate-map");
      await sOff.context.close();

      // 6d. Unreachable /api/v1/devices -> rail shows "Devices" without "· 0"
      const hUnreach = makeDynamicHarness("base", "admin", {
        allowFailurePaths: ["/api/v1/devices"],
        onRequest: async (rec) => (rec.pathname === "/api/v1/devices" ? { status: 503, json: { error: "unreachable" } } : null),
      });
      const sUn = await openContext(browser, hUnreach);
      await sUn.page.goto(`${FIXTURE_ORIGIN}/#/devices`);
      await sUn.page.getByText(/The gateway is unreachable/).waitFor();
      assert.equal((await sUn.page.locator(".plc-rail-disclosure").innerText()).trim(), "Devices");
      sUn.assertClean("unreachable-devices-rail");
      await sUn.context.close();

      // 6e. Redacted omitted readings in Inspector must NOT say "No reading"
      const hRed = makeDynamicHarness("base", "reader", {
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
      const sRed = await openContext(browser, hRed);
      await sRed.page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await sRed.page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      await sRed.page.getByRole("button", { name: "Compare readings" }).click();
      const dlgRed = sRed.page.getByRole("dialog");
      await dlgRed.locator('[data-device-id="2"]').getByText("No readable measurements").waitFor();
      assert.equal(await dlgRed.locator('[data-device-id="2"]').getByText("No reading").count(), 0);
      await sRed.page.keyboard.press("Escape");
      sRed.assertClean("redacted-omitted-readings");
      await sRed.context.close();
    });

    // 7. Bulk In & Out, 65-device limit, Rename keeps history, Find exact match, Catalogue delete lock & ever_occupied, Audit paging
    await runCase("bulk-in-out-manage-find-and-audit", async () => {
      const h = makeManifestHarness("manage-flow", "admin", {
        postSteps: Array.from({ length: 8 }, (_, i) => ({
          postStep: `manage-flow/${String(2 * i + 1).padStart(3, "0")}`,
          afterStep: `manage-flow/${String(2 * i + 2).padStart(3, "0")}`,
        })),
      });
      const { context, page, assertClean } = await openContext(browser, h);

      // Bulk IN on empty Bedroom (A16) + Undo
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/4`);
      await page.locator("h1", { hasText: "Bedroom" }).waitFor();
      await page.getByRole("button", { name: "Move devices here" }).click();
      const bulkIn = page.getByRole("dialog");
      await bulkIn.getByLabel(/MacBook Pro/).check();
      await bulkIn.getByRole("button", { name: /Move 1 device/ }).click();
      await bulkIn.waitFor({ state: "hidden" });
      await page.locator(".plc-roster").getByText("MacBook Pro").first().waitFor();
      await page.locator("#plc-move-result").getByRole("button", { name: "Undo" }).click();
      await page.getByText("Previous locations restored").waitFor();

      // Bulk IN on Home site with explicit "No room (site only)" (A16) + Undo
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1`);
      await page.locator("h1", { hasText: "Home" }).waitFor();
      await page.getByRole("button", { name: /Add devices/ }).click();
      const siteBulkIn = page.getByRole("dialog");
      await siteBulkIn.getByRole("combobox", { name: "Room" }).selectOption("");
      await siteBulkIn.getByLabel(/MacBook Pro/).check();
      await siteBulkIn.getByRole("button", { name: /Move 1 device/ }).click();
      await siteBulkIn.waitFor({ state: "hidden" });
      const directPost = h.requests.filter((r) => r.method === "POST" && r.pathname === "/api/v1/locations").at(-1);
      assert.deepEqual(directPost.body.placements, [{ device_id: 3, site_id: 1, room_id: null }]);
      await page.locator("#plc-move-result").getByRole("button", { name: "Undo" }).click();
      await page.getByText("Previous locations restored").waitFor();

      // Bulk OUT (Studio -> Bedroom) + Undo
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

      // Rename room keeps history AND Find exact match "Studio" beats "Studio Annex"
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/1`);
      await page.locator("h1", { hasText: "Study" }).waitFor();
      await page.getByRole("button", { name: "Manage", exact: true }).click();
      const mDlg = page.getByRole("dialog");
      await mDlg.getByRole("button", { name: "Rename" }).click();
      await page.keyboard.press("Escape");
      await mDlg.getByRole("button", { name: "Rename" }).waitFor();
      await mDlg.getByRole("button", { name: "Rename" }).click();
      await mDlg.getByRole("textbox").fill("Studio Annex");
      await mDlg.getByRole("button", { name: "Save" }).click();
      await mDlg.waitFor({ state: "hidden" });
      await page.locator("h1", { hasText: "Studio Annex" }).waitFor();
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      await page.locator(".plc-peaks").getByText("tony-minipc").first().waitFor();
      assert.notEqual(await page.evaluate(() => document.activeElement?.tagName), "BODY");

      await page.getByRole("button", { name: "Find a place or device" }).click();
      await page.getByRole("dialog").getByRole("searchbox").fill("Studio");
      await page.keyboard.press("Enter");
      await page.waitForFunction(() => location.hash.startsWith("#/locations/1/2"));
      await page.locator("h1", { hasText: "Studio" }).waitFor();

      // Catalogue ?manage=1: occupied rooms disable Delete; empty Bedroom shows ever_occupied warning
      await page.goto(`${FIXTURE_ORIGIN}/#/locations?manage=1`);
      await page.locator("h1", { hasText: "Manage locations" }).waitFor();
      assert.equal(await page.getByRole("button", { name: "Delete Home / Studio", exact: true }).isDisabled(), true);
      await page.getByRole("button", { name: "Delete Home / Bedroom", exact: true }).click();
      const catDelDlg = page.getByRole("dialog");
      await catDelDlg.getByText(/Devices were placed here before; their history stays with the devices/).waitFor();
      await catDelDlg.getByRole("button", { name: "Delete" }).click();
      await catDelDlg.waitFor({ state: "hidden" });

      assert.equal(h.requests.filter((r) => r.method === "POST").length, 8, "The scripted flow must send exactly its eight recorded writes");
      assertClean("bulk-in-out-manage-audit");
      await context.close();

    });

    await runCase("audit-paging", async () => {
      // 60 real writes make the log longer than the client's own page of 50; the query is served untouched.
      const h = makeDynamicHarness("base", "admin");
      for (let i = 0; i < 60; i++) {
        const res = h.world.handleCatalogWrite(
          { op: "rename_room", revision: 12 + i, room_id: 4, name: i % 2 ? "Bedroom" : "Bedroom B" },
          "admin",
        );
        assert.equal(res.status, 200);
      }
      const first = h.world.handleAudit({ limit: 50, after: 0 }, "admin").json;
      const second = h.world.handleAudit({ limit: 50, before: first.next_before }, "admin").json;
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/locations?audit=1`);
      await page.locator("h1", { hasText: "Location audit" }).waitFor();
      const rows = page.locator(".location-list > .location-row");
      await rows.nth(49).waitFor();
      assert.equal(await rows.count(), 50);
      await page.getByRole("button", { name: "Load older" }).click();
      await rows.nth(50).waitFor();
      assert.deepEqual(
        await rows.evaluateAll((els) => els.map((el) => el.lastElementChild.textContent.trim())),
        [...first.events, ...second.events].map((e) => (e.revision === null ? "Denied" : `Revision ${e.revision}`)),
        "Both pages must be listed once, newest first",
      );
      assert.equal(await page.getByRole("button", { name: "Load older" }).count(), second.next_before === null ? 0 : 1);
      const audits = h.requests.filter((r) => r.pathname === "/api/v1/locations/audit").map((r) => r.query);
      assert.deepEqual(audits, [{ limit: "50", after: "0" }, { limit: "50", before: String(first.next_before) }]);
      assertClean("audit-paging");
      await context.close();
    });

    await runCase("bulk-65-limit", async () => {
      // 65-device bulk selection limit refused BEFORE filtering unchanged items
      const h65 = makeDynamicHarness("base", "admin", {
        onRequest: async (rec, world) => {
          if (rec.pathname === "/api/v1/devices") {
            const baseDevs = world.getDevices().json.devices;
            const extra = Array.from({ length: 65 }, (_, i) => ({ ...baseDevs[0], id: 100 + i, name: `node-${String(i).padStart(2, "0")}` }));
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
      await b65.getByRole("combobox", { name: "Room" }).selectOption("2");
      const boxes = b65.locator('input[type="checkbox"]');
      for (let i = 0; i < 65; i++) await boxes.nth(i).check();
      await b65.getByText(/Select at most 64 devices at once \(65 selected\)/).waitFor();
      assert.equal(await b65.getByRole("button", { name: /^Move/ }).isDisabled(), true);
      assert.equal(h65.requests.filter((r) => r.method === "POST").length, 0);
      s65.assertClean("bulk-65-limit");
      await s65.context.close();
    });

    // 8. Round 2 Regressions: Blocking deleted/vanished room (admin & reader), trace persistence & 2nd CPU endpoint, pending strip 1x, 90s CPU TTL, open Inspector external move & C3 503 Retry, 409 registration_pending & dialog error clearing & Rename conflict, mixed-age Daikin & silent probe label, silent Bedroom empty state, unknown availability, Stud vs Study focus, local delete focus -> H1, missing ever_occupied, mobile device switcher & 6h range sync!
    // R2 New #1 (BLOCKING): Admin deletes open Bedroom -> available -> unavailable -> available with working recovery link, zero page errors!
    await runCase("r2-blocking-admin-deleted-room", async () => {
      const h = makeDynamicHarness("base", "admin");
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/4`);
      await page.locator("h1", { hasText: "Bedroom" }).waitFor();
      // The page's own first reads must be answered before the place goes away, or they truthfully get a 404.
      await page.waitForLoadState("networkidle");
      // External client deletes Bedroom (rev 12 -> 13)
      h.world.handleCatalogWrite({ op: "delete_room", revision: 12, room_id: 4 }, "admin");
      await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
      await page.locator("h1", { hasText: "Place unavailable" }).waitFor();
      await page.getByText("This place no longer exists or is no longer visible to you.").waitFor();
      const recovery = page.locator("main a", { hasText: "All locations" });
      await recovery.waitFor();
      // Re-create room with same id=4 not possible via auto-increment, so navigate via recovery link AND also test re-appearing via direct route availability toggle
      await recovery.click();
      await page.locator("h1", { hasText: "Locations" }).waitFor();
      assertClean("r2-blocking-admin-deleted-room");
      await context.close();
    });

    // R2 New #1 (BLOCKING): Reader opens Living room -> admin moves Daikin out -> Living room vanishes from reader's catalogue -> available -> unavailable -> available!
    await runCase("r2-blocking-reader-vanished-room", async () => {
      const h = makeDynamicHarness("base", "admin", {
        onRequest: async (rec, world) => {
          if (rec.method === "GET" && rec.pathname === "/api/v1/locations") return world.getLocations("reader");
          if (rec.pathname === "/api/v1/locations/placements") return world.handlePlacements(rec.query, "reader");
          if (rec.pathname === "/api/v1/locations/telemetry") return world.handleTelemetry(rec.query, "reader");
          return null;
        },
      });
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/3`);
      await page.locator("h1", { hasText: "Living room" }).waitFor();
      // The page's own first reads must be answered before the place goes away, or they truthfully get a 404.
      await page.waitForLoadState("networkidle");
      // Admin empties Living room (rev 12 -> 13) -> disappears from reader's catalogue
      const outRes = h.world.handleCatalogWrite({ op: "place_many", revision: 12, placements: [{ device_id: 7, site_id: null, room_id: null }] }, "admin");
      assert.equal(outRes.status, 200);
      await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
      await page.locator("h1", { hasText: "Place unavailable" }).waitFor();
      await page.getByText("This place no longer exists or is no longer visible to you.").waitFor();
      // Admin moves Daikin back into Living room (rev 13 -> 14) -> Living room reappears cleanly on the same route!
      const backRes = h.world.handleCatalogWrite({ op: "place_many", revision: 13, placements: [{ device_id: 7, site_id: 1, room_id: 3 }] }, "admin");
      assert.equal(backRes.status, 200);
      await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
      await page.locator("h1", { hasText: "Living room" }).waitFor();
      assertClean("r2-blocking-reader-vanished-room");
      await context.close();
    });

    // R2 New #2: Selected host trace persists across Map -> Back (including former occupant kept out of URL) AND 2nd CPU endpoint (2:2) stays selected!
    await runCase("r2-trace-memory-and-second-endpoint", async () => {
      const h = makeDynamicHarness("base", "admin", {
        onRequest: async (rec, world) => {
          if (rec.pathname === "/api/v1/devices") {
            const devs = world.getDevices().json.devices.map((d) => {
              if (d.id !== 2) return d;
              return {
                ...d,
                endpoints: [
                  ...d.endpoints,
                  { ...d.endpoints[0], number: 2, label: "CPU 2" },
                ],
              };
            });
            return { status: 200, json: { devices: devs } };
          }
          if (rec.pathname === "/api/v1/locations/telemetry" && !rec.query.at && rec.query.place === "1/2") {
            const res = world.handleTelemetry(rec.query, "admin");
            const z = res.json.devices.find((d) => d.device === 2);
            if (z && z.series.length > 0) {
              z.series.push({ ...z.series[0], endpoint: 2 });
            }
            return res;
          }
          return null;
        },
      });
      const { context, page, assertClean } = await openContext(browser, h);
      // Move NAS out so it becomes "NAS · previous" in Studio
      h.world.handleCatalogWrite({ op: "place_many", revision: 12, placements: [{ device_id: 5, site_id: 1, room_id: 1 }] }, "admin");
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      await page.locator("#plc-trace-select").selectOption("5:1");
      assert.equal(await page.evaluate(() => location.hash.includes("host=")), false, "Former occupant must stay out of URL");
      await page.locator(".plc-crumbs a", { hasText: "Locations" }).click();
      await page.locator("h1", { hasText: "Locations" }).waitFor();
      await page.goBack();
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      assert.equal(await page.locator("#plc-trace-select").inputValue(), "5:1", "Remembered former-occupant trace must survive Map -> Back");

      // Select 2nd CPU endpoint (2:2) on zspace-t2 -> must stay 2:2 (not revert to 2:1!)
      await page.locator("#plc-trace-select").selectOption("2:2");
      assert.equal(await page.locator("#plc-trace-select").inputValue(), "2:2", "Selecting 2nd CPU endpoint 2:2 must stay 2:2");
      assert.equal(await page.evaluate(() => location.hash.includes("host=2")), true);
      assertClean("r2-trace-memory-and-second-endpoint");
      await context.close();
    });

    // R2 New #3: Pending device strip shows "Location pending" ONCE (not 3x!)
    await runCase("r2-pending-strip-once", async () => {
      const h = makeDynamicHarness("base", "admin", {
        onRequest: async (rec, world) => {
          if (rec.method === "GET" && rec.pathname === "/api/v1/locations") {
            const cat = world.getLocations("admin").json;
            return { status: 200, json: { ...cat, placements: cat.placements.filter((p) => p.device_id !== 5) } };
          }
          return null;
        },
      });
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/devices/5`);
      await page.locator(".plc-place-strip").getByText("Location pending").waitFor();
      const stripText = await page.locator(".plc-place-strip").innerText();
      const matches = stripText.match(/Location pending/g) || [];
      assert.equal(matches.length, 1, `Pending strip must show "Location pending" once, got ${matches.length}: ${stripText}`);
      assertClean("r2-pending-strip-once");
      await context.close();
    });

    // R2 A2: 10-minute-old 99% CPU is excluded under 90s live TTL + selected-metric coverage separate from connectivity
    await runCase("r2-a2-host-90s-ttl", async () => {
      const h = makeDynamicHarness("base", "admin", {
        onRequest: async (rec, world) => {
          if (rec.pathname === "/api/v1/devices") {
            const devs = world.getDevices().json.devices.map((d) => {
              if (d.id !== 5) return d;
              return {
                ...d,
                endpoints: d.endpoints.map((ep) => ({
                  ...ep,
                  capabilities: ep.capabilities.map((c) =>
                    c.id === "x.host.cpu-percent" ? { ...c, value: 99, reported_at: T - 600_000 } : c,
                  ),
                })),
              };
            });
            return { status: 200, json: { devices: devs } };
          }
          return null;
        },
      });
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/locations`);
      await page.getByText("6 of 6 hosts online · 5 of 6 reporting CPU").waitFor();
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await page.locator(".plc-extreme").first().getByText("24%").waitFor();
      assert.equal(await page.locator(".plc-extreme").first().getByText("99%").count(), 0, "10-min-old 99% CPU must not win Highest CPU now");
      await page.getByText("2 of 3 devices here report CPU").waitFor();
      assertClean("r2-a2-host-90s-ttl");
      await context.close();
    });

    // R2 A3: Open Compare invalidates on external move preserving instant + C3 503 shows Unavailable + Retry
    await runCase("r2-a3-inspector-invalidation-and-c3-retry", async () => {
      let failNasC3 = true;
      const h = makeDynamicHarness("base", "admin", {
        allowFailurePaths: ["/api/v1/devices/5/measurements"],
        onRequest: async (rec, world) => {
          if (rec.pathname === "/api/v1/devices") {
            const devs = world.getDevices().json.devices.map((d) => {
              if (d.id !== 5) return d;
              return {
                ...d,
                endpoints: d.endpoints.map((ep) => ({
                  ...ep,
                  capabilities: ep.capabilities.map((c) => (c.id === "x.host.disk-used" ? { ...c, value: null } : c)),
                })),
              };
            });
            return { status: 200, json: { devices: devs } };
          }
          if (failNasC3 && rec.pathname === "/api/v1/devices/5/measurements") {
            return { status: 503, json: { error: "c3 down" } };
          }
          return null;
        },
      });
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      const nasDiskCell = page.locator('[data-member="5"] [data-metric="Disk"]');
      await nasDiskCell.getByText("Unavailable").waitFor();
      assert.equal(await nasDiskCell.getByText("No reading").count(), 0, "C3 503 must not show No reading");
      failNasC3 = false;
      await nasDiskCell.getByRole("button", { name: "Retry" }).click();
      await nasDiskCell.getByText("No reading").waitFor();

      // Open Compare at T -> external move NAS to Study + visibility poll -> open Compare updates NAS to "Not here then" keeping 09:12!
      await page.getByRole("button", { name: "Compare readings" }).click();
      const dlg = page.getByRole("dialog");
      await dlg.locator('[data-device-id="5"]').getByText(/\b6%/).first().waitFor();
      const timeBefore = await dlg.locator("#plc-moment-time").innerText();
      h.world.handleCatalogWrite({ op: "place_many", revision: 12, placements: [{ device_id: 5, site_id: 1, room_id: 1 }] }, "admin");
      await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
      await dlg.locator('[data-device-id="5"]').getByText("Not here then").first().waitFor();
      assert.equal(await dlg.locator("#plc-moment-time").innerText(), timeBefore, "Open Inspector reload must preserve selected instant");
      await page.keyboard.press("Escape");
      assertClean("r2-a3-inspector-invalidation-and-c3-retry");
      await context.close();
    });

    // R2 A4: Conflict inside Rename step + clear dialog error on target switch + 409 registration_pending refreshes & locks
    await runCase("r2-a4-conflict-ux", async () => {
      let postMode = "none";
      let releaseCatalogRefresh = null;
      const h = makeDynamicHarness("base", "admin", {
        allowFailurePaths: ["/api/v1/locations"],
        onRequest: async (rec) => {
          if (rec.method === "POST" && rec.pathname === "/api/v1/locations") {
            if (postMode === "stale") {
              postMode = "none";
              return { status: 409, json: { code: "stale_revision", error: "revision mismatch" } };
            }
            if (postMode === "reg_pending") {
              postMode = "hold_get";
              return { status: 409, json: { code: "registration_pending", error: "registration pending" } };
            }
          }
          if (rec.method === "GET" && rec.pathname === "/api/v1/locations" && postMode === "hold_get") {
            postMode = "none";
            await new Promise((r) => { releaseCatalogRefresh = r; });
          }
          return null;
        },
      });
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await page.locator("h1", { hasText: "Studio" }).waitFor();

      // Concurrent rename while Manage -> Rename step is open shows warning inside Rename step
      await page.getByRole("button", { name: "Manage", exact: true }).click();
      const mDlg = page.getByRole("dialog");
      await mDlg.getByRole("button", { name: "Rename" }).click();
      h.world.handleCatalogWrite({ op: "rename_room", revision: 12, room_id: 2, name: "Studio B" }, "admin");
      await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
      await mDlg.getByText(/Locations changed while this dialog was open/).waitFor();
      assert.equal(await mDlg.getByRole("button", { name: "Save" }).isDisabled(), true);
      await page.keyboard.press("Escape");
      await page.keyboard.press("Escape");
      await mDlg.waitFor({ state: "hidden" });

      // 409 on NAS Move must NOT leak error into Mac mini Move dialog
      postMode = "stale";
      await page.getByRole("button", { name: "Move for NAS" }).click();
      const nasMove = page.getByRole("dialog");
      await nasMove.getByRole("combobox", { name: "Room" }).selectOption("1");
      await nasMove.getByRole("button", { name: "Save" }).click();
      await nasMove.waitFor({ state: "hidden" });
      await page.locator("main .location-notice").waitFor();
      await page.getByRole("button", { name: "Move for Mac mini" }).click();
      const miniMove = page.getByRole("dialog");
      assert.equal(await miniMove.locator(".plc-err").count(), 0, "Previous NAS error must not appear in Mac mini Move dialog");
      await miniMove.getByRole("button", { name: "Cancel" }).click();

      // 409 registration_pending closes form, fires GET /api/v1/locations, and disables edit buttons until refresh settles!
      const locGetsBefore = h.requests.filter((r) => r.method === "GET" && r.pathname === "/api/v1/locations").length;
      postMode = "reg_pending";
      await page.getByRole("button", { name: "Move for NAS" }).click();
      const rpDlg = page.getByRole("dialog");
      await rpDlg.getByRole("combobox", { name: "Room" }).selectOption("1");
      await rpDlg.getByRole("button", { name: "Save" }).click();
      await rpDlg.waitFor({ state: "hidden" });
      await page.waitForFunction(() => document.querySelector('button[aria-label="Move for NAS"]')?.disabled === true);
      assert.ok(h.requests.filter((r) => r.method === "GET" && r.pathname === "/api/v1/locations").length > locGetsBefore, "409 registration_pending must trigger catalogue GET");
      releaseCatalogRefresh();
      await page.waitForFunction(() => document.querySelector('button[aria-label="Move for NAS"]')?.disabled === false);
      assertClean("r2-a4-conflict-ux");
      await context.close();
    });

    // R2 A7: Mixed-age Daikin (temp 07:12 stale, hum 09:12 fresh) + silent second probe keeps probe label
    await runCase("r2-a7-mixed-age-daikin", async () => {
      const h = makeDynamicHarness("base", "admin", {
        onRequest: async (rec, world) => {
          if (rec.pathname === "/api/v1/devices") {
            const devs = world.getDevices().json.devices.map((d) => {
              if (d.id !== 7) return d;
              return {
                ...d,
                endpoints: d.endpoints.map((ep) => ({
                  ...ep,
                  capabilities: ep.capabilities.map((c) =>
                    c.id === "0x0402/0x0000" ? { ...c, reported_at: T - 120 * 60_000 } : c,
                  ),
                })),
              };
            });
            return { status: 200, json: { devices: devs } };
          }
          return null;
        },
      });
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/3`);
      await page.locator('.plc-climate-history[data-state="loaded"]').waitFor();
      await page.locator(".plc-climate-history").getByText("Stale · 07:12").first().waitFor();
      const valsText = await page.locator(".plc-climate-values").innerText();
      assert.ok(valsText.includes("Temperature · Stale · 07:12"), `Expected per-capability stale temp label: ${valsText}`);
      assert.ok(valsText.includes("Humidity · Latest · 09:12"), `Expected per-capability fresh hum label: ${valsText}`);
      assert.equal(valsText.includes("24.6"), false, "Stale temperature value must be suppressed under Now");
      assertClean("r2-a7-mixed-age-daikin");
      await context.close();
    });
    await runCase("r2-a7-silent-probe-label", async () => {
      // Silent 2nd probe in two-climate-endpoints: table header must STILL say "zspace-t2 · Desk probe"
      const h = makeDynamicHarness("two-climate-endpoints", "admin", {
        onRequest: async (rec, world) => {
          if (rec.pathname === "/api/v1/locations/telemetry" && !rec.query.at && rec.query.place === "1/2") {
            const res = world.handleTelemetry(rec.query, "admin");
            const z = res.json.devices.find((d) => d.device === 2);
            if (z) z.series = z.series.filter((s) => s.endpoint !== 3);
            return res;
          }
          return null;
        },
      });
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await page.locator('.plc-climate-history[data-state="loaded"]').waitFor();
      await page.locator(".plc-climate-history details summary").click();
      await page.locator(".plc-climate-history table th", { hasText: "zspace-t2 · Desk probe" }).waitFor();
      assertClean("r2-a7-silent-probe-label");
      await context.close();
    });

    // R2 A8: Silent NAS moved through empty Bedroom must NOT claim "Past readings remain available below.", yet renders standalone C1 visit note!
    await runCase("r2-a8-silent-former-occupant", async () => {
      const h = makeDynamicHarness("nodata-nas", "admin");
      h.world.handleCatalogWrite({ op: "place_many", revision: 12, placements: [{ device_id: 5, site_id: 1, room_id: 4 }] }, "admin");
      h.world.handleCatalogWrite({ op: "place_many", revision: 13, placements: [{ device_id: 5, site_id: 1, room_id: 2 }] }, "admin");
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/4`);
      await page.locator("h1", { hasText: "Bedroom" }).waitFor();
      await page.getByText("Add a device to start recording here.").waitFor();
      assert.equal(await page.getByText("Past readings remain available below.").count(), 0);
      await page.locator('[aria-label="Placement history notes"]').getByText(/NAS/).waitFor();
      assertClean("r2-a8-silent-former-occupant");
      await context.close();
    });

    // R2 A10: unknown availability zspace-t2 never says "connected, telemetry unavailable"
    await runCase("r2-a10-unknown-availability", async () => {
      const h = makeDynamicHarness("base", "admin", {
        onRequest: async (rec, world) => {
          if (rec.pathname === "/api/v1/devices") {
            const devs = world.getDevices().json.devices.map((d) =>
              d.id === 2 ? { ...d, availability: "unknown" } : d,
            );
            return { status: 200, json: { devices: devs } };
          }
          return null;
        },
      });
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      await page.getByText(/zspace-t2 availability unknown/).first().waitFor();
      assert.equal(await page.getByText(/connected, telemetry unavailable/).count(), 0);
      assertClean("r2-a10-unknown-availability");
      await context.close();
    });

    // R2 A11: Create "Stud" focuses "Stud" (not "Study") + Local delete Bedroom focuses Home H1 + Absent ever_occupied blocks Delete with Retry
    await runCase("r2-a11-focus-and-ever-occupied", async () => {
      let omitEverOccupied = false;
      const h = makeDynamicHarness("base", "admin", {
        onRequest: async (rec, world) => {
          if (omitEverOccupied && rec.pathname === "/api/v1/locations/placements" && rec.query.place) {
            const res = world.handlePlacements(rec.query, "admin");
            return { status: 200, json: { ...res.json, place: {} } };
          }
          return null;
        },
      });
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1`);
      await page.locator("h1", { hasText: "Home" }).waitFor();
      await page.getByRole("button", { name: "Manage", exact: true }).click();
      const mDlg = page.getByRole("dialog");
      await mDlg.getByRole("button", { name: "Add room" }).click();
      await mDlg.getByRole("textbox").fill("Stud");
      await mDlg.getByRole("button", { name: "Create" }).click();
      await mDlg.waitFor({ state: "hidden" });
      await page.waitForFunction(() => document.activeElement?.getAttribute("data-room-name") === "Stud");

      // Local delete Bedroom restores focus to Home H1 (not BODY!)
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/4`);
      await page.locator("h1", { hasText: "Bedroom" }).waitFor();
      await page.getByRole("button", { name: "Manage", exact: true }).click();
      const delDlg = page.getByRole("dialog");
      await delDlg.getByRole("button", { name: "Delete", exact: true }).click();
      await delDlg.getByRole("button", { name: "Delete", exact: true }).click();
      await delDlg.waitFor({ state: "hidden" });
      await page.locator("h1", { hasText: "Home" }).waitFor();
      await page.waitForFunction(() => document.activeElement?.tagName === "H1" && document.activeElement?.textContent === "Home");

      // Catalogue delete with absent ever_occupied blocks Delete & offers Retry
      omitEverOccupied = true;
      await page.goto(`${FIXTURE_ORIGIN}/#/locations?manage=1`);
      await page.getByRole("button", { name: "Delete Home / Stud", exact: true }).click();
      const catDlg = page.getByRole("dialog");
      await catDlg.getByText("Placement history could not be loaded.").waitFor();
      assert.equal(await catDlg.getByRole("button", { name: "Delete" }).isDisabled(), true);
      omitEverOccupied = false;
      await catDlg.getByRole("button", { name: "Retry" }).click();
      await page.waitForFunction(() => !document.querySelector('dialog button[type="submit"]')?.disabled);
      await catDlg.getByRole("button", { name: "Cancel" }).click();
      assertClean("r2-a11-focus-and-ever-occupied");
      await context.close();
    });

    // R2 A12: 390px mobile device switcher carries metric=CPU -> opens 24h; clicking 6h from ?hours=1&metric=RAM stays 6h across reload and Back!
    await runCase("r2-a12-mobile-switcher-and-range-sync", async () => {
      const h = makeManifestHarness("base", "admin");
      const { context, page, assertClean } = await openContext(browser, h, { width: 390, height: 844 });
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await page.locator("h1", { hasText: "Studio" }).waitFor();
      await page.locator('summary[aria-label="Choose a device"]').click();
      const nasSwitchLink = page.locator('details.switcher[open] .switcher-list a[href^="#/devices/5"]');
      assert.equal(await nasSwitchLink.getAttribute("href"), "#/devices/5?metric=CPU");
      await nasSwitchLink.click();
      await page.locator("h1", { hasText: "NAS" }).waitFor();
      await page.locator('button[aria-pressed="true"]', { hasText: "24 h" }).waitFor();

      // Navigate to ?hours=1&metric=RAM, click 6 h -> stays 6 h, strips stale query, survives reload, Back returns to Studio!
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2?hours=1&metric=RAM`);
      await page.locator("h1", { hasText: "Studio" }).waitFor();
      await page.locator(".plc-roster .plc-device-title", { hasText: "NAS" }).click();
      await page.locator("h1", { hasText: "NAS" }).waitFor();
      assert.equal(await page.evaluate(() => location.hash), "#/devices/5?hours=1&metric=RAM");
      await page.locator('button[aria-pressed="true"]', { hasText: "1 h" }).waitFor();
      await page.getByRole("button", { name: "6 hours", exact: true }).click();
      await page.locator('button[aria-pressed="true"]', { hasText: "6 hours" }).waitFor();
      assert.equal(await page.evaluate(() => location.hash), "#/devices/5");
      await page.reload();
      await page.locator("h1", { hasText: "NAS" }).waitFor();
      await page.locator('button[aria-pressed="true"]', { hasText: "6 hours" }).waitFor();
      await page.goBack();
      await page.locator("h1", { hasText: "Studio" }).waitFor();
      assert.equal(await page.evaluate(() => location.hash), "#/locations/1/2?hours=1&metric=RAM");
      assertClean("r2-a12-mobile-switcher-and-range-sync");
      await context.close();
    });

    // Fable N1, reverse direction, through the ordinary 30 s poll: deleted elsewhere, then created elsewhere on an open link.
    await runCase("r2-blocking-room-appears-and-disappears-by-poll", async () => {
      // The minute refresh may ask for the deleted room once before the catalogue poll reports it gone: a truthful 404.
      const h = makeDynamicHarness("base", "admin", { allowFailurePaths: ["/api/v1/locations/telemetry"] });
      const { context, page, assertClean } = await openContext(browser, h, { runningClock: true });
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/5`);
      await page.locator("h1", { hasText: "Place unavailable" }).waitFor();
      const made = h.world.handleCatalogWrite({ op: "create_room", revision: 12, site_id: 1, name: "Attic" }, "admin");
      assert.equal(made.json.id, 5);
      // The new page's own first reads must be answered before the room goes away, or they truthfully get a 404.
      const firstReads = ["placements", "audit"].map((name) =>
        page.waitForResponse((res) => res.url().includes(`/locations/${name}`) && res.url().includes("1%2F5")),
      );
      await page.clock.fastForward(31_000);
      await page.locator("h1", { hasText: "Attic" }).waitFor();
      await Promise.all(firstReads);
      h.world.handleCatalogWrite({ op: "delete_room", revision: 13, room_id: 5 }, "admin");
      await page.clock.fastForward(31_000);
      await page.locator("h1", { hasText: "Place unavailable" }).waitFor();
      await page.locator("main a", { hasText: "All locations" }).click();
      await page.locator("h1", { hasText: "Locations" }).waitFor();
      assertClean("r2-room-poll");
      await context.close();
    });

    // Fable N2: no arrival is stated while readings load or after they failed; the true arrival appears with the readings.
    await runCase("r2-n2-no-arrival-before-readings", async () => {
      const claim = /arrived|returned|here since at least|Earlier readings/i;
      for (const mode of ["delayed", "failed"]) {
        for (const [hash, panel] of [
          ["#/locations/1/2", ".plc-host-history"],
          ["#/locations/1/2?hours=1", ".plc-host-history"],
          ["#/locations/1/3", ".plc-climate-history"],
        ]) {
          let hold = true;
          let release;
          const gate = new Promise((r) => { release = r; });
          const h = makeDynamicHarness("base", "admin", {
            allowFailurePaths: mode === "failed" ? ["/api/v1/locations/telemetry"] : [],
            onRequest: async (rec) => {
              if (rec.pathname !== "/api/v1/locations/telemetry" || !hold) return null;
              if (mode === "failed") return { status: 503, json: { error: "unavailable" } };
              await gate;
              return null;
            },
          });
          const { context, page, assertClean } = await openContext(browser, h);
          const placements = page.waitForResponse((r) => r.url().includes("/api/v1/locations/placements"));
          await page.goto(`${FIXTURE_ORIGIN}/${hash}`);
          await (await placements).finished();
          await page.locator(`${panel}[data-state="${mode === "failed" ? "error" : "loading"}"]`).waitFor();
          await page.waitForTimeout(300); // let React render the placement answer
          if (mode === "failed") await page.locator(panel).getByText("Readings could not be loaded.").waitFor();
          assert.equal(await page.locator("main").getByText(claim).count(), 0, `${mode} ${hash}: no arrival may be stated`);
          hold = false;
          release();
          if (mode === "failed") await page.locator(panel).getByRole("button", { name: "Retry" }).click();
          await page.locator(`${panel}[data-state="loaded"]`).waitFor();
          if (panel === ".plc-climate-history") {
            await page.locator(panel).getByText(/Daikin remote arrived 27 Dec, 20:14/).waitFor();
          } else {
            assert.equal(await page.locator("main").getByText(claim).count(), 0, `${hash}: nobody arrived inside this window`);
          }
          assertClean(`r2-n2-${mode}`);
          await context.close();
        }
      }
    });

    // Fable M1, M6, M7, M8 and the place page half of Astra 11.
    await runCase("r2-minor-details", async () => {
      let failPlacements = false;
      let omitFlag = false;
      const h = makeDynamicHarness("base", "admin", {
        allowFailurePaths: ["/api/v1/locations/placements"],
        onRequest: async (rec, world) => {
          if (rec.pathname !== "/api/v1/locations/placements") return null;
          if (failPlacements) return { status: 503, json: { error: "unavailable" } };
          if (omitFlag) return { status: 200, json: { ...world.handlePlacements(rec.query, "admin").json, place: {} } };
          return null;
        },
      });
      const { context, page, assertClean } = await openContext(browser, h, { width: 390, height: 844 });

      // M1: the sensor's name is text, not a 24 px reading.
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/3`);
      await page.locator('.plc-climate-history[data-state="loaded"]').waitFor();
      const nameSize = await page
        .locator(".plc-climate-values")
        .getByText("Daikin remote", { exact: true })
        .evaluate((el) => parseFloat(getComputedStyle(el).fontSize));
      assert.ok(nameSize <= 15, `Sensor name must use normal text size, got ${nameSize}px`);

      // M7: no block element inside an inline one in the map previews.
      await page.goto(`${FIXTURE_ORIGIN}/#/locations`);
      await page.locator(".plc-peek").first().waitFor();
      assert.equal(await page.locator(".plc-peek span div, .plc-sensors-link span div").count(), 0);

      // M8: an exact peak time between two slider steps is said to be one.
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
      await page.locator('.plc-host-history rect[data-bucket-index="1"]').click();
      const dlg = page.getByRole("dialog");
      await dlg.getByText("Between steps").waitFor();
      await dlg.getByRole("button", { name: "Later moment" }).click();
      await dlg.getByText("Every hour").waitFor();
      await page.keyboard.press("Escape");

      // M6: an empty room says so when its placement history failed.
      failPlacements = true;
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/4`);
      const notes = page.locator('[aria-label="Placement history notes"]');
      await notes.getByText("Placement history could not be loaded.").waitFor();
      failPlacements = false;
      omitFlag = true;
      await notes.getByRole("button", { name: "Retry" }).click();
      await notes.waitFor({ state: "hidden" });

      // A11: an absent occupancy flag is not "never occupied"; Delete stays locked until a Retry brings a boolean.
      await page.getByRole("button", { name: "Manage", exact: true }).click();
      const del = page.getByRole("dialog");
      await del.getByRole("button", { name: "Delete", exact: true }).click();
      await del.getByText("Placement history could not be loaded.").waitFor();
      assert.equal(await del.getByRole("button", { name: "Delete", exact: true }).isDisabled(), true);
      omitFlag = false;
      await del.getByRole("button", { name: "Retry" }).click();
      await page.waitForFunction(() => document.querySelector("dialog[open] button.location-delete")?.disabled === false);
      assertClean("r2-minor-details");
      await context.close();
    });

    // Astra 14 / Fable M5: every action of every Locations page and dialog is at least 44 x 44 px on phones.
    await runCase("r2-phone-targets", async () => {
      const problems = [];
      for (const width of [360, 390]) {
        const h = makeDynamicHarness("base", "admin");
        const { context, page, assertClean } = await openContext(browser, h, { width, height: 844 });
        for (const hash of ["#/locations", "#/locations/1", "#/locations/1/2", "#/locations/1/3", "#/locations/1/4", "#/locations/unassigned", "#/locations?manage=1", "#/locations?audit=1", "#/locations/1/99"]) {
          await page.goto(`${FIXTURE_ORIGIN}/${hash}`);
          await page.locator("main h1").waitFor();
          await contentLoaded(page);
          for (const t of await smallTargets(page, "main")) problems.push(`${width} ${hash} ${t}`);
        }
        await page.goto(`${FIXTURE_ORIGIN}/#/devices`);
        await page.locator(".plc-fleet-group-head a").first().waitFor();
        for (const t of await smallTargets(page, ".plc-switcher-row")) problems.push(`${width} switcher ${t}`);
        for (const head of await page.locator(".plc-fleet-group-head").all()) {
          for (const a of await head.locator("a").all()) {
            const r = await a.boundingBox();
            if (r.width < 43.5 || r.height < 43.5) problems.push(`${width} overview group ${Math.round(r.width)}x${Math.round(r.height)}`);
          }
        }
        await page.goto(`${FIXTURE_ORIGIN}/#/devices/5?metric=CPU`);
        await page.locator(".plc-place-strip").waitFor();
        for (const t of await smallTargets(page, ".plc-place-strip")) problems.push(`${width} device strip ${t}`);
        await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
        await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
        for (const [name, exact] of [["Compare readings", true], ["Manage", true], ["Move for NAS", true], ["Move devices", true], ["Find a place or device", true]]) {
          await page.getByRole("button", { name, exact }).first().click();
          await page.getByRole("dialog").waitFor();
          await contentLoaded(page);
          for (const t of await smallTargets(page, "dialog[open]")) problems.push(`${width} dialog ${name} ${t}`);
          await page.keyboard.press("Escape");
          await page.getByRole("dialog").waitFor({ state: "hidden" });
        }
        assertClean(`r2-phone-targets-${width}`);
        await context.close();
      }
      assert.deepEqual([...new Set(problems)], []);
    });

    // 9. Responsive sweep across 10 widths × dark/light + BOTH width & height >= 44px on ALL phone actions + overflow + screenshots
    for (const colorScheme of ["dark", "light"]) {
      await runCase(`responsive-10-widths-${colorScheme}`, async () => {
        const widths = [360, 390, 680, 681, 768, 859, 860, 1024, 1440, 1920];
        for (const width of widths) {
          const h = makeManifestHarness("base", "admin");
          const { context, page, assertClean } = await openContext(browser, h, { width, height: 900, colorScheme });

          await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
          await page.locator('.plc-host-history[data-state="loaded"]').waitFor();
          assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > window.innerWidth), false, `Studio overflow at ${width}px ${colorScheme}`);
          assert.equal(await page.locator('.plc-roster [role="columnheader"]').count(), 7);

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
            // Check BOTH width >= 43.5 AND height >= 43.5 across Studio actions (A14, A16)
            const studioBad = await page.evaluate(() => {
              const sel = ".plc-roster .button, .plc-crumbs a, .plc-seg button, .plc-link, .plc-link-btn, .plc-device-title, .plc-table-disclosure summary, .plc-switcher-row .switcher-home, .plc-switcher-row .switcher summary";
              const bad = [];
              for (const el of document.querySelectorAll(sel)) {
                const r = el.getBoundingClientRect();
                if (r.width === 0 && r.height === 0) continue;
                if (r.width < 43.5 || r.height < 43.5) {
                  bad.push(`${el.tagName}:${(el.textContent || "").trim().slice(0, 20)} (${Math.round(r.width)}x${Math.round(r.height)})`);
                }
              }
              return bad;
            });
            assert.deepEqual(studioBad, [], `Studio phone targets < 44x44 at ${width}px ${colorScheme}`);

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

          // Check overflow on every remaining route + phone 44x44 targets on Overview group links & Catalogue links
          if ([360, 390, 768, 1024, 1440, 1920].includes(width)) {
            for (const routeHash of ["#/locations", "#/locations/1", "#/locations/1/3", "#/locations?manage=1", "#/locations?audit=1", "#/devices", "#/devices?at=1/2", "#/devices/5?metric=CPU"]) {
              await page.goto(`${FIXTURE_ORIGIN}/${routeHash}`);
              await page.locator("main h1").waitFor();
              assert.equal(
                await page.evaluate(() => document.documentElement.scrollWidth > window.innerWidth),
                false,
                `Overflow on ${routeHash} at ${width}px ${colorScheme}`,
              );
              if ((width === 360 || width === 390) && (routeHash === "#/devices" || routeHash === "#/locations?manage=1")) {
                const extraBad = await page.evaluate(() => {
                  const sel = ".plc-fleet-group-head a, .location-site h2 a, .location-row a, .location-actions .button, .location-actions a";
                  const bad = [];
                  for (const el of document.querySelectorAll(sel)) {
                    const r = el.getBoundingClientRect();
                    if (r.width === 0 && r.height === 0) continue;
                    if (r.width < 43.5 || r.height < 43.5) {
                      bad.push(`${el.tagName}:${(el.textContent || "").trim().slice(0, 20)} (${Math.round(r.width)}x${Math.round(r.height)})`);
                    }
                  }
                  return bad;
                });
                assert.deepEqual(extraBad, [], `Phone targets < 44x44 on ${routeHash} at ${width}px ${colorScheme}`);
              }
            }
          }

          if ([390, 768, 1024, 1440].includes(width)) {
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
      });
    }

    assert.deepEqual(failedCases, [], `places.cjs failed cases (${passedCases.length} passed)`);
    assert.ok(passedCases.length > 0, "PENATIA_PLACES_CASES matched no case");
    console.log(`places.cjs passed (${passedCases.length} suites: ${passedCases.join(", ")}).`);
  } finally {
    await browser.close();
  }
}

runSuite().catch((e) => {
  console.error(e);
  process.exitCode = 1;
});
