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
    ["Processor", ["cpu-percent", "CPU", 85.0, "%"], ["load-1", "Load · 1 min", 4.0], ["load-5", "Load · 5 min", 4.0],
      ["load-15", "Load · 15 min", 3.5], ["cpu-count", "Logical CPUs", 8],
      ["cpu-model", "CPU model", "13th Gen Intel(R) Core(TM) i5-13420H"], ["os-version", "OS version", "Linux (Arch Linux)"]],
    ["Memory and swap", ["memory-percent", "Memory", 42.0, "%"], ["memory-used", "Memory used", 14e9, "B"],
      ["memory-total", "Memory total", 34359738368, "B"], ["swap-used", "Swap used", 0, "B"],
      ["swap-total", "Swap total", 8 * 2 ** 30, "B"]],
    ["Root volume · /", ["disk-free", "Disk free", 600e9, "B"], ["disk-used", "Disk used", 400e9, "B"],
      ["disk-total", "Disk total", 1000e9, "B"]],
  ].map(([label, ...metrics], index) => ({
    number: index + 1, label, device_type: null,
    capabilities: metrics.map(([name, label, value, unit]) => ({
      ...fixture.endpoints[0].capabilities[0], id: "x.host." + name, label, value,
      type: typeof value === "string" ? "text" : name === "cpu-count" ? "int" : "float", unit: unit || null,
    })),
  })),
};

// Astra R2-01 controlled CPU stream: 10% historically, then exactly 300 s at 85% (or partial/recovered).
let hotCpuMode = "step85"; // "step85" | "partial2m" | "recovered20"
let failComputerTelemetry = false;
let computerShift = 0;

function history(params, device = fixture) {
  const from = Number(params.get("from")),
    to = Number(params.get("to")),
    buckets = Number(params.get("buckets")) || 60;
  const bucket_ms = (to - from) / buckets;
  const now = Date.now();
  const hotStart = now - 300_000;
  return {
    from,
    to,
    bucket_ms,
    series: device.endpoints.flatMap((e, index) => e.capabilities
      .filter((c) => params.get("capabilities").split(",").includes(c.id) && !c.writable && typeof c.value === "number")
      .map((c) => {
        const pts = [];
        for (let i = 0; i < buckets; i++) {
          const bStart = from + bucket_ms * i;
          const bEnd = bStart + bucket_ms;
          const t = bStart + bucket_ms * 0.5;
          if (device === hotCpuHost && c.id === "x.host.cpu-percent") {
            if (hotCpuMode === "partial2m" && t < now - 120_000) continue;
            if (hotCpuMode === "recovered20") {
              pts.push({ t, v: 20, min: 20, max: 20, n: 2 });
              continue;
            }
            // Exact time-weighted average of 10% before hotStart and 85% after hotStart.
            const hotOverlap = Math.max(0, Math.min(bEnd, now) - Math.max(bStart, hotStart));
            const coldOverlap = Math.max(0, bucket_ms - hotOverlap);
            const v = (85 * hotOverlap + 10 * coldOverlap) / bucket_ms;
            pts.push({ t, v, min: coldOverlap > 0 ? 10 : 85, max: hotOverlap > 0 ? 85 : 10, n: 2 });
            continue;
          }
          // Leave a deliberate gap on the first 4 buckets of computer for empty-pin testing.
          if (device === computer && i < 4) continue;
          const base = c.value + (device === computer && c.id === "x.host.cpu-percent" ? computerShift : 0);
          const v = base * (1 + 0.15 * Math.sin(i / (index + 2)) + 0.1 * Math.cos(i / 5));
          pts.push({ t, v, min: v, max: v, n: 1 });
        }
        return { endpoint: e.number, capability: c.id, unit: c.unit, points: pts };
      })),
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
    if (pathname.endsWith(`/${computer.id}/telemetry`)) {
      if (failComputerTelemetry) return route.abort("failed");
      return reply(history(searchParams, computer));
    }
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
    await page.locator(".desktop-live").waitFor();
    await page.locator(".desktop-live").click();
    // R2-05: Daikin phone taps at 10%, 50%, 90% keep scrollWidth <= innerWidth with in-flow panel.
    await page.setViewportSize(phone);
    await page.waitForTimeout(350);
    const ch = page.locator(".climate .strip-plot svg .hit").first();
    await ch.scrollIntoViewIfNeeded();
    const cb = await ch.boundingBox();
    for (const frac of [0.1, 0.5, 0.9]) {
      await page.mouse.click(cb.x + cb.width * frac, cb.y + cb.height / 2);
      await page.locator(".inspect-panel").waitFor();
      assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, `daikin phone overflow at ${frac}`);
      assert.equal(await page.locator(".tooltip:visible").count(), 0);
    }
    await page.locator(".inspect-panel .toolbar-live").click();
    await page.setViewportSize(desktop);
    await page.getByRole("button", { name: "24 hours" }).click();
    await page.locator(".climate .line").first().waitFor();
    await capture("dashboard-24h", desktop);
    await page.getByRole("button", { name: "1 hour" }).click();
  }
  if (owner) await open("Overview");
  const tile = page.locator(".tile").filter({ hasText: computer.name });
  await tile.waitFor();
  assert.deepEqual(await tile.locator("dd").allTextContents(), ["37%", "54%", "96% used", "5"]);
  assert.match(await tile.locator(".verdict").innerText(), /Disk 96% full[^·]*·[^·]*Swap 81% in use[^·]*·[^·]*5 min load 1\.0× cores/);
  // R2-01 controlled reproduction: Render node (10% -> exact 5m at 85%) shows 85% warning on Overview, rail, switcher & all range tabs.
  await page.locator(".attention").getByText(/Render node — CPU 85% over 5 min/).waitFor();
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

  // R2-01: Render node keeps identical 85% warning across 15m, 1h, 24h tabs, plus tidied Intel CPU string & Linux disk copy.
  await open(hotCpuHost.name);
  await page.locator(".verdict").getByText(/CPU 85% over 5 min/).waitFor();
  assert.match(await page.locator(".page-title").innerText(), /Intel Core i5-13420H · 8 cores/);
  assert.doesNotMatch(await page.locator("#chart-disk").innerText(), /APFS/);
  for (const r of ["15 min", "24 hours", "1 hour"]) {
    await page.getByRole("button", { name: r }).click();
    await page.waitForTimeout(350);
    assert.match(await page.locator(".verdict").innerText(), /CPU 85% over 5 min \(High\)/, `R2-01 failed on ${r}`);
  }
  // R2-01: Partial 2-min coverage suppresses 5-min warning AND refuses "Healthy"; recovery clears warning & shows Healthy.
  hotCpuMode = "partial2m";
  await page.locator(".summary-tile").first().getByText(/Partial · 2 min/).waitFor({ timeout: 14000 });
  assert.equal(await page.locator(".verdict").count(), 0);
  assert.equal(await page.locator(".healthy").count(), 0, "partial CPU coverage must not claim Healthy");
  hotCpuMode = "recovered20";
  hotCpuHost.endpoints[0].capabilities[0].value = 20.0;
  await page.locator(".healthy").getByText(/Healthy/).waitFor({ timeout: 14000 });
  hotCpuMode = "step85";
  hotCpuHost.endpoints[0].capabilities[0].value = 85.0;

  await open(computer.name);
  await page.locator(".timechart .line").first().waitFor();
  const host = await page.locator("main").innerText();
  assert.equal(await page.locator(".summary-tile").count(), 5);
  assert.equal(await page.locator(".chart-panel").count(), 6);
  assert.equal(await page.locator(".generic-controls").count(), 0);
  assert.equal(await page.locator(".endpoint").count(), 0, "every host reading is in the host view");
  assert.match(await page.locator(".verdict").innerText(), /Under pressure[\s\S]*Disk 96% full \(Critical\)[\s\S]*Swap 81% in use \(Critical\)[\s\S]*5 min load 1\.0× cores \(High\)/);
  assert.match(host, /Example CPU · 8 cores · 32\sGiB RAM · 995\sGB disk · Linux \(Example 12\)/);
  assert.match(host, /17\.4\sGiB of 32\.0\sGiB/);
  assert.match(host, /5m load 1\.0× of 8 cores/);
  // R2-02: RAM tile header must NOT claim Critical (only Swap line is Critical).
  assert.doesNotMatch(await page.locator(".summary-tile").nth(1).locator(".summary-head").innerText(), /Critical/);
  assert.match(await page.locator(".summary-tile").nth(1).innerText(), /Swap 81%[\s\S]*Critical/);
  // R2-02: CPU tile header must NOT claim High (only 5m load line is High).
  assert.doesNotMatch(await page.locator(".summary-tile").first().locator(".summary-head").innerText(), /High/);
  assert.match(host, /↓ 1\.36\sMB\/s/);
  assert.match(host, /Disk read 1\.00\sMB\/s/, "the prefix is chosen after rounding");
  assert.match(host, /40\.0\sGB available/);
  assert.match(host, /Top-level coding CLIs/);
  assert.match(host, /Agent CLIs\s+5/);
  assert.match(host, /Codex\s+3/);
  assert.match(host, /Not running: Aider, Gemini/);
  assert.doesNotMatch(host, /Endpoint \d|Reported ·/);
  assert.equal(await page.locator("#chart-cpu .rule text").textContent(), "8 cores");
  assert.equal(await page.locator("#chart-cpu .rule line").count(), 1);
  // R2-03: Chart legends show "Now" when live.
  assert.match(await page.locator("#chart-cpu .legend-basis").first().innerText(), /Now/);
  await page.locator("#chart-cpu .chart").first().hover();
  await page.locator(".tooltip").getByText(/Average of/).waitFor();
  assert.match(await page.locator(".toolbar").innerText(), /CPU\s+\d+%[\s\S]*Load 1m[\s\S]*5m[\s\S]*Agent CLIs\s+(?:avg\s+)?\d/);
  assert.equal(await page.locator(".marker").count() >= 6, true, "one cursor across every chart");
  // R2-04: Pin survives refresh unchanged & paused banner stays visible while pinned.
  await page.locator("#chart-cpu .chart").first().click();
  await page.mouse.move(0, 0);
  await page.locator(".desktop-live").waitFor();
  const pinnedReadoutBefore = await page.locator(".toolbar-inspect-desktop").innerText();
  computerShift = 15;
  await page.waitForTimeout(10500);
  assert.equal(await page.locator(".toolbar-inspect-desktop").innerText(), pinnedReadoutBefore, "pinned interval must not drift on refresh");
  computerShift = 0;
  failComputerTelemetry = true;
  await page.locator(".toolbar-paused").getByText(/History paused/).waitFor({ timeout: 13000 });
  failComputerTelemetry = false;
  await page.keyboard.press("ArrowLeft");
  await page.locator(".desktop-live").click();
  assert.equal(await page.locator(".tooltip").count(), 0);
  // R2-04: Clicking empty region at left edge shows "No readings" with visible Back to live exit.
  const cpuHit = page.locator("#chart-cpu .chart svg .hit").first();
  const cpuBox = await cpuHit.boundingBox();
  await page.mouse.click(cpuBox.x + 2, cpuBox.y + cpuBox.height / 2);
  await page.locator(".toolbar-inspect-desktop").getByText(/No readings at/).waitFor();
  await page.locator(".desktop-live").click();
  await capture("host", desktop);
  await capture("host-phone", phone);
  // R2-05: Phone taps at 10%, 50%, 90% keep scrollWidth <= innerWidth, use in-flow panel, no floating tooltip, 44px Back to live.
  await page.setViewportSize(phone);
  await page.waitForTimeout(400);
  for (const sel of ["#chart-cpu .chart svg .hit", "#chart-network .chart svg .hit"]) {
    const hit = page.locator(sel).first();
    await hit.scrollIntoViewIfNeeded();
    const box = await hit.boundingBox();
    for (const frac of [0.1, 0.5, 0.9]) {
      await page.mouse.click(box.x + box.width * frac, box.y + box.height / 2);
      await page.locator(".inspect-panel").waitFor();
      assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, `phone overflow at ${sel} ${frac}`);
      assert.equal(await page.locator(".tooltip:visible").count(), 0, "no floating tooltip on phone");
      const liveBtn = await page.locator(".inspect-panel .toolbar-live").boundingBox();
      assert(liveBtn && liveBtn.height >= 44, "Back to live must be >= 44px on phone");
    }
    await page.locator(".inspect-panel .toolbar-live").click();
  }
  await page.setViewportSize(desktop);
  await capture("host-small", { width: 320, height: 720 });
  for (const c of computer.endpoints[0].capabilities) if (c.nullable) c.value = null;
  await page.getByText(/this agent does not report its CPU count yet/).waitFor();
  assert.equal(await page.locator("#chart-cpu .rule").count(), 0);
  assert.doesNotMatch(await page.locator(".verdict").innerText(), /× cores/);
  assert.doesNotMatch(await page.locator(".summary-tile").first().innerText(), /× of \d+ cores/);
  assert.doesNotMatch(await page.locator(".page-title").innerText(), /Example CPU|Linux \(Example 12\)/);
  console.log("Passed R2-01..R2-08, host identity, core reference, legacy fallback, verdict, tiles, charts, cursor, units and processes");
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
