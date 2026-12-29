// Run after npm run build with Playwright available (uses Google Chrome when
// installed, falling back to Playwright's bundled Chromium). All requests use
// an isolated fixture. No gateway credentials or real writes are involved.
const assert = require("node:assert/strict");
const path = require("node:path");
const { chromium } = require("playwright");

async function launchBrowser() {
  const channel = process.env.PLAYWRIGHT_CHANNEL;
  if (channel) return chromium.launch({ channel, headless: true });
  try {
    return await chromium.launch({ channel: "chrome", headless: true });
  } catch {
    return chromium.launch({ headless: true });
  }
}

function makeFixture() {
  const devices = ["Remote", "Laptop"].map((name, i) => ({
    id: i + 1, name, endpoints: [], plugin: "fixture", model: null, vendor: null,
    lifecycle: "ready", availability: "available",
  }));
  let nextSiteId = 10;
  let nextRoomId = 20;
  let nextAuditSeq = 1;
  const catalog = {
    can_manage: true,
    revision: 0,
    sites: [],
    rooms: [],
    placements: devices.map(d => ({ device_id: d.id, site_id: null, room_id: null })),
  };
  const auditEvents = [];
  const writes = [];
  let auditReads = 0;
  let locationGets = 0;

  // Test controls for simulating transient failures, delayed GETs, and revocations.
  const hooks = {
    nextGetStatuses: [],
    holdGet: false,
    pendingGets: [],
    auditStatus: 200,
    writeOverride: null, // (body) => { status, json } | null
    readerVisibleDeviceIds: null, // when set, GET returns can_manage: false reader projection
    getDenied: false,
  };

  function readerProjection() {
    const visibleIds = new Set(hooks.readerVisibleDeviceIds ?? devices.map(d => d.id));
    const placements = catalog.placements.filter(p => visibleIds.has(p.device_id));
    const siteIds = new Set(placements.map(p => p.site_id).filter(id => id !== null));
    const roomIds = new Set(placements.map(p => p.room_id).filter(id => id !== null));
    return {
      can_manage: false,
      sites: catalog.sites.filter(s => siteIds.has(s.id)),
      rooms: catalog.rooms.filter(r => roomIds.has(r.id)),
      placements,
    };
  }

  function releaseGets() {
    hooks.holdGet = false;
    const queued = hooks.pendingGets.splice(0);
    for (const fn of queued) fn();
  }

  async function route(routeObj) {
    const req = routeObj.request();
    const pathname = new URL(req.url()).pathname;
    const reply = (json, status = 200) => routeObj.fulfill({ status, json });
    if (!pathname.startsWith("/api/")) {
      if (pathname !== "/" && !/^\/assets\/[\w.-]+$/.test(pathname)) return routeObj.abort();
      return routeObj.fulfill({ path: path.join(__dirname, "../dist", pathname === "/" ? "index.html" : pathname) });
    }
    if (pathname === "/api/v1/devices") return reply({ devices });
    if (pathname === "/api/v1/provisioning") return reply({ discovered: [], paired: [] });
    if (pathname === "/api/v1/locations/placements") {
      return reply({ known_since: Date.now() - 86_400_000, from: Date.now() - 86_400_000, to: Date.now(), spans: [], place: { ever_occupied: false }, truncated: false });
    }
    if (pathname === "/api/v1/locations/telemetry") {
      return reply({ mode: "buckets", format: "compact-v1", place: "", from: Date.now() - 86_400_000, to: Date.now(), bucket_ms: 3_600_000, devices: [], next_after_device: null });
    }
    if (/^\/api\/v1\/devices\/\d+\/measurements$/.test(pathname)) {
      return reply({ device: 1, from: Date.now() - 86_400_000, to: Date.now(), measurements: [] });
    }
    if (pathname === "/api/v1/locations/audit") {
      auditReads++;
      if (hooks.auditStatus !== 200) return reply({ code: "forbidden", error: "owner access required" }, hooks.auditStatus);
      return reply({ events: auditEvents, next_before: null });
    }
    if (pathname !== "/api/v1/locations") return reply({}, 404);
    if (req.method() === "GET") {
      locationGets++;
      const respond = () => {
        if (hooks.nextGetStatuses.length > 0) {
          const st = hooks.nextGetStatuses.shift();
          return reply({ error: `HTTP ${st}` }, st);
        }
        if (hooks.getDenied) return reply({ error: "Forbidden" }, 403);
        if (!catalog.can_manage || hooks.readerVisibleDeviceIds) return reply(readerProjection());
        return reply(catalog);
      };
      if (hooks.holdGet) {
        await new Promise(resolve => hooks.pendingGets.push(resolve));
      }
      return respond();
    }

    const body = req.postDataJSON();
    writes.push(body);
    if (hooks.writeOverride) {
      const override = hooks.writeOverride;
      hooks.writeOverride = null;
      const custom = override(body);
      if (custom) return reply(custom.json, custom.status);
    }
    if (!catalog.can_manage) return reply({ code: "forbidden", error: "owner access required" }, 403);
    if (body.revision !== catalog.revision) {
      return reply({ code: "stale_revision", error: "locations changed; refresh and try again" }, 409);
    }

    const { site_id, room_id, device_id, name } = body;
    let id = 0;
    switch (body.op) {
      case "create_site": {
        if (catalog.sites.some(s => s.name.toLowerCase() === name.toLowerCase())) {
          return reply({ code: "duplicate_name", error: "duplicate" }, 409);
        }
        id = nextSiteId++;
        const created = { id, name };
        catalog.sites.push(created);
        auditEvents.unshift({
          seq: nextAuditSeq++, principal: "owner", revision: catalog.revision + 1, at: Date.now(),
          op: "create_site", outcome: "changed", target: { kind: "site", id },
          before: null, after: { site: { ...created }, room: null }, reason: null,
        });
        return reply({ revision: ++catalog.revision, changed: true, id }, 201);
      }
      case "rename_site": {
        const site = catalog.sites.find(s => s.id === site_id);
        if (!site) return reply({ code: "not_found", error: "missing" }, 404);
        const before = { site: { ...site }, room: null };
        site.name = name;
        id = site.id;
        auditEvents.unshift({
          seq: nextAuditSeq++, principal: "owner", revision: catalog.revision + 1, at: Date.now(),
          op: "rename_site", outcome: "changed", target: { kind: "site", id },
          before, after: { site: { ...site }, room: null }, reason: null,
        });
        return reply({ revision: ++catalog.revision, changed: true, id });
      }
      case "create_room": {
        const site = catalog.sites.find(s => s.id === site_id);
        if (!site) return reply({ code: "not_found", error: "missing" }, 404);
        id = nextRoomId++;
        const created = { id, name, site_id };
        catalog.rooms.push(created);
        auditEvents.unshift({
          seq: nextAuditSeq++, principal: "owner", revision: catalog.revision + 1, at: Date.now(),
          op: "create_room", outcome: "changed", target: { kind: "room", id },
          before: null, after: { site: { ...site }, room: { id, name } }, reason: null,
        });
        return reply({ revision: ++catalog.revision, changed: true, id }, 201);
      }
      case "rename_room": {
        const room = catalog.rooms.find(r => r.id === room_id);
        if (!room) return reply({ code: "not_found", error: "missing" }, 404);
        const site = catalog.sites.find(s => s.id === room.site_id);
        const before = { site: { ...site }, room: { id: room.id, name: room.name } };
        room.name = name;
        id = room.id;
        auditEvents.unshift({
          seq: nextAuditSeq++, principal: "owner", revision: catalog.revision + 1, at: Date.now(),
          op: "rename_room", outcome: "changed", target: { kind: "room", id },
          before, after: { site: { ...site }, room: { id: room.id, name: room.name } }, reason: null,
        });
        return reply({ revision: ++catalog.revision, changed: true, id });
      }
      case "delete_room": {
        const room = catalog.rooms.find(r => r.id === room_id);
        if (!room) return reply({ code: "not_found", error: "missing" }, 404);
        const deviceCount = catalog.placements.filter(p => p.room_id === room_id).length;
        if (deviceCount > 0) {
          return reply({ code: "not_empty", error: "in use", device_count: deviceCount, room_count: 0 }, 409);
        }
        const site = catalog.sites.find(s => s.id === room.site_id);
        catalog.rooms = catalog.rooms.filter(r => r.id !== room_id);
        auditEvents.unshift({
          seq: nextAuditSeq++, principal: "owner", revision: catalog.revision + 1, at: Date.now(),
          op: "delete_room", outcome: "changed", target: { kind: "room", id: room.id },
          before: { site: { ...site }, room: { id: room.id, name: room.name } }, after: null, reason: null,
        });
        return reply({ revision: ++catalog.revision, changed: true, id: room_id });
      }
      case "delete_site": {
        const site = catalog.sites.find(s => s.id === site_id);
        if (!site) return reply({ code: "not_found", error: "missing" }, 404);
        const deviceCount = catalog.placements.filter(p => p.site_id === site_id).length;
        const roomCount = catalog.rooms.filter(r => r.site_id === site_id).length;
        if (deviceCount > 0 || roomCount > 0) {
          return reply({ code: "not_empty", error: "in use", device_count: deviceCount, room_count: roomCount }, 409);
        }
        catalog.sites = catalog.sites.filter(s => s.id !== site_id);
        auditEvents.unshift({
          seq: nextAuditSeq++, principal: "owner", revision: catalog.revision + 1, at: Date.now(),
          op: "delete_site", outcome: "changed", target: { kind: "site", id: site.id },
          before: { site: { ...site }, room: null }, after: null, reason: null,
        });
        return reply({ revision: ++catalog.revision, changed: true, id: site_id });
      }
      case "place": {
        const entry = catalog.placements.find(p => p.device_id === device_id);
        if (!entry) return reply({ code: "registration_pending", error: "pending" }, 409);
        entry.site_id = site_id;
        entry.room_id = room_id;
        return reply({ revision: ++catalog.revision, changed: true, id: device_id });
      }
      case "place_many": {
        const moved = [];
        const unchanged = [];
        for (const reqItem of body.placements) {
          const entry = catalog.placements.find(p => p.device_id === reqItem.device_id);
          if (!entry) return reply({ code: "registration_pending", error: "pending" }, 409);
          if (entry.site_id === reqItem.site_id && entry.room_id === reqItem.room_id) {
            unchanged.push(reqItem.device_id);
            continue;
          }
          moved.push({ device_id: reqItem.device_id, from: { site_id: entry.site_id, room_id: entry.room_id } });
          entry.site_id = reqItem.site_id;
          entry.room_id = reqItem.room_id;
        }
        const changed = moved.length > 0;
        if (changed) catalog.revision += moved.length;
        return reply({
          revision: catalog.revision,
          changed,
          id: moved[0]?.device_id ?? body.placements[0].device_id,
          moved,
          unchanged,
        });
      }
      default:
        assert.fail(body.op);
    }
  }

  return {
    devices,
    catalog,
    writes,
    hooks,
    releaseGets,
    route,
    auditReads: () => auditReads,
    locationGets: () => locationGets,
  };
}

async function runCoreAndRegressions(browser) {
  const fx = makeFixture();
  const page = await browser.newPage();
  page.setDefaultTimeout(30000);
  const errors = [];
  page.on("pageerror", err => { console.error(err.message); errors.push(err.message); });
  await page.route("**/*", fx.route);
  await page.addInitScript(() => localStorage.setItem("penatia.token", "fixture"));

  const button = name => page.getByRole("button", { name, exact: true });
  const click = name => button(name).click();
  const visible = text => page.locator("main").getByText(text, { exact: true }).first().waitFor();
  const dialog = page.getByRole("dialog");
  const createOrRename = async (action, next) => {
    await click(action);
    await dialog.getByRole("textbox").fill(next);
    await click(action.startsWith("Rename") ? "Save" : "Create");
    await visible(next);
  };
  const siteSelect = () => dialog.getByRole("combobox", { name: "Site", exact: true });
  const roomSelect = () => dialog.getByRole("combobox", { name: "Room", exact: true });

  await page.goto("https://fixture.invalid/#/locations?manage=1");
  await visible("No sites yet");

  // 1. Consecutive edits with delayed post-write GET (Fable #2 / Astra #2):
  // editing must stay disabled until GET >= returned revision lands.
  fx.hooks.holdGet = true;
  await click("New site");
  await dialog.getByRole("textbox").fill("Home");
  await click("Create");
  await dialog.waitFor({ state: "hidden" });
  await page.getByText(/Refreshing…/).waitFor();
  assert.equal(await button("New site").isDisabled(), true, "New site must be disabled while post-write GET is pending");
  fx.releaseGets();
  await visible("Home");
  await page.waitForFunction(() => !document.querySelector('button.button-primary')?.hasAttribute("disabled"));

  // Next edit immediately binds to the refreshed revision (1), no false conflict.
  await createOrRename("Rename Home", "House");
  assert.equal(fx.writes.at(-1).revision, 1);

  // 2. Same-named rooms under two sites have distinct accessible labels & dialogs (Astra #5).
  await createOrRename("Add room to House", "Lab");
  await createOrRename("New site", "Office");
  await createOrRename("Add room to Office", "Lab");

  const houseLab = fx.catalog.rooms.find(r => r.site_id === 10 && r.name === "Lab");
  const officeLab = fx.catalog.rooms.find(r => r.site_id === 11 && r.name === "Lab");
  assert.ok(houseLab && officeLab && houseLab.id !== officeLab.id);

  await click("Rename Office / Lab");
  await dialog.getByText("Office / Lab", { exact: true }).waitFor();
  await dialog.getByRole("textbox").fill("Annex");
  await click("Save");
  await visible("Annex");
  assert.equal(fx.writes.at(-1).op, "rename_room");
  assert.equal(fx.writes.at(-1).room_id, officeLab.id);

  await click("Delete Office / Annex");
  await dialog.getByText(/Office \/ Annex/).waitFor();
  await dialog.getByText(/Only empty rooms can be deleted/).waitFor();
  await click("Delete");
  await button("Delete Office / Annex").waitFor({ state: "hidden" });
  assert.equal(fx.writes.at(-1).op, "delete_room");
  assert.equal(fx.writes.at(-1).room_id, officeLab.id);
  // House / Lab is untouched.
  await button("Delete House / Lab").waitFor({ state: "visible" });
  // Focus after deleting a room must NOT land on BODY (Fable #3 / Astra #4).
  const activeAfterDelete = await page.evaluate(() => document.activeElement?.tagName);
  assert.notEqual(activeAfterDelete, "BODY", "focus after delete must not fall back to BODY");

  // Delete empty Office site so House is the only site for the next steps.
  await click("Delete Office");
  await click("Delete");
  await button("Delete Office").waitFor({ state: "hidden" });

  // 3. Keyboard focus restoration on Escape and Cancel (Fable #3 / Astra #4).
  await button("Rename House / Lab").focus();
  await page.keyboard.press("Enter");
  await dialog.waitFor({ state: "visible" });
  await page.keyboard.press("Escape");
  await dialog.waitFor({ state: "hidden" });
  assert.equal(
    await page.evaluate(() => document.activeElement?.getAttribute("aria-label")),
    "Rename House / Lab",
    "Escape must restore focus to opener button",
  );

  await button("Rename House / Lab").focus();
  await page.keyboard.press("Enter");
  await dialog.waitFor({ state: "visible" });
  await click("Cancel");
  await dialog.waitFor({ state: "hidden" });
  assert.equal(
    await page.evaluate(() => document.activeElement?.getAttribute("aria-label")),
    "Rename House / Lab",
    "Cancel must restore focus to opener button",
  );

  // 4. Open draft survives transient 503 poll AND unrelated device registration (Fable #1 / Astra #3).
  await click("Rename House / Lab");
  await dialog.getByRole("textbox").fill("Study Draft");
  fx.hooks.nextGetStatuses.push(503);
  // Trigger visibility refresh to simulate a 30s poll hitting 503.
  const getsBefore503 = fx.locationGets();
  await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
  await page.waitForFunction((n) => n, getsBefore503);
  await page.getByText(/Showing last known data/).waitFor();
  assert.equal(await dialog.isVisible(), true, "dialog must stay open across transient 503");
  assert.equal(await dialog.getByRole("textbox").inputValue(), "Study Draft", "typed input must survive transient 503");

  // Add a third device to /api/v1/devices and let the 4s devices poll pick it up.
  fx.devices.push({
    id: 3, name: "Sensor", endpoints: [], plugin: "fixture", model: null, vendor: null,
    lifecycle: "ready", availability: "available",
  });
  fx.catalog.placements.push({ device_id: 3, site_id: null, room_id: null });
  await visible("Sensor");
  assert.equal(await dialog.isVisible(), true, "dialog must stay open across device registration");
  assert.equal(await dialog.getByRole("textbox").inputValue(), "Study Draft", "typed input must survive device registration");

  // Finish renaming House / Lab -> Study.
  await dialog.getByRole("textbox").fill("Study");
  await click("Save");
  await visible("Study");

  // 5. Place devices, verify draft survives device registration mid-placement with unsaved room selection (Astra #3).
  await click("Set location for Remote");
  await siteSelect().selectOption(String(10));
  await roomSelect().selectOption(String(houseLab.id));
  fx.devices.push({
    id: 4, name: "Meter", endpoints: [], plugin: "fixture", model: null, vendor: null,
    lifecycle: "ready", availability: "available",
  });
  fx.catalog.placements.push({ device_id: 4, site_id: null, room_id: null });
  await visible("Meter");
  assert.equal(await siteSelect().inputValue(), String(10));
  assert.equal(await roomSelect().inputValue(), String(houseLab.id));
  await click("Save");
  await visible("House / Study");

  await click("Set location for Laptop");
  await siteSelect().selectOption(String(10));
  await roomSelect().selectOption("");
  await click("Save");
  await page.locator(".location-row").filter({ hasText: "Laptop" }).getByText("House", { exact: true }).waitFor();

  // Audit check.
  await page.getByRole("link", { name: "View audit", exact: true }).click();
  await visible("Created site · Home");

  // 6. Overview filtering, grouping, transient 503 survival (Fable #1), and persistence across device -> Back.
  await page.locator(".rail").getByText("Overview").click();
  await page.getByLabel("Location scope").selectOption(`10/${houseLab.id}`);
  assert.equal(await page.locator(".tile").count(), 1);

  // Trigger a 503 locations poll while Overview is filtered -> filter & labels must stay!
  fx.hooks.nextGetStatuses.push(503);
  await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
  await page.waitForTimeout(200);
  assert.equal(await page.getByLabel("Location scope").inputValue(), `10/${houseLab.id}`);
  assert.equal(await page.locator(".tile").count(), 1);
  await page.locator(".tile").getByText("House / Study", { exact: true }).waitFor();

  await page.getByLabel("Location scope").selectOption("10");
  assert.equal(await page.locator(".location-group").count(), 2);

  // Navigate to Remote device page, then Back -> scope & grouping persist!
  await page.locator(".tile").filter({ hasText: "Remote" }).click();
  await visible("House / Study");
  await page.goBack();
  assert.equal(await page.getByLabel("Location scope").inputValue(), "10");
  assert.equal(await page.locator(".location-group").count(), 2);

  // Unassign Remote from device page (now uses 1-entry place_many).
  await page.locator(".tile").filter({ hasText: "Remote" }).click();
  await click("Move");
  await siteSelect().selectOption("");
  assert.equal(await roomSelect().inputValue(), "");
  await click("Save");
  await visible("Unassigned");
  assert.deepEqual(
    { op: fx.writes.at(-1).op, placements: fx.writes.at(-1).placements },
    { op: "place_many", placements: [{ device_id: 1, site_id: null, room_id: null }] },
  );

  // 7. Non-empty delete is disabled with lock reason on #/locations?manage=1.
  await page.goto("https://fixture.invalid/#/locations?manage=1");
  await visible("House");
  assert.equal(await button("Delete House").isDisabled(), true, "non-empty site Delete must be disabled");
  await page.getByText("Move devices and remove any rooms first.").waitFor();

  // 8. Mid-dialog revision bump (I3): poll advances revision while dialog is open -> POST still sends opening revision once.
  const openRev = fx.catalog.revision;
  await click("Rename House");
  fx.catalog.revision++;
  fx.catalog.sites.find(s => s.id === 10).name = "House Updated";
  await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
  await page.waitForTimeout(200);
  const writesBeforeStale = fx.writes.length;
  // Hold the post-conflict GET so we can verify editing stays locked during refresh (Astra #2).
  fx.hooks.holdGet = true;
  await dialog.getByRole("textbox").fill("House Mine");
  await click("Save");
  await dialog.waitFor({ state: "hidden" });
  await page.getByText(/Locations changed/).waitFor();
  assert.equal(fx.writes.length, writesBeforeStale + 1, "stale write must never auto-retry");
  assert.equal(fx.writes.at(-1).revision, openRev, "write must carry opening snapshot revision");
  assert.equal(await button("New site").isDisabled(), true, "edit buttons must stay disabled while post-conflict GET is pending");
  fx.releaseGets();
  await visible("House Updated");
  await click("Dismiss");

  // 9. Long mobile page (375x670, 30 rooms) scrolled down: stale conflict alert is visible in viewport AND focused (Astra #4).
  await page.setViewportSize({ width: 375, height: 670 });
  for (let i = 1; i <= 30; i++) {
    fx.catalog.rooms.push({ id: 100 + i, name: `Room ${String(i).padStart(2, "0")}`, site_id: 10 });
  }
  fx.catalog.revision++;
  await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
  await visible("Room 30");
  await button("Set location for Remote").scrollIntoViewIfNeeded();
  const scrollBefore = await page.evaluate(() => window.scrollY);
  assert.ok(scrollBefore > 500, `expected scrolled mobile page, got scrollY=${scrollBefore}`);

  await click("Set location for Remote");
  fx.catalog.revision++;
  await siteSelect().selectOption("10");
  await roomSelect().selectOption("");
  await click("Save");
  await dialog.waitFor({ state: "hidden" });

  const alertBox = await page.locator(".location-notice").boundingBox();
  assert.ok(alertBox && alertBox.y >= 0 && alertBox.y + alertBox.height <= 670, `alert must be inside viewport, got ${JSON.stringify(alertBox)}`);
  const alertFocused = await page.evaluate(() => Boolean(document.activeElement?.closest(".location-notice")));
  assert.equal(alertFocused, true, "focus must move into the conflict alert");
  await click("Dismiss");
  const afterDismissTag = await page.evaluate(() => document.activeElement?.tagName);
  assert.notEqual(afterDismissTag, "BODY", "dismissing alert must restore meaningful focus");
  assert(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "mobile page must not overflow horizontally");

  // 10. Confirmed 403 revocation on Audit Refresh AND POST immediately clears admin catalog & controls (Astra #1).
  // Reset to two sites: Home (device 2) + Office Secret (admin-only, unreferenced).
  fx.catalog.sites.length = 0;
  fx.catalog.rooms.length = 0;
  fx.catalog.sites.push({ id: 50, name: "Home" }, { id: 51, name: "Office Secret" });
  fx.catalog.placements.forEach(p => { p.site_id = p.device_id === 2 ? 50 : null; p.room_id = null; });
  fx.catalog.revision++;
  await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
  await visible("Office Secret");

  // Open Audit, then downgrade token to reader (only device 2 -> Home) and make Audit return 403 while holding GET.
  await page.getByRole("link", { name: "View audit", exact: true }).click();
  await visible("Location audit");
  const auditCountBefore403 = fx.auditReads();
  fx.hooks.auditStatus = 403;
  fx.hooks.readerVisibleDeviceIds = [2];
  fx.hooks.holdGet = true;
  await click("Refresh");

  // While revalidation GET is pending: admin-only "Office Secret", write controls, and audit must ALREADY be gone!
  await page.getByText(/Checking location permissions/).waitFor();
  assert.equal(await page.getByText("Office Secret").count(), 0, "admin-only site must vanish immediately on audit 403");
  assert.equal(await button("New site").count(), 0, "admin controls must vanish immediately on audit 403");
  assert.equal(await page.getByRole("link", { name: "View audit" }).count(), 0, "audit toggle must vanish immediately on audit 403");
  assert.equal(fx.auditReads(), auditCountBefore403 + 1, "no further audit requests after 403");

  // Release revalidation GET -> reader projection shows read-only view, no Office Secret.
  fx.releaseGets();
  await page.getByText(/Administrator access required/).waitFor();
  await page.goto("https://fixture.invalid/#/locations");
  await visible("Home");
  assert.equal(await page.getByText("Office Secret").count(), 0);
  assert.equal(await button("New site").count(), 0);

  // Restore admin briefly to test POST 403 with delayed GET -> final GET 403.
  fx.hooks.readerVisibleDeviceIds = null;
  fx.hooks.auditStatus = 200;
  fx.catalog.revision++;
  await page.goto("https://fixture.invalid/#/locations?manage=1");
  await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
  await visible("Office Secret");

  await click("New site");
  await dialog.getByRole("textbox").fill("Denied");
  fx.hooks.writeOverride = () => {
    fx.hooks.getDenied = true;
    fx.hooks.holdGet = true;
    return { status: 403, json: { code: "forbidden", error: "owner access required" } };
  };
  await click("Create");
  await dialog.waitFor({ state: "hidden" });
  await page.getByText(/Checking location permissions/).waitFor();
  assert.equal(await page.getByText("Office Secret").count(), 0, "admin-only site must vanish immediately on POST 403");
  assert.equal(await button("New site").count(), 0);

  fx.releaseGets();
  await page.getByText(/permission to access/).waitFor();
  assert.equal(await page.getByText("Office Secret").count(), 0);

  // 11. Confirmed device-page move followed by repeated 503 refreshes surfaces stale-data warning
  // + Retry on BOTH Device page and Overview, then recovers via Retry without replaying POST (Astra re-review #1).
  fx.hooks.getDenied = false;
  fx.catalog.sites.length = 0;
  fx.catalog.rooms.length = 0;
  fx.catalog.sites.push({ id: 60, name: "Home" }, { id: 61, name: "Office" });
  fx.catalog.rooms.push({ id: 70, name: "Lab", site_id: 60 }, { id: 71, name: "Lab", site_id: 61 });
  fx.catalog.placements.forEach(p => {
    p.site_id = p.device_id === 1 ? 60 : null;
    p.room_id = p.device_id === 1 ? 70 : null;
  });
  fx.catalog.revision++;
  await click("Retry");
  await visible("Home");

  await page.goto("https://fixture.invalid/#/devices/1");
  await visible("Home / Lab");
  const writesBeforeMove = fx.writes.length;
  fx.hooks.nextGetStatuses.push(503, 503);
  await click("Move");
  await siteSelect().selectOption("61");
  await roomSelect().selectOption("71");
  await click("Save");
  await dialog.waitFor({ state: "hidden" });

  // Device page keeps showing previous placement with clear stale-data warning, inline hint, Retry, and disabled Move.
  await page.getByText(/previous snapshot until refreshed/).waitFor();
  await page.getByText(/Previous location \(refresh failed\)/).waitFor();
  assert.equal(await button("Move").isDisabled(), true, "Move must stay disabled after failed post-write refresh");
  assert.equal(fx.writes.length, writesBeforeMove + 1, "confirmed move must send exactly one POST");

  // Second failing background poll keeps warning and gate intact.
  await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
  await page.waitForTimeout(200);
  await page.getByText(/previous snapshot until refreshed/).waitFor();
  assert.equal(await button("Move").isDisabled(), true);
  assert.equal(fx.writes.length, writesBeforeMove + 1);

  // Navigate to Overview: stale-data warning & Retry remain visible alongside the retained grouping/labels.
  await page.locator(".switcher-row").getByText("Overview").click();
  await page.getByText(/previous snapshot until refreshed/).waitFor();
  await button("Retry").waitFor({ state: "visible" });
  await page.locator(".location-group").filter({ hasText: "Home / Lab" }).waitFor();

  // Click Retry -> fresh GET lands, warning clears, Remote moves into Office / Lab group, and editing re-enables with zero replay.
  await click("Retry");
  await page.locator(".location-refresh-hint").waitFor({ state: "hidden" });
  await page.locator(".location-group").filter({ hasText: "Office / Lab" }).getByText("Remote", { exact: true }).waitFor();
  assert.equal(await page.locator(".location-group").filter({ hasText: "Home / Lab" }).count(), 0);
  await page.locator(".tile").filter({ hasText: "Remote" }).click();
  await visible("Office / Lab");
  assert.equal(await button("Move").isDisabled(), false, "Move must re-enable after qualifying refresh");
  assert.equal(fx.writes.length, writesBeforeMove + 1, "recovery must never replay the POST");

  // 12. Delayed older GET cannot undo a definitive 404 disabled POST response (Astra re-review #2).
  await page.goto("https://fixture.invalid/#/locations?manage=1");
  await visible("Home");
  await click("Rename Home");
  // Start a held background GET carrying the previous admin snapshot while the dialog is open.
  fx.hooks.holdGet = true;
  const getsBeforeHeld = fx.locationGets();
  await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
  await page.waitForFunction(() => true);
  while (fx.locationGets() === getsBeforeHeld) await page.waitForTimeout(20);

  // POST returns 404 disabled.
  fx.hooks.writeOverride = () => ({ status: 404, json: { code: "disabled", error: "locations disabled" } });
  await dialog.getByRole("textbox").fill("Home Disabled");
  await click("Save");
  await dialog.waitFor({ state: "hidden" });
  await page.getByText(/no location service/).waitFor();
  assert.equal(await button("New site").count(), 0);
  assert.equal(await page.getByRole("link", { name: "View audit" }).count(), 0);

  // Release the held older admin GET -> must be ignored; disabled state and hidden controls must persist.
  fx.releaseGets();
  await page.waitForTimeout(250);
  await page.getByText(/no location service/).waitFor();
  assert.equal(await button("New site").count(), 0, "late GET from older epoch must not re-enable New site");
  assert.equal(await page.getByRole("link", { name: "View audit" }).count(), 0, "late GET from older epoch must not restore View audit");

  // Background poll while blocked must not issue a GET until explicit Retry.
  const getsWhileBlocked = fx.locationGets();
  await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
  await page.waitForTimeout(200);
  assert.equal(fx.locationGets(), getsWhileBlocked, "blocked disabled state must stay quiet until Retry");

  // Explicit Retry issues a fresh GET and recovers when the service is available again.
  await click("Retry");
  await visible("Home");
  assert.equal(await button("New site").isDisabled(), false);

  assert.deepEqual(errors, []);
  await page.close();
}

(async () => {
  const browser = await launchBrowser();
  try {
    await runCoreAndRegressions(browser);
    console.log("All seven operations, filters, grouping, persistence, focus, sticky conflicts, same-named rooms, delayed refreshes and 403 revocations passed.");
  } finally {
    await browser.close();
  }
})().catch(e => { console.error(e); process.exitCode = 1; });
