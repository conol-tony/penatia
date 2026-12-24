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
  // Processor metadata matches the host plugin, including optional identity fields.
  endpoints: [
    ["Processor", ["cpu-percent", "CPU", 37.18, "%"], ["load-1", "Load · 1 min", 9.5], ["load-5", "Load · 5 min", 8.2],
      ["load-15", "Load · 15 min", 7.1], ["cpu-count", "Logical CPUs", 8],
      ["cpu-model", "CPU model", "Example CPU"], ["os-version", "OS version", "Linux (Example 12)"]],
    ["Memory and swap", ["memory-percent", "Memory", 54.3, "%"], ["memory-used", "Memory used", 18.66e9, "B"],
      ["memory-total", "Memory total", 34359738368, "B"], ["swap-used", "Swap used", 6.5 * 2 ** 30, "B"],
      ["swap-total", "Swap total", 8 * 2 ** 30, "B"]],
    ["Network and disk I/O", ["network-rx", "Network receive", 1360000, "B/s"], ["network-tx", "Network send", 41000, "B/s"],
      ["disk-read", "Disk read", 999999, "B/s"], ["disk-write", "Disk write", 25000, "B/s"]],
    ["Root volume · /", ["disk-free", "Disk free", 40e9, "B"], ["disk-used", "Disk used", 954.6e9, "B"],
      ["disk-total", "Disk total", 994.6e9, "B"]],
    ["Coding agent processes", ["agents", "Agent CLIs", 5], ["agents-claude", "Claude", 2], ["agents-codex", "Codex", 3],
      ["agents-gemini", "Gemini", 0], ["agents-aider", "Aider", 0]],
  ].map(([label, ...metrics], index) => ({
    number: index + 1, label, device_type: null,
    capabilities: metrics.map(([name, label, value, unit]) => ({
      ...fixture.endpoints[0].capabilities[0], id: "x.host." + name, label, value,
      type: typeof value === "string" ? "text" : name.startsWith("agents") || name === "cpu-count" ? "int" : "float",
      nullable: ["cpu-count", "cpu-model", "os-version"].includes(name),
      min: name === "cpu-count" ? 1 : null, unit: unit || null,
    })),
  })),
};

const hotCpuHost = {
  ...fixture,
  id: 99003,
  name: "Render node",
  model: "Penatia Agent",
  plugin: "dev.conol.host@render",
  endpoints: [
    ["Processor", ["cpu-percent", "CPU", 91.2, "%"], ["load-1", "Load · 1 min", 4.0], ["load-5", "Load · 5 min", 4.0],
      ["load-15", "Load · 15 min", 3.5], ["cpu-count", "Logical CPUs", 8]],
    ["Memory and swap", ["memory-percent", "Memory", 42.0, "%"], ["memory-used", "Memory used", 14e9, "B"],
      ["memory-total", "Memory total", 34359738368, "B"], ["swap-used", "Swap used", 0, "B"],
      ["swap-total", "Swap total", 8 * 2 ** 30, "B"]],
    ["Root volume · /", ["disk-free", "Disk free", 600e9, "B"], ["disk-used", "Disk used", 400e9, "B"],
      ["disk-total", "Disk total", 1000e9, "B"]],
  ].map(([label, ...metrics], index) => ({
    number: index + 1, label, device_type: null,
    capabilities: metrics.map(([name, label, value, unit]) => ({
      ...fixture.endpoints[0].capabilities[0], id: "x.host." + name, label, value,
      type: name === "cpu-count" ? "int" : "float", unit: unit || null,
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
      .filter((c) => params.get("capabilities").split(",").includes(c.id) && !c.writable && typeof c.value === "number")
      .map((c) => ({
      endpoint: e.number,
      capability: c.id,
      unit: c.unit,
      points: Array.from({ length: 60 }, (_, i) => {
        const v = device === hotCpuHost && c.id === "x.host.cpu-percent"
          ? 91
          : c.value * (1 + 0.15 * Math.sin(i / (index + 2)) + 0.1 * Math.cos(i / 5));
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
  let failFixtureAudit = false;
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
      return reply({ devices: [...devices, fixture, computer, hotCpuHost] });
    }
    if (pathname.endsWith(`/${computer.id}/telemetry`)) return reply(history(searchParams, computer));
    if (pathname.endsWith(`/${hotCpuHost.id}/telemetry`)) return reply(history(searchParams, hotCpuHost));
    if (pathname.endsWith(`/${fixture.id}/telemetry`)) return reply(history(searchParams));
    if (pathname.endsWith("/audit") && [fixture.id, computer.id, hotCpuHost.id].includes(Number(searchParams.get("device")))) {
      if (Number(searchParams.get("device")) === fixture.id && failFixtureAudit) return route.abort("failed");
      return reply({
        audit:
          Number(searchParams.get("device")) === fixture.id
            ? [
                {
                  seq: 10,
                  at: Date.now() - 120_000,
                  kind: "action_requested",
                  command: null,
                  detail: "set Bool(true)",
                  target: { device: fixture.id, endpoint: 4, capability: "0x0006/0x0000" },
                },
                {
                  seq: 11,
                  at: Date.now() - 119_000,
                  kind: "action_succeeded",
                  command: 10,
                  detail: "",
                  target: { device: fixture.id, endpoint: 4, capability: "0x0006/0x0000" },
                },
              ]
            : [],
      });
    }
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
    const id = name === "Overview" ? null : await page.evaluate(async (name) => {
      const devices = await (await fetch("/api/v1/devices", {
        headers: { Authorization: "Bearer " + localStorage.getItem("penatia.token") },
      })).json();
      return devices.devices.find((d) => d.name.startsWith(name)).id;
    }, name);
    await page.evaluate((id) => (location.hash = id ? `#/devices/${id}` : "#/"), id);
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
    assert.equal(await page.locator(".climate-strips .strip").count(), 2, "climate history uses two aligned strips");
    assert.match(await page.locator(".readouts").innerText(), /\d+\.\d/);
    assert.match(await page.locator(".status").first().innerText(), /Online/);
    assert.equal(await page.locator(".ac button:disabled").count(), 0);
    console.log((await page.locator("main").innerText()).slice(0, 420));
    await capture("phone", phone);
    await capture("dashboard", desktop);
    await page.locator(".climate .strip-plot svg .hit").first().hover();
    await page.locator(".climate .tooltip").getByText(/Average of/).waitFor();
    assert.match(await page.locator(".climate .tooltip-time").innerText(), /\d{2}:\d{2}:\d{2}–\d{2}:\d{2}:\d{2}/);
    await capture("dashboard-crosshair", desktop);
    await page.locator(".climate .strip-plot svg .hit").first().click();
    await page.getByRole("button", { name: "Back to live" }).waitFor();
    await page.getByRole("button", { name: "Back to live" }).click();
    await page.getByRole("button", { name: "24 hours" }).click();
    await page.locator(".climate .line").first().waitFor();
    await capture("dashboard-24h", desktop);
    await page.getByRole("button", { name: "1 hour" }).click();
  }
  if (owner) await open("Overview");
  const tile = page.locator(".tile").filter({ hasText: computer.name });
  await tile.waitFor();
  assert.deepEqual(await tile.locator("dd").allTextContents(), ["37%", "54%", "96% used", "5"]);
  assert.match(await tile.locator(".verdict").innerText(), /Disk 96% full[^·]*· Swap 81% in use[^·]*· Load 1\.0× cores/);
  // Overview attention list flags sustained high CPU on Render node as well.
  await page.locator(".attention").getByText(/Render node — CPU 91% over 5 min/).waitFor();
  assert.match(await page.locator(".page-title").innerText(), /needs? attention/);
  // Hysteresis: disk stepping from 96% (Critical) to 94.5% stays Critical until below 94%.
  const diskFreeCap = computer.endpoints[3].capabilities.find((c) => c.id === "x.host.disk-free");
  const diskUsedCap = computer.endpoints[3].capabilities.find((c) => c.id === "x.host.disk-used");
  diskFreeCap.value = 54.7e9; // 94.5% used (in 94..95% deadband)
  diskUsedCap.value = 939.9e9;
  await tile.locator(".verdict").getByText(/Disk 9[45]% full/).waitFor({ timeout: 7000 });
  assert.match(await tile.locator(".verdict").innerText(), /Under pressure[\s\S]*Disk 9[45]% full\s*\(Critical\)/);
  // Restore to 96% for the rest of the checks.
  diskFreeCap.value = 40e9;
  diskUsedCap.value = 954.6e9;
  await tile.locator(".verdict").getByText(/Disk 96% full/).waitFor({ timeout: 7000 });
  await open(computer.name);
  await page.locator(".timechart .line").first().waitFor();
  const host = await page.locator("main").innerText();
  assert.equal(await page.locator(".summary-tile").count(), 5);
  assert.equal(await page.locator(".chart-panel").count(), 6);
  assert.equal(await page.locator(".generic-controls").count(), 0);
  assert.equal(await page.locator(".endpoint").count(), 0, "every host reading is in the host view");
  assert.match(await page.locator(".verdict").innerText(), /Under pressure\s+Disk 96% full[^·]*· Swap 81% in use[^·]*· Load 1\.0× cores/);
  assert.match(host, /Example CPU · 8 cores · 32\sGiB RAM · 995\sGB disk · Linux \(Example 12\)/);
  assert.match(host, /17\.4\sGiB of 32\.0\sGiB/);
  assert.match(host, /1\.0× 8 cores/);
  assert.match(host, /↓ 1\.36\sMB\/s/);
  assert.match(host, /Disk read 1\.00\sMB\/s/, "the prefix is chosen after rounding");
  assert.match(host, /40\.0\sGB available/);
  assert.match(host, /Top-level coding CLIs/);
  assert.match(host, /Agent CLIs\s+5/);
  assert.match(host, /Codex\s+3/);
  assert.match(host, /Not running: Gemini, Aider/);
  assert.doesNotMatch(host, /Endpoint \d|Reported ·/);
  assert.equal(await page.locator("#chart-cpu .rule text").textContent(), "8 cores");
  assert.equal(await page.locator("#chart-cpu .rule line").count(), 1);
  await page.locator("#chart-cpu .chart").first().hover();
  await page.locator(".tooltip").getByText(/Average of/).waitFor();
  assert.match(await page.locator(".toolbar").innerText(), /CPU\s+\d+%[\s\S]*Agent CLIs\s+\d/);
  assert.equal(await page.locator(".marker").count() >= 6, true, "one cursor across every chart");
  await page.locator("#chart-cpu .chart").first().click();
  await page.mouse.move(0, 0);
  await page.getByRole("button", { name: "Back to live" }).waitFor();
  await page.keyboard.press("ArrowLeft");
  await page.getByRole("button", { name: "Back to live" }).click();
  assert.equal(await page.locator(".tooltip").count(), 0);
  await capture("host", desktop);
  await capture("host-phone", phone);
  await capture("host-small", { width: 320, height: 720 });
  for (const c of computer.endpoints[0].capabilities) if (c.nullable) c.value = null;
  await page.getByText(/this agent does not report its CPU count yet/).waitFor();
  assert.equal(await page.locator("#chart-cpu .rule").count(), 0);
  assert.doesNotMatch(await page.locator(".verdict").innerText(), /× cores/);
  assert.doesNotMatch(await page.locator(".summary-tile").first().innerText(), /× \d+ cores/);
  assert.doesNotMatch(await page.locator(".page-title").innerText(), /Example CPU|Linux \(Example 12\)/);
  console.log("Passed host identity, core reference and legacy fallback, verdict, tiles, charts, cursor, units and processes");
  await open(fixture.name);
  await page.locator(".trend .line").first().waitFor();
  assert.match(await page.locator("main").innerText(), /Recent commands/);
  assert.match(await page.locator(".activity").innerText(), /Checked /);
  assert.match(await page.locator(".activity .event-time").first().innerText(), /\d{2}:\d{2} · /);
  // Stale command log shows paused banner while preserving cached rows.
  failFixtureAudit = true;
  await page.locator(".activity .paused").getByText(/Command log paused · updated .* · retrying/).waitFor({ timeout: 13000 });
  assert.equal(await page.locator(".activity .event").count(), 1);
  failFixtureAudit = false;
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
  await page.getByText(/Device offline.*Controls are disabled/).waitFor();
  assert.equal(await page.locator("fieldset button:enabled").count(), 0);
  await capture("offline", phone);
  await open("Overview");
  await page.locator(".tile").filter({ hasText: "Offline" }).waitFor();
  await page.locator(".tile").getByText("Protection · Overload").waitFor();
  await page.locator(".attention").getByText(/Offline since .*Protection · Overload/).waitFor();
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
