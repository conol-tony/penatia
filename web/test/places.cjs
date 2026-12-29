// Comprehensive Playwright browser suite for penatia#18 (Locations web).
// Run after `npm run build` with Playwright on NODE_PATH.
// Uses pinned clock T = Mon 28 Dec 2026, 09:12 SGT and intercepts built assets + Contract C API.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { chromium } = require("playwright");
const { createWorld, T, SGT } = require("./fixtures/places/engine.cjs");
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

function makeHarness(overlay = "base", role = "admin", opts = {}) {
  const world = createWorld(overlay, role);
  const manifest = loadManifest();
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
    requests.push({ method, pathname, query: queryObj, canonicalQuery: canonicalQuery(url.searchParams), body: postBody });

    const reply = (res) => route.fulfill({ status: res.status, json: res.json });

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
      // Allow custom pre-history window override for 25 Dec test
      if (opts.forcePreHistoryFrom && queryObj.place) {
        queryObj.from = String(opts.forcePreHistoryFrom);
      }
      if (opts.forceWindowFrom && queryObj.device_id) {
        queryObj.from = String(opts.forceWindowFrom);
      }
      return reply(world.handlePlacements(queryObj, role));
    }
    if (pathname === "/api/v1/locations/telemetry") {
      if (opts.forcePreHistoryFrom && queryObj.from && !queryObj.at) {
        // Shift bucket window to start 25 Dec so early buckets fall before known_since!
        queryObj.from = String(opts.forcePreHistoryFrom);
      }
      if (opts.forceWindowFrom && queryObj.from && !queryObj.at) {
        queryObj.from = String(opts.forceWindowFrom);
      }
      return reply(world.handleTelemetry(queryObj, role));
    }
    if (pathname === "/api/v1/locations/audit") {
      if (opts.auditPageLimit && queryObj.after === "0") {
        queryObj.limit = String(opts.auditPageLimit);
      }
      if (opts.auditPageLimit && queryObj.before) {
        queryObj.limit = String(opts.auditPageLimit);
      }
      return reply(world.handleAudit(queryObj, role));
    }
    const measMatch = /^\/api\/v1\/devices\/(\d+)\/measurements$/.exec(pathname);
    if (measMatch) {
      return reply(world.handleMeasurements(Number(measMatch[1]), queryObj));
    }
    const devTelemMatch = /^\/api\/v1\/devices\/(\d+)\/telemetry$/.exec(pathname);
    if (devTelemMatch) {
      return reply(world.handleDeviceTelemetry(Number(devTelemMatch[1]), queryObj));
    }
    if (pathname === "/api/v1/audit") {
      return reply({ status: 200, json: { audit: [] } });
    }
    return reply({ status: 404, json: { error: "not found" } });
  }

  return { world, manifest, requests, externalRequests, expectedFailedUrls, routeHandler };
}

async function openContext(browser, harness, { width = 1440, height = 900, colorScheme = "dark", plantLegacyStorage = false } = {}) {
  const context = await browser.newContext({
    viewport: { width, height },
    colorScheme,
    reducedMotion: "reduce",
    timezoneId: "Asia/Singapore",
    locale: "en-GB",
  });
  const page = await context.newPage();
  page.setDefaultTimeout(20_000);
  await page.clock.setFixedTime(T);

  const consoleErrors = [];
  const pageErrors = [];
  const unexpectedFailures = [];

  page.on("pageerror", (e) => pageErrors.push(e.message));
  page.on("console", (msg) => {
    if (msg.type() === "error") {
      const text = msg.text();
      // Chromium emits a resource error line when a deliberately provoked 503/403 occurs.
      if (harness.expectedFailedUrls.size > 0 && /status of (403|404|503)/.test(text)) return;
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
  let checks = 0;
  const check = (cond, msg) => {
    assert.ok(cond, msg);
    checks++;
  };

  try {
    // --- 0. Verify manifest standalone entries exist and match §8.1 lookup ---
    {
      const m = loadManifest();
      const baseAdminLoc = lookupResponse(m, { overlay: "base", role: "admin", method: "GET", path: "/api/v1/locations", query: "", step: "" });
      check(baseAdminLoc.json.revision === 12 && baseAdminLoc.json.sites.length === 1, "manifest base admin locations");
      const baseReaderLoc = lookupResponse(m, { overlay: "base", role: "reader", method: "GET", path: "/api/v1/locations", query: "", step: "" });
      check(baseReaderLoc.json.can_manage === false && baseReaderLoc.json.rooms.length === 3, "manifest base reader hides empty Bedroom");
      const moveStep1 = lookupResponse(m, { overlay: "move-nas", role: "admin", method: "POST", path: "/api/v1/locations", query: "", step: "move-nas/001" });
      check(moveStep1.json.revision === 13, "manifest move-nas/001");
      const moveStep3 = lookupResponse(m, { overlay: "move-nas", role: "admin", method: "POST", path: "/api/v1/locations", query: "", step: "move-nas/003" });
      check(moveStep3.json.revision === 14, "manifest move-nas/003");
    }

    // --- 1. Base map, legacy sessionStorage cleanup, Find (one Escape L2 + Enter ranking), Studio, Living room, Home peaks, Inspector ---
    {
      const h = makeHarness("base", "admin");
      const { context, page, assertClean } = await openContext(browser, h, {
        width: 1440,
        height: 900,
        colorScheme: "dark",
        plantLegacyStorage: true,
      });

      await page.goto(`${FIXTURE_ORIGIN}/#/locations`);
      await page.getByText("6 of 7 placed").waitFor();
      await page.getByText("1 of 4 rooms with current climate data").waitFor();
      check(true, "base map coverage summary rendered");

      // Legacy sessionStorage keys removed; unrelated key preserved
      const storageState = await page.evaluate(() => ({
        filter: sessionStorage.getItem("penatia.locations.filter"),
        grouped: sessionStorage.getItem("penatia.locations.grouped"),
        unrelated: sessionStorage.getItem("unrelated.keep"),
      }));
      assert.equal(storageState.filter, null, "legacy filter key must be removed");
      assert.equal(storageState.grouped, null, "legacy grouped key must be removed");
      assert.equal(storageState.unrelated, "preserved", "unrelated sessionStorage key must survive");
      checks += 3;

      await page.screenshot({ path: path.join(SHOTS_DIR, "places-map-1440-dark.png"), fullPage: true });

      // Disk metric switches tile telemetry to ratio request!
      await page.getByRole("group", { name: "Host metric" }).getByRole("button", { name: "Disk" }).click();
      await page.waitForTimeout(200);
      check(
        h.requests.some((r) => r.pathname === "/api/v1/locations/telemetry" && r.query.ratios === "x.host.disk-used:x.host.disk-total"),
        "Disk metric must request C2 ratio",
      );
      await page.getByRole("group", { name: "Host metric" }).getByRole("button", { name: "CPU" }).click();

      // L2: Find closes on ONE Escape after typing "nas" and returns focus to Find button
      const findBtn = page.getByRole("button", { name: "Find a place or device" });
      await findBtn.focus();
      await findBtn.click();
      const findInput = page.getByRole("searchbox", { name: "Search sites, rooms or devices" });
      await findInput.fill("nas");
      await page.keyboard.press("Escape");
      await page.getByRole("dialog").waitFor({ state: "hidden" });
      const activeLabel = await page.evaluate(() => document.activeElement?.getAttribute("aria-label"));
      assert.equal(activeLabel, "Find a place or device", "one Escape in Find must close and restore focus");
      checks++;

      // Find "nas" + Enter opens NAS device page
      await findBtn.click();
      await findInput.fill("nas");
      await page.keyboard.press("Enter");
      await page.locator("h1", { hasText: "NAS" }).waitFor();
      await page.getByText(/Placed 26 Dec, 11:34/).waitFor();
      await page.getByText(/Also in Studio/).waitFor();
      checks += 2;
      await page.screenshot({ path: path.join(SHOTS_DIR, "places-device-1440-dark.png"), fullPage: true });

      // Navigate to Studio via breadcrumb
      await page.getByRole("navigation", { name: "Device location" }).getByRole("link", { name: "Studio" }).click();
      await page.locator("h1", { hasText: "Studio" }).waitFor();
      await page.getByText("3 of 3 devices here report CPU").waitFor();
      const readNowText = await page.locator(".plc-read-now").innerText();
      assert.match(readNowText, /Highest CPU now[\s\S]*24%[\s\S]*zspace-t2/);
      assert.match(readNowText, /Fullest disk[\s\S]*67%[\s\S]*NAS/);
      checks += 2;
      await page.screenshot({ path: path.join(SHOTS_DIR, "places-studio-1440-dark.png"), fullPage: true });

      // Check bucket labels in View as table ("Average during" / "Maximum during")
      await page.locator(".plc-host-history details summary").click();
      const tableText = await page.locator(".plc-host-history table").innerText();
      assert.match(tableText, /Average during/);
      assert.match(tableText, /Maximum during/);
      checks += 2;

      // Open moment comparison from roster "Compare readings" button
      await page.getByRole("button", { name: "Compare readings" }).click();
      const dlg = page.getByRole("dialog");
      await dlg.getByText("Each device's last reading at or before this moment.").waitFor();
      await dlg.getByText("3 of 3 devices here report CPU").waitFor();
      // Verify 25 ascending instants sent in C2 point mode
      const pointReq = h.requests.find((r) => r.pathname === "/api/v1/locations/telemetry" && r.query.at && r.query.at.split(",").length === 25);
      assert.ok(pointReq, "24h moment comparison must send 25 instants");
      const instants = pointReq.query.at.split(",").map(Number);
      for (let i = 1; i < instants.length; i++) assert.ok(instants[i] > instants[i - 1], "instants must be strictly ascending");
      checks += 2;
      await page.screenshot({ path: path.join(SHOTS_DIR, "places-inspector-1440-dark.png") });
      await page.keyboard.press("Escape");
      await dlg.waitFor({ state: "hidden" });

      // Home peak list: opens 00:12 (zspace-t2 35.6%) and 16:12 (NAS 34.1%)
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1`);
      await page.locator("h1", { hasText: "Home" }).waitFor();
      const peakButtons = page.locator(".plc-peak");
      await peakButtons.first().waitFor();
      assert.match(await peakButtons.nth(0).innerText(), /zspace-t2[\s\S]*35\.6%/);
      assert.match(await peakButtons.nth(1).innerText(), /NAS[\s\S]*34\.1%/);
      await peakButtons.nth(0).click();
      await dlg.getByText(/28 Dec 00:12/).waitFor();
      await page.keyboard.press("Escape");
      await peakButtons.nth(1).click();
      await dlg.getByText(/27 Dec 16:12/).waitFor();
      await page.keyboard.press("Escape");
      checks += 4;

      // Living room 24h: 14 of 24 buckets, 10 Outside placement, "from 20:14", Daikin CPU unsupported in Inspector
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/3`);
      await page.locator("h1", { hasText: "Living room" }).waitFor();
      assert.equal(await page.locator(".plc-host-history").count(), 0, "Living room has no host history block");
      // Check A5: climate numerals compute to body text colour
      const colors = await page.evaluate(() => {
        const body = getComputedStyle(document.body).color;
        const val = document.querySelector(".plc-climate-values strong");
        return { body, val: val ? getComputedStyle(val).color : null };
      });
      assert.equal(colors.val, colors.body, "A5: climate numerals must compute to body text colour");
      await page.locator(".plc-climate-history details summary").click();
      const lrRows = await page.locator(".plc-climate-history tbody tr").allInnerTexts();
      const outsideCount = lrRows.filter((t) => t.includes("Outside placement")).length;
      const populatedCount = lrRows.filter((t) => t.includes("Average during")).length;
      assert.equal(populatedCount, 14, `Living room must have 14 populated buckets, got ${populatedCount}`);
      assert.equal(outsideCount, 10, `Living room must have 10 Outside placement buckets, got ${outsideCount}`);
      assert.ok(lrRows.some((t) => t.includes("from 20:14")), "Living room first populated bucket must say from 20:14");
      checks += 5;

      // Living room CPU comparison in Inspector: Daikin remote says "Not measured by this device"
      await page.getByRole("button", { name: "Compare readings" }).click();
      await dlg.getByRole("group", { name: "Focus metric" }).getByRole("button", { name: "CPU" }).click();
      await dlg.getByText("0 of 1 devices here report CPU").waitFor();
      await dlg.getByText("Not measured by this device").first().waitFor();
      await page.keyboard.press("Escape");
      checks += 2;

      // Study 24h: Mac mini is NOT listed in Study's roster or 24h history (it left on 26 Dec)
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/1`);
      await page.locator("h1", { hasText: "Study" }).waitFor();
      assert.equal(await page.locator(".plc-roster").getByText("Mac mini").count(), 0, "Mac mini must not appear in Study roster");
      assert.equal(await page.locator(".plc-host-history").getByText("Mac mini").count(), 0, "Mac mini must not appear in Study 24h history");
      checks++;

      // Query state round-trip: place -> device -> place keeps hours, metric, climate; direct link survives reload; host dropped from device hash
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2?hours=1&metric=RAM&climate=humidity`);
      await page.locator("h1", { hasText: "Studio" }).waitFor();
      await page.locator(".plc-roster").getByRole("link", { name: "Mac mini" }).click();
      await page.locator("h1", { hasText: "Mac mini" }).waitFor();
      assert.equal(await page.evaluate(() => location.hash), "#/devices/4?hours=1&metric=RAM&climate=humidity");
      await page.getByRole("navigation", { name: "Device location" }).getByRole("link", { name: "Studio" }).click();
      assert.equal(await page.evaluate(() => location.hash), "#/locations/1/2?hours=1&metric=RAM&climate=humidity");

      // Direct link with host=5 on device hash drops host=5 and survives reload
      await page.goto(`${FIXTURE_ORIGIN}/#/devices/4?hours=1&metric=RAM&host=5`);
      await page.locator("h1", { hasText: "Mac mini" }).waitFor();
      await page.waitForFunction(() => location.hash === "#/devices/4?hours=1&metric=RAM");
      assert.equal(await page.getByRole("button", { name: "1 hour" }).getAttribute("aria-pressed"), "true");
      await page.reload();
      await page.locator("h1", { hasText: "Mac mini" }).waitFor();
      assert.equal(await page.evaluate(() => location.hash), "#/devices/4?hours=1&metric=RAM");
      assert.equal(await page.getByRole("button", { name: "1 hour" }).getAttribute("aria-pressed"), "true");

      // Stale host on place page is dropped
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2?host=999`);
      await page.locator("h1", { hasText: "Studio" }).waitFor();
      await page.waitForFunction(() => location.hash === "#/locations/1/2");
      checks += 6;

      // Overview scoped (?at=1/2, ?at=1, ?at=1/direct, All locations clears scope)
      await page.goto(`${FIXTURE_ORIGIN}/#/devices?at=1/2`);
      await page.getByText("3 of 7 devices · Home › Studio").waitFor();
      await page.screenshot({ path: path.join(SHOTS_DIR, "places-overview-scoped-1440-dark.png"), fullPage: true });
      await page.getByLabel("Location scope").selectOption("1");
      await page.getByText("6 of 7 devices · Home").waitFor();
      await page.getByLabel("Location scope").selectOption("");
      await page.waitForFunction(() => sessionStorage.getItem("penatia.overview.at") === null);
      checks += 3;

      assertClean("base-walkthrough");
      await context.close();
    }

    // --- 2. Moves (single 1-entry place_many, explicit room choice, unchanged disabled, Undo, Bulk in/out, Manage Escape step-back + ever_occupied warning, Audit paging) ---
    {
      const h = makeHarness("base", "admin", { auditPageLimit: 5 });
      const { context, page, assertClean } = await openContext(browser, h, { width: 1440, height: 900, colorScheme: "dark" });

      // Move NAS Studio -> Study via Study "Add devices" (bulk in, 1 device)
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/1`);
      await page.locator("h1", { hasText: "Study" }).waitFor();
      await page.getByRole("button", { name: "Add devices · Home › Study" }).click();
      const dlg = page.getByRole("dialog");
      await dlg.getByLabel(/NAS/).check();
      await dlg.getByRole("button", { name: "Move 1 device" }).click();
      await dlg.waitFor({ state: "hidden" });

      // Verify place_many sent
      const moveReq = h.requests.find((r) => r.method === "POST" && r.pathname === "/api/v1/locations");
      assert.equal(moveReq.body.op, "place_many");
      assert.deepEqual(moveReq.body.placements, [{ device_id: 5, site_id: 1, room_id: 1 }]);
      await page.locator("#plc-move-result").getByText(/Moved[\s\S]*NAS[\s\S]*Home › Study/).waitFor();
      checks += 2;

      // Verify Study now shows NAS with 1 reading (6% at 09:12, 0 min before) in Inspector
      await page.getByRole("button", { name: "Compare readings" }).click();
      const nasRow = dlg.locator('[data-device-id="5"]');
      await nasRow.getByText("6%").first().waitFor();
      await nasRow.getByText(/09:12, 0 min before/).first().waitFor();
      await page.keyboard.press("Escape");

      // Studio retains 34.1% peak and lists NAS · previous, AND Undo banner survived navigation!
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await page.locator("h1", { hasText: "Studio" }).waitFor();
      await page.locator("#plc-move-result").getByRole("button", { name: "Undo" }).waitFor();
      assert.match(await page.locator(".plc-peaks").innerText(), /NAS · previous[\s\S]*34\.1%/);
      checks += 3;

      // Click Undo -> NAS returns to Studio, and Study STILL shows the 09:12 reading!
      await page.locator("#plc-move-result").getByRole("button", { name: "Undo" }).click();
      await page.locator("#plc-move-result").waitFor({ state: "hidden" });
      await page.locator(".plc-roster").getByText("NAS").first().waitFor();
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/1`);
      await page.locator(".plc-peaks").getByText(/NAS · previous/).waitFor();
      checks += 2;

      // Single Move dialog: unchanged Save disabled, changing site requires explicit room choice
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/unassigned`);
      await page.getByRole("button", { name: "Set location for MacBook Pro" }).click();
      assert.equal(await dlg.getByRole("button", { name: "Save" }).isDisabled(), true, "unchanged Save must be disabled");
      await dlg.getByLabel("Site", { exact: true }).selectOption("1");
      assert.equal(await dlg.getByRole("button", { name: "Save" }).isDisabled(), true, "changing site must require explicit room choice");
      await dlg.getByLabel("Room", { exact: true }).selectOption("4"); // Bedroom
      assert.equal(await dlg.getByRole("button", { name: "Save" }).isDisabled(), false);
      await dlg.getByRole("button", { name: "Save" }).click();
      await dlg.waitFor({ state: "hidden" });
      // Move MacBook Pro back out of Bedroom so Bedroom is empty & ever_occupied === true!
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/4`);
      await page.getByRole("button", { name: "Move for MacBook Pro" }).click();
      await dlg.getByLabel("Site", { exact: true }).selectOption("");
      await dlg.getByRole("button", { name: "Save" }).click();
      await dlg.waitFor({ state: "hidden" });
      checks += 3;

      // Manage dialog on Bedroom: Rename -> Escape steps BACK to Manage; Delete shows ever_occupied warning!
      await page.getByRole("button", { name: "Manage" }).click();
      await dlg.getByRole("button", { name: "Rename" }).click();
      await dlg.getByText("Rename room").waitFor();
      await page.keyboard.press("Escape");
      // Still open on Manage menu!
      await dlg.getByText("Manage room").waitFor();
      await dlg.getByRole("button", { name: "Delete" }).click();
      await dlg.getByText("Devices were placed here before; their history stays with the devices.").waitFor();
      await dlg.getByRole("button", { name: "Delete" }).click();
      await dlg.waitFor({ state: "hidden" });
      // Redirected to parent site Home (#/locations/1)
      await page.locator("h1", { hasText: "Home" }).waitFor();
      checks += 4;

      // Audit page paging: after=0 then Load older uses before=<next_before>
      await page.goto(`${FIXTURE_ORIGIN}/#/locations?audit=1`);
      await page.locator("h1", { hasText: "Location audit" }).waitFor();
      await page.getByRole("button", { name: "Load older" }).click();
      await page.waitForTimeout(200);
      assert.ok(h.requests.some((r) => r.pathname === "/api/v1/locations/audit" && r.query.after === "0"), "audit first page must use after=0");
      assert.ok(h.requests.some((r) => r.pathname === "/api/v1/locations/audit" && r.query.before !== undefined), "audit next page must use before=");
      checks += 2;

      assertClean("moves-manage-audit");
      await context.close();
    }

    // --- 3. Overlays: offline-nas, nodata-nas, stale-daikin, readonly, reader-hidden, catalog-fail, empty-catalog, same-name, pre-history, §8.9 cases ---
    {
      // offline-nas
      const h = makeHarness("offline-nas", "admin");
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await page.getByText("2 of 3 devices here report CPU").waitFor();
      await page.locator(".plc-roster").getByText("Offline").first().waitFor();
      await page.getByRole("button", { name: "Compare readings" }).click();
      const dlg = page.getByRole("dialog");
      await dlg.locator('[data-device-id="5"]').getByText(/last reading 06:42, 2 h 30 min before/).first().waitFor();
      await dlg.getByText("2 of 3 devices here report CPU").waitFor();
      await page.keyboard.press("Escape");
      // 1h view: 0 of 13 fresh for NAS, no NAS peak in 1h
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2?hours=1`);
      await page.locator("h1", { hasText: "Studio" }).waitFor();
      assert.equal(await page.locator(".plc-peaks").getByText("NAS").count(), 0, "offline-nas must have no NAS peak in 1h");
      checks += 5;
      assertClean("offline-nas");
      await context.close();
    }

    {
      // nodata-nas
      const h = makeHarness("nodata-nas", "admin");
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await page.locator(".plc-roster").getByText("No data").first().waitFor();
      await page.getByText(/connected, telemetry unavailable/).first().waitFor();
      checks += 2;
      assertClean("nodata-nas");
      await context.close();
    }

    {
      // stale-daikin
      const h = makeHarness("stale-daikin", "admin");
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/3?hours=1`);
      await page.getByText("Stale · 07:12").first().waitFor();
      await page.locator(".plc-climate-history table").waitFor();
      checks += 2;
      assertClean("stale-daikin");
      await context.close();
    }

    {
      // readonly (L4: 6 column headers, no Actions, no write controls, no Changes here)
      const h = makeHarness("readonly", "reader");
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await page.locator("h1", { hasText: "Studio" }).waitFor();
      const headerCount = await page.locator('.plc-roster [role="columnheader"]').count();
      assert.equal(headerCount, 6, "L4: read-only roster must have exactly 6 column headers");
      assert.equal(await page.locator(".plc-local-changes").count(), 0, "read-only must omit Changes here");
      assert.equal(await page.getByRole("button", { name: /Manage|Add devices|Move/ }).count(), 0, "read-only must have no write controls");
      checks += 3;
      assertClean("readonly");
      await context.close();
    }

    {
      // reader-hidden: Mac mini's Study span is "Not known" on device page, in bucket table, and in moment comparison
      const from26 = SGT(26, 11, 0);
      const h = makeHarness("reader-hidden", "reader", { forceWindowFrom: from26 });
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/devices/4`);
      await page.getByText("Earlier placement history: Not known").waitFor();
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await page.locator("#plc-trace-select").selectOption("4:1");
      await page.locator(".plc-host-history details summary").click();
      await page.locator(".plc-host-history table").getByText("Not known").first().waitFor();
      // Verify C2 point mode at 26 Dec 12:00 directly on harness returns inside: null, unknown
      const ptCheck = h.world.handleTelemetry({ place: "1/2", capabilities: "x.host.cpu-percent", at: String(SGT(26, 12, 0)), max_age_ms: 900_000 }, "reader");
      assert.equal(ptCheck.json.moments[0].devices.find((d) => d.device === 4).inside, null);
      checks += 3;
      assertClean("reader-hidden");
      await context.close();
    }

    {
      // Pre-history window (25 Dec): buckets before known_since read "Not known"
      const h = makeHarness("base", "admin", { forcePreHistoryFrom: SGT(25, 0, 0) });
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await page.locator("#plc-trace-select").selectOption("4:1");
      await page.locator(".plc-host-history details summary").click();
      await page.locator(".plc-host-history table").getByText("Not known").first().waitFor();
      checks++;
      assertClean("pre-history");
      await context.close();
    }

    {
      // catalog-fail (503 allowed)
      const h = makeHarness("catalog-fail", "admin", { allowFailurePaths: ["/api/v1/locations"] });
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/locations`);
      await page.getByText("Placements could not be loaded").waitFor();
      await page.goto(`${FIXTURE_ORIGIN}/#/devices/5`);
      await page.locator("h1", { hasText: "NAS" }).waitFor();
      await page.getByText("Location unknown").waitFor();
      checks += 2;
      assertClean("catalog-fail");
      await context.close();
    }

    {
      // empty-catalog
      const h = makeHarness("empty-catalog", "admin");
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/locations`);
      await page.getByText("No sites yet").waitFor();
      await page.getByRole("button", { name: "New site" }).waitFor();
      checks += 2;
      assertClean("empty-catalog");
      await context.close();
    }

    {
      // same-name: Home > Studio Changes here never shows Office / Music events
      const h = makeHarness("same-name", "admin");
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await page.locator(".plc-local-changes").waitFor();
      const changesText = await page.locator(".plc-local-changes").innerText();
      assert.ok(!changesText.includes("Office") && !changesText.includes("Music"), "Home Studio audit must not mix Office events");
      checks++;
      assertClean("same-name");
      await context.close();
    }

    {
      // §8.9 two-climate-endpoints
      const h = makeHarness("two-climate-endpoints", "admin");
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await page.locator(".plc-climate-history").getByText(/Desk probe/).first().waitFor();
      await page.locator(".plc-climate-history").getByText(/Rack probe/).first().waitFor();
      checks += 2;
      assertClean("two-climate-endpoints");
      await context.close();
    }

    {
      // §8.9 mixed-units
      const h = makeHarness("mixed-units", "admin");
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
      await page.getByText(/different unit, not compared/).first().waitFor();
      checks++;
      assertClean("mixed-units");
      await context.close();
    }

    {
      // §8.9 combined-devices (move-nas + offline tony-minipc)
      const h = makeHarness("combined-devices", "admin");
      const { context, page, assertClean } = await openContext(browser, h);
      await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/1`);
      await page.locator(".plc-roster").getByText("NAS").first().waitFor();
      await page.locator(".plc-roster").getByText("Offline").first().waitFor();
      checks += 2;
      assertClean("combined-devices");
      await context.close();
    }

    // --- 4. Responsive sweep: widths 360, 390, 680, 681, 768, 859, 860, 1024, 1440, 1920 in dark & light ---
    const widths = [360, 390, 680, 681, 768, 859, 860, 1024, 1440, 1920];
    for (const colorScheme of ["dark", "light"]) {
      for (const width of widths) {
        const h = makeHarness("base", "admin");
        const { context, page, assertClean } = await openContext(browser, h, { width, height: 900, colorScheme });

        // Studio: check no overflow, L1 equal metric tracks, 7 editable headers, 44px phone targets
        await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
        await page.locator("h1", { hasText: "Studio" }).waitFor();
        const overflowStudio = await page.evaluate(() => document.documentElement.scrollWidth > window.innerWidth);
        assert.equal(overflowStudio, false, `Studio overflow at ${width}px ${colorScheme}`);

        const headers = await page.locator('.plc-roster [role="columnheader"]').count();
        assert.equal(headers, 7, `editable roster must have 7 headers at ${width}px`);

        // L1: CPU, RAM, Disk track widths equal within 0.5 px on every host row!
        const trackDiffs = await page.evaluate(() => {
          const rows = [...document.querySelectorAll('.plc-member[data-member]')];
          const diffs = [];
          for (const row of rows) {
            const tracks = [...row.querySelectorAll(".plc-reading .plc-track")].map((el) => el.getBoundingClientRect().width);
            if (tracks.length === 3) {
              const maxDiff = Math.max(...tracks) - Math.min(...tracks);
              diffs.push(maxDiff);
            }
          }
          return diffs;
        });
        for (const d of trackDiffs) {
          assert.ok(d <= 0.5, `L1: roster metric track width mismatch (${d}px) at ${width}px ${colorScheme}`);
        }

        if (width === 390) {
          // Verify >= 44px tap targets on phone
          const minBtnHeight = await page.evaluate(() => {
            const targets = [...document.querySelectorAll(".plc-roster .button, .plc-crumbs a, .plc-seg button")];
            return Math.min(...targets.map((el) => el.getBoundingClientRect().height));
          });
          assert.ok(minBtnHeight >= 43.5, `Phone touch target too small (${minBtnHeight}px) at 390px ${colorScheme}`);
        }

        // Unassigned: L3 "Set location" stays on one line!
        await page.goto(`${FIXTURE_ORIGIN}/#/locations/unassigned`);
        await page.locator("h1", { hasText: "Unassigned" }).waitFor();
        const setLocBtn = page.getByRole("button", { name: "Set location for MacBook Pro" });
        const lines = await setLocBtn.evaluate((el) => {
          const range = document.createRange();
          range.selectNodeContents(el);
          return range.getClientRects().length;
        });
        assert.equal(lines, 1, `L3: "Set location" wrapped to ${lines} lines at ${width}px ${colorScheme}`);
        const overflowUn = await page.evaluate(() => document.documentElement.scrollWidth > window.innerWidth);
        assert.equal(overflowUn, false, `Unassigned overflow at ${width}px ${colorScheme}`);

        // Capture key visual screenshots for human inspection
        if ([390, 768, 1440].includes(width)) {
          await page.goto(`${FIXTURE_ORIGIN}/#/locations`);
          await page.getByText("6 of 7 placed").waitFor();
          await page.screenshot({ path: path.join(SHOTS_DIR, `places-map-${width}-${colorScheme}.png`), fullPage: true });
          await page.goto(`${FIXTURE_ORIGIN}/#/locations/1/2`);
          await page.locator("h1", { hasText: "Studio" }).waitFor();
          await page.screenshot({ path: path.join(SHOTS_DIR, `places-studio-${width}-${colorScheme}.png`), fullPage: true });
        }

        checks += 4;
        assertClean(`responsive-${width}-${colorScheme}`);
        await context.close();
      }
    }

    console.log(`places.cjs passed (${checks} checks across 10 widths × dark/light, all §8.8 & §8.9 overlays, Contract §4 request shapes, and L1–L4 layout invariants).`);
  } finally {
    await browser.close();
  }
}

runSuite().catch((e) => {
  console.error(e);
  process.exitCode = 1;
});
