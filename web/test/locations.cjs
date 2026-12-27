// Run after npm run build with Playwright and Chrome available. All requests
// use an isolated fixture. No gateway credentials or real writes are involved.
const assert = require("node:assert/strict");
const path = require("node:path");
const { chromium } = require("playwright");
const devices = ["Remote", "Laptop"].map((name, i) => ({
  id: i + 1, name, endpoints: [], plugin: "fixture", model: null, vendor: null,
  lifecycle: "ready", availability: "available",
}));
let catalog = {
  can_manage: true, revision: 0, sites: [], rooms: [],
  placements: devices.map(d => ({ device_id: d.id, site_id: null, room_id: null })),
};
let fail, denied, auditReads = 0;
const writes = [];

async function routeFixture(route) {
  const req = route.request();
  const pathname = new URL(req.url()).pathname;
  const reply = (json, status = 200) => route.fulfill({ status, json });
  if (!pathname.startsWith("/api/")) {
    if (pathname !== "/" && !/^\/assets\/[\w.-]+$/.test(pathname)) return route.abort();
    return route.fulfill({ path: path.join(__dirname, "../dist", pathname === "/" ? "index.html" : pathname) });
  }
  if (pathname === "/api/v1/devices") return reply({ devices });
  if (pathname === "/api/v1/provisioning") return reply({ discovered: [], paired: [] });
  if (pathname === "/api/v1/locations/audit") {
    auditReads++;
    return reply({ events: [{ seq: 1, principal: "owner", revision: 1, at: Date.now(), op: "create_site",
      outcome: "changed", before: null, after: { site: { id: 1, name: "Home" }, room: null } }] });
  }
  if (pathname !== "/api/v1/locations") return reply({}, 404);
  if (req.method() === "GET") return denied ? reply({ error: "Forbidden" }, 403) : reply(catalog);
  const body = req.postDataJSON();
  writes.push(body);
  assert.equal(body.revision, catalog.revision);
  if (fail) {
    const code = fail;
    fail = undefined;
    if (code === "stale_revision") catalog.revision++;
    if (code === "forbidden") {
      catalog.can_manage = false;
      delete catalog.revision;
    }
    return reply({ code, error: code }, code === "forbidden" ? 403 : 409);
  }
  const { site_id, room_id, device_id, name } = body;
  switch (body.op) {
    case "create_site": catalog.sites.push({ id: 1, name }); break;
    case "rename_site": catalog.sites.find(s => s.id === site_id).name = name; break;
    case "create_room": catalog.rooms.push({ id: 1, name, site_id }); break;
    case "rename_room": catalog.rooms.find(r => r.id === room_id).name = name; break;
    case "delete_room": catalog.rooms = catalog.rooms.filter(r => r.id !== room_id); break;
    case "delete_site": catalog.sites = catalog.sites.filter(s => s.id !== site_id); break;
    case "place": catalog.placements[device_id - 1] = { device_id, site_id, room_id }; break;
    default: assert.fail(body.op);
  }
  return reply({ revision: ++catalog.revision, changed: true, id: 1 });
}

(async () => {
  const browser = await chromium.launch({ channel: "chrome", headless: true });
  try {
    const page = await browser.newPage();
    page.setDefaultTimeout(60000);
    const errors = [];
    page.on("pageerror", err => { console.error(err.message); errors.push(err.message); });
    await page.route("**/*", routeFixture);
    await page.addInitScript(() => localStorage.setItem("penatia.token", "fixture"));
    const button = name => page.getByRole("button", { name, exact: true });
    const click = name => { console.log(name); return button(name).click(); };
    const visible = text => page.getByText(text, { exact: true }).first().waitFor();
    const dialog = page.getByRole("dialog");
    const name = async (action, next) => {
      await click(action);
      await dialog.getByRole("textbox").fill(next);
      await click(action.startsWith("Rename") ? "Save" : "Create");
      await visible(next);
    };
    const site = () => dialog.getByRole("combobox", { name: "Site", exact: true });
    const room = () => dialog.getByRole("combobox", { name: "Room", exact: true });
    await page.goto("https://fixture.invalid/#/locations");
    await visible("No sites yet");
    await name("New site", "Home");
    await name("Rename Home", "House");
    await name("Add room to House", "Lab");
    await name("Rename Lab", "Study");
    await click("Set location for Remote");
    await site().selectOption("1");
    await room().selectOption("1");
    await click("Save");
    await visible("House / Study");
    await click("Set location for Laptop");
    await site().selectOption("1");
    await click("Save");
    await page.locator(".location-row").filter({ hasText: "Laptop" }).getByText("House", { exact: true }).waitFor();
    await click("View audit");
    await visible("Created site · Home");
    await page.locator(".rail").getByText("Overview").click();
    await page.getByLabel("Filter by location").selectOption("room-1");
    assert.equal(await page.locator(".tile").count(), 1);
    await page.getByLabel("Filter by location").selectOption("site-1");
    await click("Group by location");
    assert.equal(await page.locator(".location-group").count(), 2);
    await page.locator(".tile").filter({ hasText: "Remote" }).click();
    await visible("House / Study");
    await click("Set location");
    await site().selectOption("");
    assert.equal(await room().inputValue(), "");
    await click("Save");
    await visible("Unassigned");
    assert.deepEqual(writes.at(-1), { op: "place", device_id: 1, site_id: null, room_id: null, revision: 6 });
    await page.locator(".rail").getByText("Locations").click();
    await click("Delete Study");
    await click("Delete");
    await button("Delete Study").waitFor({ state: "hidden" });
    fail = "not_empty";
    await click("Delete House");
    await click("Delete");
    await dialog.getByText(/Move the devices/).waitFor();
    await click("Cancel");
    await click("Set location for Laptop");
    await site().selectOption("");
    await click("Save");
    await page.locator(".location-row").filter({ hasText: "Laptop" }).getByText("Unassigned").waitFor();
    fail = "stale_revision";
    const count = writes.length;
    await click("Delete House");
    await click("Delete");
    await page.getByText(/Locations changed/).waitFor();
    assert.equal(writes.length, count + 1);
    await click("Dismiss");
    await click("Delete House");
    await click("Delete");
    await visible("No sites yet");
    await page.setViewportSize({ width: 375, height: 780 });
    await name("New site", "A".repeat(64));
    assert(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
    fail = "forbidden";
    await click("New site");
    await dialog.getByRole("textbox").fill("Denied");
    await click("Create");
    await page.getByText(/Read only/).waitFor();
    assert.equal(await button("New site").count(), 0);
    assert.equal(await button("View audit").count(), 0);
    assert.equal(auditReads, 1);
    denied = true;
    await page.reload();
    await page.getByText(/permission to access/).waitFor();
    assert(!(await page.locator("main").innerText()).includes("A".repeat(64)));
    assert.deepEqual(errors, []);
    console.log("All seven operations, filters, grouping, device page, audit, conflicts, permissions and mobile fit passed.");
  } finally {
    await browser.close();
  }
})().catch(e => { console.error(e); process.exitCode = 1; });
