// Run against the local UI. With PENATIA_OWNER_TOKEN, mix live GETs with
// the fixture. All commands are intercepted, even in the live test.
const { chromium } = require("playwright");
const assert = require("node:assert/strict");
const fs = require("node:fs");

const out = process.argv[2] || "/tmp/penatia-dashboard";
const owner = process.env.PENATIA_OWNER_TOKEN;
const fixture = {
  id: 99001,
  name: "Studio outlets",
  model: "Dual energy meter",
  vendor: "Example",
  plugin: "test.outlets",
  lifecycle: "ready",
  availability: "available",
  endpoints: [4, 8].map((number, i) => ({
    number,
    device_type: null,
    label: i ? "Monitor" : "Desk lamp",
    capabilities: [
      { id: "x.test.load", label: "Load", type: "float", unit: "W", value: i ? 38.6 : 7.8 },
      { id: "0x0006/0x0000", label: "Power", type: "bool", value: true, can_set: true },
      { id: "x.test.limit", label: "Limit", type: "int", value: 80, min: 1, max: 200, unit: "W", can_set: true },
      {
        id: "x.test.restore",
        label: "After outage",
        type: "int",
        value: 1,
        can_set: true,
        choices: [
          { value: 1, label: "Restore" },
          { value: 2, label: "Stay off" },
        ],
      },
    ].map((c) => ({
      unit: null,
      min: null,
      max: null,
      nullable: false,
      choices: [],
      pending: false,
      fidelity: "reported",
      writable: !!c.can_set,
      can_set: false,
      reported_at: Date.now(),
      ...c,
    })),
  })),
};

const computer = {
  ...fixture,
  id: 99002,
  name: "Build machine",
  model: "Penatia Agent",
  plugin: "dev.conol.host@test",
  endpoints: [
    ["Processor", ["cpu-percent", "CPU", 37.18, "%"], ["load-1", "Load · 1 min", 1.5]],
    ["Memory and swap", ["memory-percent", "Memory", 54.3, "%"], ["memory-used", "Memory used", 18e9, "B"]],
    ["Network and disk I/O", ["network-rx", "Network receive", 1360000, "B/s"], ["disk-write", "Disk write", 25000, "B/s"]],
    ["Root volume · /", ["disk-free", "Disk free", 842e9, "B"]],
    ["Coding agent processes", ["agents", "Agent CLIs", 5], ["agents-codex", "Codex", 3]],
  ].map(([label, ...metrics], index) => ({
    number: index + 1, label, device_type: null,
    capabilities: metrics.map(([name, label, value, unit]) => ({
      ...fixture.endpoints[0].capabilities[0], id: "x.host." + name, label, value,
      type: name.startsWith("agents") ? "int" : "float", unit: unit || null,
    })),
  })),
};

function history(params, device = fixture) {
  const from = Number(params.get("from")),
    to = Number(params.get("to"));
  const bucket_ms = (to - from) / 60;
  return {
    from,
    to,
    bucket_ms,
    series: device.endpoints.flatMap((e, index) => e.capabilities
      .filter((c) => params.get("capabilities").split(",").includes(c.id) && !c.writable)
      .map((c) => ({
      endpoint: e.number,
      capability: c.id,
      unit: c.unit,
      points: Array.from({ length: 60 }, (_, i) => {
        const v = c.value * (1 + 0.15 * Math.sin(i / (index + 2)) + 0.1 * Math.cos(i / 5));
        return { t: from + bucket_ms * (i + 0.5), v, min: v, max: v, n: 1 };
      }),
    }))),
  };
}

async function run(browser) {
  fs.mkdirSync(out, { recursive: true });
  const page = await browser.newPage();
  page.setDefaultTimeout(12000);
  const errors = [],
    commands = [];
  page.on("pageerror", (err) => errors.push(err.message));
  let mode = "mixed";
  await page.route("**/api/v1/**", async (route) => {
    const req = route.request();
    const { pathname, searchParams } = new URL(req.url());
    const reply = (json) => route.fulfill({ json });
    if (req.method() !== "GET") {
      const body = req.postDataJSON();
      commands.push(body);
      const c = fixture.endpoints
        .find((e) => e.number === body.endpoint)
        ?.capabilities.find((c) => c.id === body.capability);
      if (c && body.device === fixture.id) c.value = body.value;
      return reply({ command: 1, status: "succeeded", failure: null });
    }
    if (pathname.endsWith("/devices")) {
      if (mode === "empty") return reply({ devices: [] });
      if (mode === "many")
        return reply({
          devices: Array.from({ length: 36 }, (_, i) => ({ ...fixture, id: i + 100, name: `Studio outlets ${i + 1}` })),
        });
      const devices = owner ? (await (await route.fetch()).json()).devices : [];
      return reply({ devices: [...devices, fixture, computer] });
    }
    if (pathname.endsWith(`/${computer.id}/telemetry`)) return reply(history(searchParams, computer));
    if (pathname.endsWith(`/${fixture.id}/telemetry`)) return reply(history(searchParams));
    if (pathname.endsWith("/audit") && [fixture.id, computer.id].includes(Number(searchParams.get("device")))) return reply({ audit: [] });
    return owner ? route.continue() : route.abort();
  });

  const desktop = { width: 1440, height: 940 };
  const phone = { width: 390, height: 844 };
  async function capture(name, size) {
    await page.setViewportSize(size);
    await page.evaluate(() => window.scrollTo(0, 0));
    await page.waitForTimeout(650);
    assert(
      await page
        .locator(".stack .endpoint")
        .evaluateAll((panels) => panels.every((p) => p.clientWidth >= p.parentElement.clientWidth - 4)),
      name + " squeezed endpoint",
    );
    assert(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), name + " overflow");
    await page.screenshot({ path: `${out}/${name}.png`, fullPage: true, animations: "disabled" });
  }
  await page.goto(owner ? "http://127.0.0.1:18080/" : process.env.PENATIA_FIXTURE_URL || "http://127.0.0.1:18080/");
  await page.locator("#token").fill(owner || "fixture");
  await page.getByRole("button", { name: "Connect to gateway" }).click();
  await page.locator(".tile").first().waitFor();
  const open = async (name) => {
    await page.locator("nav a").filter({ hasText: name }).first().click();
    // The old device can still have matching trends until hashchange renders.
    await page.locator("main h1").filter({ hasText: name }).waitFor();
  };
  console.log(await page.locator("main").innerText());
  await capture("overview", desktop);
  await capture("overview-phone", phone);
  if (owner) {
    await open("Daikin remote");
    await page.locator(".climate .line").first().waitFor();
    await page.locator(".ac").waitFor();
    assert.match(await page.locator(".readouts").innerText(), /\d+\.\d/);
    assert.match(await page.locator(".status").first().innerText(), /Online/);
    assert.equal(await page.locator(".ac button:disabled").count(), 0);
    console.log((await page.locator("main").innerText()).slice(0, 420));
    await capture("phone", phone);
    await capture("dashboard", desktop);
    await page.locator(".chart").first().hover();
    await capture("dashboard-crosshair", desktop);
    await page.getByRole("button", { name: "24 hours" }).click();
    await page.locator(".climate .line").first().waitFor();
    await capture("dashboard-24h", desktop);
    await page.getByRole("button", { name: "1 hour" }).click();
  }
  if (owner) await open("Overview");
  const tile = page.locator(".tile").filter({ hasText: computer.name });
  await tile.waitFor();
  assert.deepEqual(await tile.locator("dd").allTextContents(), ["37.2%", "54.3%", "842\u00a0GB", "5"]);
  await open(computer.name);
  await page.locator(".trend .line").first().waitFor();
  assert.equal(await page.locator(".trend").count(), 9);
  assert.equal(await page.locator(".generic-controls").count(), 0);
  assert.match(await page.locator("main").innerText(), /1.36\sMB\/s/);
  assert.match(await page.locator("main").innerText(), /Top-level coding CLIs/);
  assert.match(await page.locator("main").innerText(), /Agent CLIs\s+5/);
  assert.match(await page.locator("main").innerText(), /Codex\s+3/);
  await page.locator(".trend svg").first().hover();
  await page.getByText(/Avg /).first().waitFor();
  await capture("host", desktop);
  await capture("host-small", { width: 320, height: 720 });
  console.log("Passed host summary, byte units, process counts and nine read-only trends");
  await open(fixture.name);
  await page.locator(".trend .line").first().waitFor();
  const trends = page.locator(".trend");
  assert.equal(await trends.count(), 2);
  assert.notEqual(await trends.first().innerText(), await trends.last().innerText());
  await capture("outlets", desktop);
  await capture("outlets-phone", phone);
  await capture("outlets-small", { width: 320, height: 640 });
  const panel = page.locator(".endpoint").last();
  await panel.getByRole("button", { name: "Stay off" }).click();
  await panel.locator("[aria-pressed=true]").filter({ hasText: "Stay off" }).waitFor();
  await panel.getByRole("button", { name: "Off", exact: true }).click();
  await panel.getByLabel("New Limit").fill("56");
  await panel.getByRole("button", { name: "Set", exact: true }).click();
  await panel.getByText("Limit command sent.").waitFor();
  assert.deepEqual(
    commands.map((c) => [c.device, c.endpoint, c.capability, c.value]),
    [
      [fixture.id, 8, "x.test.restore", 2],
      [fixture.id, 8, "0x0006/0x0000", false],
      [fixture.id, 8, "x.test.limit", 56],
    ],
  );
  fixture.endpoints[1].capabilities.push({
    id: "x.test.protection",
    type: "text",
    label: "Protection",
    value: "tripped",
    reported_at: Date.now(),
    fidelity: "reported",
    choices: [{ value: "tripped", label: "Overload", warning: true }],
  });
  fixture.availability = "unavailable";
  await page.getByText(/Device offline/).waitFor();
  assert.equal(await page.locator("fieldset button:enabled").count(), 0);
  await capture("offline", phone);
  await open("Overview");
  await page.locator(".tile").filter({ hasText: "Offline" }).waitFor();
  await page.getByText("Protection · Overload").waitFor();
  await capture("offline-overview", desktop);
  fixture.availability = "available";
  fixture.endpoints[1].capabilities.pop();
  await open(fixture.name);
  await page.locator(".endpoint button:enabled").first().waitFor();
  mode = "many";
  await page.reload();
  // Reload keeps the device hash, but the new registry omits that device.
  await page.getByRole("heading", { name: "Device no longer visible" }).waitFor();
  await page.getByRole("link", { name: "Return to overview" }).click();
  await page.locator(".tile").nth(35).waitFor();
  await capture("many", { width: 320, height: 640 });
  mode = "empty";
  await page.reload();
  await page.getByText("No devices yet").waitFor();
  await capture("empty", desktop);
  await capture("empty-phone", phone);
  assert.deepEqual(errors, []);
  console.log("Passed fixture histories, typed commands, offline transition, 36 devices and empty registry");
}
(async () => {
  const browser = await chromium.launch({ channel: "chrome", headless: true });
  try {
    console.log("Chrome", browser.version());
    await run(browser);
  } finally {
    await browser.close();
  }
})().catch((error) => {
  console.error(error.message.replaceAll(owner || "fixture", "[redacted]"));
  process.exitCode = 1;
});
