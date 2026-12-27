// From repository root with a fresh disposable PostgreSQL cluster, Playwright,
// built web/dist, cargo build -p penatia -p penatia-agent and cargo xtask plugins. No LAN access.
const { chromium } = require("playwright");
const assert = require("node:assert/strict");
const { randomBytes, createHmac, createECDH, hkdfSync } = require("node:crypto");
const { spawn, execFileSync } = require("node:child_process");
const { once } = require("node:events");
const fs = require("node:fs");
const net = require("node:net");
const os = require("node:os");
const path = require("node:path");
const readline = require("node:readline");
const { setTimeout: sleep } = require("node:timers/promises");

const db = process.env.PENATIA_TEST_DATABASE_URL;
assert(db && ["127.0.0.1", "localhost"].includes(new URL(db).hostname), "Use a disposable local test database");
const host = "127.0.0.1";
const base = "http://127.0.0.1:18089/api/v1/";
const random = () => randomBytes(16).toString("hex");
const mac = (key, data) => createHmac("sha256", key).update(data).digest("hex");
const token = random() + random();
const legacy = random() + random();
const dir = fs.mkdtempSync(require("node:os").tmpdir() + "/penatia-pd1-");
const config = dir + "/test.toml";
fs.writeFileSync(
  config,
  fs
    .readFileSync("deploy/penatia.toml", "utf8")
    .replaceAll("/usr/share/penatia/plugins", process.cwd() + "/target/plugins")
    .replace("0.0.0.0:14626", "127.0.0.1:14636")
    .replace("0.0.0.0:14627", "127.0.0.1:14637"),
);
const udp = require("node:dgram").createSocket("udp4");
const sockets = new Set();
let gateway, browser, relay;

async function api(path, method = "GET", body) {
  const result = await fetch(base + path, {
    method,
    headers: { Authorization: "Bearer " + token, "Content-Type": "application/json" },
    body: JSON.stringify(body),
    signal: AbortSignal.timeout(10000),
  });
  const data = await result.json();
  assert(result.ok, path + " " + JSON.stringify(data));
  return data;
}

async function until(f, attempts = 200) {
  for (let i = 0; i < attempts; i++) {
    const value = await f();
    if (value) return value;
    await sleep(150);
  }
  throw Error("Timed out waiting for " + f);
}

async function start(withLegacy = true) {
  gateway = spawn(
    "target/debug/penatia",
    ["serve", "--listen", "127.0.0.1:18089", "--config", config, "--web-dir", "web/dist"],
    {
      stdio: "inherit",
      env: {
        PATH: process.env.PATH,
        PENATIA_DATABASE_URL: db,
        PENATIA_DEVICE_BIND: host,
        PENATIA_OWNER_TOKEN: token,
        PENATIA_DAIKIN_KEY: withLegacy ? legacy : "",
        PENATIA_APP_DB_PASSWORD: random(),
        PENATIA_TELEMETRY_DB_PASSWORD: random(),
      },
    },
  );
  await until(async () => {
    assert.equal(gateway.exitCode, null);
    return api("provisioning").catch(() => false);
  }, 1200); // Debug Wasmtime JITs each restored instance before listening.
}

async function stop() {
  for (const socket of sockets) socket.destroy();
  if (gateway && gateway.exitCode === null && !gateway.signalCode) {
    const exited = once(gateway, "exit");
    gateway.kill();
    await exited;
  }
}

async function connect(id, key, revoked = false, metrics) {
  const socket = net.connect(14636, host);
  sockets.add(socket);
  socket.setTimeout(12000, () => socket.destroy());
  const reader = readline.createInterface({ input: socket })[Symbol.asyncIterator]();
  const line = async () => {
    const { value } = await reader.next();
    assert(value, "session closed");
    return value;
  };
  const device = random();
  const nonces = (await line()) + device;
  assert.match(nonces, /^[0-9a-f]{64}$/);
  socket.write(device + "\n");
  let tx = 0,
    rx = 0;
  const sign = (dir, n, text) => mac(key, "P1" + dir + nonces + n.toString(16).padStart(8, "0") + text);
  const send = (text) => socket.write(sign("D", tx++, text) + " " + text + "\n");
  const read = async () => {
    const record = await line();
    const text = record.slice(65);
    assert.equal(record.slice(0, 65), sign("G", rx++, text) + " ");
    return text;
  };
  send(id === "legacy" ? "hello" : "hello " + id);
  if (revoked) {
    assert.equal(await line(), "removed " + mac(key, "remove " + id));
    socket.destroy();
    return;
  }
  assert.equal(await read(), "ready");
  const report = metrics ?? {
    power: true,
    mode: "COOL",
    temp: 24.5,
    fan: "AUTO",
    swingV: true,
    swingH: false,
    powerful: false,
    econo: false,
    quiet: false,
    sensor: false,
    comfort: false,
    onTimer: null,
    offTimer: null,
    clock: "13:45",
    day: 6,
    autosend: true,
    sends: 12,
    irPower: "ok",
    vbatMv: 4012,
    batteryPercent: 81,
    chargeState: "charging",
    charger: "charging",
    tempC: 24.6,
    rh: 55.2,
    hPa: 1008.3,
    envStatus: "ok",
    envAgeS: 3,
  };
  send(JSON.stringify(report));
  assert.equal(await read(), ".");
  return { read, send, report, socket };
}

async function claim(fields) {
  const socket = net.connect(14636, host);
  sockets.add(socket);
  const lines = readline.createInterface({ input: socket })[Symbol.asyncIterator]();
  assert.match((await lines.next()).value, /^[0-9a-f]{32}$/);
  socket.write("PC2 " + fields + " via test-box gateway.example 24626\n");
  return lines;
}

async function enroll(page, name, profile = "daikin-remote sf32", tcp = false) {
  const id = random();
  const dh = createECDH("prime256v1");
  const fields = id + " " + profile + " 2 " + dh.generateKeys("hex").slice(2);
  const announce = () => udp.send("PD2 " + fields, 14638, host);
  const stream = tcp ? await claim(fields) : null;
  if (!tcp) announce();
  const pending = await until(async () => (await api("provisioning")).discovered.find((d) => d.id === id));
  assert.equal(pending.source, tcp ? "tcp" : "lan");
  if (tcp) {
    assert.equal(pending.hostname, "test-box");
    const duplicate = await claim(fields);
    assert((await duplicate.next()).done, "Duplicate claim should be closed");
    assert(!(await devices()).some((d) => d.plugin.endsWith("@" + id)));
  }
  await page.goto(base.split("/api/")[0] + "/#/");
  await page.getByText(id.slice(0, 8), { exact: true }).waitFor();
  assert.equal(await page.locator("main h1").count(), 1, "stale device page after removal");
  const form = page.locator("form.enrollment").filter({ hasText: id.slice(0, 8) });
  for (const width of [320, 390, 1440]) {
    await page.setViewportSize({ width, height: 900 });
    await page.screenshot({ path: dir + "/" + name + "-" + width + ".png", fullPage: true });
    const overflow = await page.evaluate(() =>
      document.documentElement.scrollWidth <= innerWidth
        ? []
        : Array.from(document.querySelectorAll("*"))
            .filter((e) => e.getBoundingClientRect().right > innerWidth)
            .map((e) => [e.tagName, e.className, e.getBoundingClientRect().right]),
    );
    assert.deepEqual(overflow, []);
  }
  if (tcp) {
    assert.match(await form.innerText(), /Remote TCP/);
    assert.equal(await form.getByLabel("Device name").inputValue(), "test-box");
  }
  await form.getByLabel("Device name").fill(name);
  const response = page.waitForResponse(
    (r) => r.url() === base + "provisioning" && r.request().method() === "POST",
    { timeout: 45000 },
  );
  await form.getByRole("button", { name: "Adopt", exact: true }).click();
  assert.equal((await response).status(), 200);
  await page.getByText("Adopting…", {exact:true}).first().waitFor();
  const listing = JSON.stringify(await api("provisioning"));
  let data;
  if (tcp) {
    data = (await stream.next()).value;
    // Simulate a dropped offer. The original identity retrieves the same packet.
    const retry = await claim(fields);
    assert.equal((await retry.next()).value, data);
  } else {
    const reply = once(udp, "message", { signal: AbortSignal.timeout(3000) });
    announce();
    data = (await reply)[0].toString();
  }
  const payload = data.slice(0, -65);
  const address = tcp ? "gateway.example 24626" : "127.0.0.1 14636";
  assert.equal(payload.slice(0, -129), "PG2 " + id + " " + profile + " 2 " + address);
  const shared = dh.computeSecret(Buffer.from("04" + payload.slice(-128), "hex"));
  const key = Buffer.from(hkdfSync("sha256", shared, id, payload, 32)).toString("hex");
  assert.equal(data.slice(-65), " " + mac(key, payload));
  assert(!listing.includes(key));
  console.log("Discovery, one-click adoption and verified delivery:", name);
  return { id, key };
}

const devices = async () => (await api("devices")).devices;
async function test() {
  relay = spawn(
    "python3",
    ["-B", "-c", "from deploy.discovery import forward; forward(('127.0.0.1', 14638), ('127.0.0.1', 14637))"],
    { stdio: "inherit" },
  );
  await start(false);
  assert.deepEqual(await devices(), []);
  assert.deepEqual(await api("provisioning"), { discovered: [], paired: [], agent_updates: true });
  await stop();
  console.log("Fresh install starts with no legacy key or placeholder device");
  await start();
  await connect("legacy", legacy);
  await until(async () => (await devices()).some((d) => d.id === 1 && d.availability === "available"));
  try {
    browser = await chromium.launch({ channel: "chrome", headless: true });
  } catch {
    browser = await chromium.launch({ headless: true });
  }
  const page = await browser.newPage();
  page.setDefaultTimeout(12000);
  const errors = [];
  page.on("pageerror", (e) => errors.push(e.message));
  await page.goto(base.split("/api/")[0]);
  await page.locator("#token").fill(token);
  await page.getByRole("button", { name: "Connect to gateway" }).click();
  await page.locator("summary").filter({ hasText: "Add device" }).waitFor();
  const computer = await enroll(page, "Build server", "host linux");
  const first = await enroll(page, "Study");
  await stop();
  await start();
  const metrics = {
    cpu_count: 8, cpu_model: "Example CPU", os_version: "Linux (Example 12)",
    cpu: 37, load: [1, 2, 3], memory: [4e9, 8e9], swap: [0, 0], root: [1e11, 2e11],
    network: [100, 200], disk: [300, 400], agents: [1, 2, 0, 0, 1, 0, 0, 0],
  };
  await connect(computer.id, computer.key, false, metrics);
  const machine = await until(async () => (await devices()).find((d) => d.name === "Build server" && d.availability === "available"));
  assert.equal(machine.plugin, "dev.conol.host@" + computer.id);
  const caps = machine.endpoints.flatMap((e) => e.capabilities);
  assert.equal(caps.length, 64);
  assert(caps.filter((c) => c.id.startsWith("x.conol.")).every((c) => c.nullable && c.value === null));
  const gpuScan = caps.find((c) => c.id === "x.host.gpu-scan");
  assert(gpuScan && gpuScan.nullable && !gpuScan.writable && gpuScan.value === null);
  const agentCaps = caps.filter((c) => c.id.startsWith("x.host.agent-"));
  assert.equal(agentCaps.length, 7);
  assert(agentCaps.every((c) => c.nullable && c.value === null && c.type === "text" && c.label && !c.writable));
  assert(caps.every((c) => c.label && !c.writable));
  assert.equal(caps.find((c) => c.id === "x.host.agents").value, 4);
  assert.equal(caps.find((c) => c.id === "x.host.drive-scan").label, "Disk health scan");
  const processor = machine.endpoints.find((e) => e.number === 1);
  const count = processor.capabilities.find((c) => c.id === "x.host.cpu-count");
  assert.deepEqual([count.label, count.type, count.unit, count.value], ["Logical CPUs", "int", null, 8]);
  assert.equal(caps.find((c) => c.id === "x.host.cpu-model").value, metrics.cpu_model);
  assert.equal(caps.find((c) => c.id === "x.host.os-version").value, metrics.os_version);
  console.log("Restored host template, labels and 64 read-only capabilities including logical CPUs, drive-scan, GPU scan and agent update fields");
  const remote = await connect(first.id, first.key);
  const device = await until(async () =>
    (await devices()).find((d) => d.name === "Study" && d.availability === "available"),
  );
  assert(device.plugin.endsWith("@" + first.id));
  assert(device.endpoints.flatMap((e) => e.capabilities).some((c) => c.value === 24.6));
  const result = api("commands", "POST", {
    device: device.id,
    endpoint: 1,
    capability: "0x0201/0x0011",
    value: 25.5,
    wait_ms: 8000,
  });
  const command = await remote.read();
  assert.match(command, /^set \d+ ac temp 25\.5$/);
  // A missed UART notification can defer processing until the SF32 safety poll.
  await sleep(3500);
  remote.send(
    "done " + command.split(" ")[1] + " 12 " + JSON.stringify({ ...remote.report, temp: 25.5, sends: 13 }),
  );
  assert.equal(await remote.read(), ".");
  assert.equal((await result).status, "succeeded");
  console.log("Legacy device 1, restored pairing, telemetry, command and acknowledgement:", command);

  // Unit 1 (P4 / A8): exercise the locations API directly on the disposable gateway
  // across assign -> restart -> redeclare -> online/offline retire -> re-pair,
  // comparing non-empty frozen telemetry buckets and retained DB rows.
  const frozenCap = "0x0402/0x0000";
  await until(async () => {
    const nowMs = Date.now();
    const res = await api(
      `devices/${device.id}/telemetry?capabilities=${encodeURIComponent(frozenCap)}&from=${nowMs - 120000}&to=${nowMs + 1000}&buckets=12`,
    );
    return res.series.some((s) => s.capability === frozenCap && s.points.length > 0);
  });
  const frozenTo = Date.now();
  const frozenFrom = frozenTo - 120000;
  const frozenBuckets = 12;
  // Wait past one full 1 s telemetry batch flush so every reading with ts < frozenTo is
  // committed to PostgreSQL before capturing telemetryBefore, and no later reading can
  // land inside [frozenFrom, frozenTo).
  await sleep(1500);
  const frozenQuery = `capabilities=${encodeURIComponent(frozenCap)}&from=${frozenFrom}&to=${frozenTo}&buckets=${frozenBuckets}`;
  const telemetryBefore = await api(`devices/${device.id}/telemetry?${frozenQuery}`);
  assert.equal(telemetryBefore.device, device.id);
  assert.equal(telemetryBefore.series.length, 1);
  assert.equal(telemetryBefore.series[0].capability, frozenCap);
  assert.equal(telemetryBefore.series[0].endpoint, 2);
  assert(telemetryBefore.series[0].points.length > 0, "expected persisted numeric sample before assignment");
  for (const pt of telemetryBefore.series[0].points) {
    assert(Number.isFinite(pt.t) && Number.isFinite(pt.v) && Number.isFinite(pt.min) && Number.isFinite(pt.max));
    assert(Number.isInteger(pt.n) && pt.n >= 1);
  }

  const loc0 = await api("locations");
  assert.equal(loc0.can_manage, true);
  assert.equal(loc0.revision, 0);
  assert.deepEqual(loc0.sites, []);
  assert.deepEqual(loc0.rooms, []);
  assert.deepEqual(
    loc0.placements.find((p) => p.device_id === device.id),
    { device_id: device.id, site_id: null, room_id: null },
  );
  const siteHome = await api("locations", "POST", { op: "create_site", revision: 0, name: "Home" });
  const roomStudy = await api("locations", "POST", {
    op: "create_room",
    revision: siteHome.revision,
    site_id: siteHome.id,
    name: "Study",
  });
  const placedStudy = await api("locations", "POST", {
    op: "place",
    revision: roomStudy.revision,
    device_id: device.id,
    site_id: siteHome.id,
    room_id: roomStudy.id,
  });
  const placedLegacy = await api("locations", "POST", {
    op: "place",
    revision: placedStudy.revision,
    device_id: 1,
    site_id: siteHome.id,
    room_id: null,
  });
  assert.equal(placedLegacy.revision, 4);
  // Assignment preserves device identity, series identity, and every frozen bucket field.
  const telemetryAfterAssign = await api(`devices/${device.id}/telemetry?${frozenQuery}`);
  assert.deepEqual(telemetryAfterAssign, telemetryBefore);

  // Restart gateway and reconnect (redeclare) -> placement and frozen telemetry survive identically.
  await stop();
  await start();
  const remote2 = await connect(first.id, first.key);
  await until(async () =>
    (await devices()).find((d) => d.id === device.id && d.availability === "available"),
  );
  const locAfterRestart = await api("locations");
  assert.equal(locAfterRestart.revision, 4);
  assert.deepEqual(
    locAfterRestart.placements.find((p) => p.device_id === device.id),
    { device_id: device.id, site_id: siteHome.id, room_id: roomStudy.id },
  );
  assert.deepEqual(
    locAfterRestart.placements.find((p) => p.device_id === 1),
    { device_id: 1, site_id: siteHome.id, room_id: null },
  );
  const telemetryAfterRestart = await api(`devices/${device.id}/telemetry?${frozenQuery}`);
  assert.deepEqual(telemetryAfterRestart, telemetryBefore);
  console.log("Locations API: site/room assign and frozen telemetry buckets preserved across restart and redeclaration");

  await page.reload();
  await page.locator("nav a").filter({ hasText: "Study" }).click();
  await page.getByText("Device settings", { exact: true }).click();
  await page.getByRole("button", { name: "Remove device" }).click();
  await page.screenshot({ path: dir + "/remove.png", fullPage: true });
  await page.getByRole("button", { name: "Confirm removal" }).click();
  assert.equal(await remote2.read(), "leave");
  await until(async () => !(await devices()).some((d) => d.id === device.id));
  const locAfterRemove = await api("locations");
  assert.equal(locAfterRemove.revision, 5);
  assert(!locAfterRemove.placements.some((p) => p.device_id === device.id));
  const auditAfterRemove = await api("locations/audit?limit=1");
  assert.equal(auditAfterRemove.events[0].op, "place");
  assert.equal(auditAfterRemove.events[0].reason, "retired");
  assert.equal(auditAfterRemove.events[0].target.id, device.id);
  assert.deepEqual(auditAfterRemove.events[0].after, { site: null, room: null });
  await stop();
  await start();
  await connect(first.id, first.key, true);
  assert(!(await devices()).some((d) => d.id === device.id));
  console.log("Signed leave, persistent removal, retired location detach and old credential rejected");
  const next = await enroll(page, "Study again");
  assert.notEqual(next.key, first.key);
  await connect(next.id, next.key);
  const added = await until(async () =>
    (await devices()).find((d) => d.name === "Study again" && d.availability === "available"),
  );
  assert.notEqual(added.id, device.id);
  const locAfterRepair = await api("locations");
  assert.deepEqual(
    locAfterRepair.placements.find((p) => p.device_id === added.id),
    { device_id: added.id, site_id: null, room_id: null },
  );
  // Retained telemetry rows remain in PostgreSQL under the old device ID after removal,
  // and the newly paired device ID inherits ZERO points over the old frozen interval.
  const psqlBin = fs.existsSync("/opt/homebrew/bin/psql") ? "/opt/homebrew/bin/psql" : "psql";
  const retainedCount = Number(
    execFileSync(
      psqlBin,
      [
        db,
        "-At",
        "-c",
        `SELECT count(*) FROM telemetry.telemetry WHERE device_id = ${device.id} AND ts >= to_timestamp(${frozenFrom} / 1000.0) AND ts < to_timestamp(${frozenTo} / 1000.0);`,
      ],
      { encoding: "utf8" },
    ).trim(),
  );
  assert(retainedCount > 0, `expected retained telemetry rows for old device ${device.id}, got ${retainedCount}`);
  const telemetryNewOnOldWindow = await api(`devices/${added.id}/telemetry?${frozenQuery}`);
  assert.equal(telemetryNewOnOldWindow.device, added.id);
  assert(
    telemetryNewOnOldWindow.series.every((s) => s.points.length === 0),
    `new device ${added.id} must not inherit telemetry from old interval: ${JSON.stringify(telemetryNewOnOldWindow)}`,
  );
  console.log(`Retained ${retainedCount} telemetry row(s) under old device ${device.id}; new device ${added.id} has 0 points over frozen interval`);
  assert((await devices()).some((d) => d.id === 1));
  // Remove offline after detaching the station. Even the environment key
  // must not resurrect the original slot after a restart, and its placement is detached.
  await api("provisioning/legacy", "DELETE");
  const locAfterOfflineRetire = await api("locations");
  assert.equal(locAfterOfflineRetire.revision, 6);
  const auditAfterOfflineRetire = await api("locations/audit?limit=1");
  assert.equal(auditAfterOfflineRetire.events[0].op, "place");
  assert.equal(auditAfterOfflineRetire.events[0].reason, "retired");
  assert.equal(auditAfterOfflineRetire.events[0].target.id, 1);
  await stop();
  await start();
  await connect("legacy", legacy, true);
  assert(!(await devices()).some((d) => d.id === 1));
  await connect(next.id, next.key);
  console.log("Legacy revocation survives the environment key, new remote unaffected");
  const tcp = await enroll(page, "Tunnel", "host macos", true);
  await connect(tcp.id, tcp.key, false, metrics);
  await until(async () => (await devices()).find((d) => d.name === "Tunnel" && d.availability === "available"));
  console.log("TCP claim, duplicate rejection, same-socket offer, retry and P1 telemetry passed");

  // Penatia #12 E2E: real penatia-agent binary + PENATIA_SMARTCTL fixture script -> P1 ->
  // runner/packaged host guest -> PostgreSQL -> browser: pass -> fail -> permission denied ->
  // disconnect -> gateway restart (unchanged SeriesIds), plus connected drive removal &
  // independent replacement history on a live host session.
  const agentBin = "target/debug/penatia-agent";
  assert(
    fs.existsSync(agentBin),
    "Build target/debug/penatia-agent first: cargo build -p penatia -p penatia-agent",
  );
  const queryDriveSeries = (devId, pattern) =>
    execFileSync(
      psqlBin,
      [
        db,
        "-At",
        "-c",
        `SELECT extension, id FROM app.capabilities WHERE device_id = ${devId} AND endpoint = 4 AND extension LIKE '${pattern}' ORDER BY extension;`,
      ],
      { encoding: "utf8" },
    ).trim();

  {
    const agentHome = fs.mkdtempSync(dir + "/agent-home-");
    const modeFile = dir + "/smartctl-mode";
    const fakeSmartctl = dir + "/fake-smartctl";
    fs.writeFileSync(modeFile, "pass");
    fs.writeFileSync(
      fakeSmartctl,
      `#!/bin/sh
mode=$(cat "${modeFile}" 2>/dev/null || echo pass)
case "$mode" in
  pass)
    printf '%s\n' '{"smartctl":{"exit_status":0,"messages":[]},"smart_status":{"passed":true},"temperature":{"current":41},"power_on_time":{"hours":1200},"nvme_smart_health_information_log":{"percentage_used":5,"media_errors":0,"critical_warning":0,"data_units_written":1953125}}'
    exit 0
    ;;
  fail)
    printf '%s\n' '{"smartctl":{"exit_status":24,"messages":[{"string":"SMART overall-health self-assessment test result: FAILED!"}]},"smart_status":{"passed":false},"temperature":{"current":59},"power_on_time":{"hours":1201}}'
    exit 24
    ;;
  perm)
    printf '%s\n' '{"smartctl":{"exit_status":2,"messages":[{"string":"Smartctl open device: failed: Permission denied"}]}}'
    exit 2
    ;;
esac
`,
      { mode: 0o755 },
    );

    const startAgent = () =>
      spawn(agentBin, ["--gateway", "127.0.0.1:14636"], {
        stdio: "inherit",
        env: {
          PATH: process.env.PATH,
          HOME: agentHome,
          PENATIA_SMARTCTL: fakeSmartctl,
          PENATIA_SMART_DIR: dir + "/no-export",
        },
      });

    let agentProc = startAgent();
    const stopAgent = async () => {
      if (agentProc && agentProc.exitCode === null && !agentProc.signalCode) {
        const exited = once(agentProc, "exit");
        agentProc.kill();
        await exited;
      }
    };
    try {
      const pendingAgent = await until(
        async () => (await api("provisioning")).discovered.find((d) => d.source === "tcp"),
        120,
      );
      await page.goto(base.split("/api/")[0] + "/#/");
      await page.getByText(pendingAgent.id.slice(0, 8), { exact: true }).waitFor();
      const form = page.locator("form.enrollment").filter({ hasText: pendingAgent.id.slice(0, 8) });
      await form.getByLabel("Device name").fill("Drive E2E host");
      await form.getByRole("button", { name: "Adopt", exact: true }).click();

      // Phase 1: pass -> drive capabilities declared via runner emit::extend and visible in UI.
      const hostDev = await until(async () => {
        const d = (await devices()).find((x) => x.name === "Drive E2E host" && x.availability === "available");
        if (!d) return null;
        const ep4 = d.endpoints.find((e) => e.number === 4);
        const infoCap = ep4?.capabilities.find((c) => /^x\.host\.drive-[0-9a-f]{12}-info$/.test(c.id) && c.value);
        return infoCap ? d : null;
      }, 240);
      const ep4Pass = hostDev.endpoints.find((e) => e.number === 4);
      const infoCap = ep4Pass.capabilities.find((c) => /^x\.host\.drive-[0-9a-f]{12}-info$/.test(c.id) && c.value);
      const driveId = infoCap.id.match(/^x\.host\.drive-([0-9a-f]{12})-info$/)[1];
      const healthCap = ep4Pass.capabilities.find((c) => c.id === `x.host.drive-${driveId}-health`);
      assert.equal(healthCap.value, true, "expected SMART passed on phase 1");

      const seriesBefore = queryDriveSeries(hostDev.id, `x.host.drive-${driveId}-%`);
      const beforeRows = seriesBefore.split("\n").filter(Boolean);
      assert.equal(beforeRows.length, 11, `expected 11 dynamic drive capabilities, got: ${seriesBefore}`);
      assert(
        beforeRows.some((r) => r.startsWith(`${healthCap.id}|`)),
        `expected selected dynamic health extension ${healthCap.id} in app.capabilities: ${seriesBefore}`,
      );

      // Phase 2: fail -> restart agent so sweep runs immediately with failing SMART fixture ->
      // Overview shows Drive E2E host's SMART failure specifically (never satisfied by stale alerts).
      await stopAgent();
      fs.writeFileSync(modeFile, "fail");
      agentProc = startAgent();
      await until(async () => {
        const d = (await devices()).find((x) => x.id === hostDev.id && x.availability === "available");
        const ep4 = d?.endpoints.find((e) => e.number === 4);
        return ep4?.capabilities.find((c) => c.id === healthCap.id)?.value === false;
      }, 240);
      await page.goto(base.split("/api/")[0] + "/#/");
      await page
        .locator(".attention li", { hasText: "Drive E2E host" })
        .filter({ hasText: "failed SMART" })
        .waitFor({ timeout: 20000 });

      // Phase 3: permission denied -> degrades to partial/permission with live info still populated.
      await stopAgent();
      fs.writeFileSync(modeFile, "perm");
      agentProc = startAgent();
      await until(async () => {
        const d = (await devices()).find((x) => x.id === hostDev.id && x.availability === "available");
        const ep4 = d?.endpoints.find((e) => e.number === 4);
        const info = ep4?.capabilities.find((c) => c.id === infoCap.id)?.value;
        return typeof info === "string" && info.includes('"permission"');
      }, 240);

      // Phase 4: stop agent -> host goes unavailable and previously live info + scan clear to null;
      // then restart gateway, reconnect, and confirm the same drive's 11 SeriesIds are unchanged.
      await stopAgent();
      await until(async () => {
        const d = (await devices()).find((x) => x.id === hostDev.id);
        const ep4 = d?.endpoints.find((e) => e.number === 4);
        return (
          d?.availability === "unavailable" &&
          ep4?.capabilities.find((c) => c.id === infoCap.id)?.value === null &&
          ep4?.capabilities.find((c) => c.id === "x.host.drive-scan")?.value === null
        );
      }, 120);
      await stop();
      await start();
      fs.writeFileSync(modeFile, "pass");
      agentProc = startAgent();
      await until(async () => {
        const d = (await devices()).find((x) => x.id === hostDev.id && x.availability === "available");
        const ep4 = d?.endpoints.find((e) => e.number === 4);
        return ep4?.capabilities.find((c) => c.id === healthCap.id)?.value === true;
      }, 240);
      const seriesAfter = queryDriveSeries(hostDev.id, `x.host.drive-${driveId}-%`);
      assert.equal(seriesAfter, seriesBefore, "drive SeriesIds must be unchanged after gateway restart");
      console.log("Drive health E2E (pass -> fail -> permission -> disconnect -> restart -> unchanged SeriesIds) passed");
    } finally {
      await stopAgent();
    }
  }

  // Phase 5: Connected drive removal and replacement history on a live host P1 session.
  {
    const repl = await connect(computer.id, computer.key, false, metrics);
    repl.socket.setTimeout(60000, () => repl.socket.destroy());
    try {
      const buildDev = await until(async () =>
        (await devices()).find((x) => x.name === "Build server" && x.availability === "available"),
      );
      const oldId = "111111111111";
      const newId = "222222222222";
      const oldTempCap = `x.host.drive-${oldId}-temperature`;
      const newTempCap = `x.host.drive-${newId}-temperature`;
      const windowFrom = Date.now() - 60_000;

      // Sweep 1: attach drive A while connected.
      repl.send(
        JSON.stringify({
          drive: {
            v: 1,
            g: 1,
            id: oldId,
            node: "sda",
            model: "Old Drive 2TB",
            sn: "AAAA",
            bus: "sata",
            kind: "ssd",
            state: "ok",
            src: "smartctl",
            age: 1,
            mounts: [],
            m: { pass: true, temp: 41 },
          },
        }),
      );
      assert.equal(await repl.read(), ".");
      repl.send(JSON.stringify({ drives: { v: 1, g: 1, n: 1, more: false, state: "ok" } }));
      assert.equal(await repl.read(), ".");

      // Verify drive A is live via API before polling its persisted history.
      await until(async () => {
        const d = (await devices()).find((x) => x.id === buildDev.id && x.availability === "available");
        const ep4 = d?.endpoints.find((e) => e.number === 4);
        return (
          typeof ep4?.capabilities.find((c) => c.id === `x.host.drive-${oldId}-info`)?.value === "string" &&
          ep4?.capabilities.find((c) => c.id === `x.host.drive-${oldId}-health`)?.value === true &&
          ep4?.capabilities.find((c) => c.id === oldTempCap)?.value === 41
        );
      }, 120);

      await until(async () => {
        const res = await api(
          `devices/${buildDev.id}/telemetry?capabilities=${encodeURIComponent(oldTempCap)}&from=${windowFrom}&to=${Date.now() + 5_000}&buckets=12`,
        );
        return res.series.some((s) => s.capability === oldTempCap && s.points.length > 0);
      }, 120);

      // Refresh host liveness and run Sweep 2 on the SAME live session: remove drive A and attach replacement drive B.
      repl.send(JSON.stringify(metrics));
      assert.equal(await repl.read(), ".");
      repl.send(
        JSON.stringify({
          drive: {
            v: 1,
            g: 2,
            id: newId,
            node: "sda",
            model: "New Drive 2TB",
            sn: "BBBB",
            bus: "sata",
            kind: "ssd",
            state: "ok",
            src: "smartctl",
            age: 1,
            mounts: [],
            m: { pass: true, temp: 37 },
          },
        }),
      );
      assert.equal(await repl.read(), ".");
      repl.send(JSON.stringify({ drives: { v: 1, g: 2, n: 1, more: false, state: "ok" } }));
      assert.equal(await repl.read(), ".");

      // Host stays connected; old drive's live values retire to null while replacement drive is live.
      await until(async () => {
        const d = (await devices()).find((x) => x.id === buildDev.id && x.availability === "available");
        const ep4 = d?.endpoints.find((e) => e.number === 4);
        return (
          ep4?.capabilities.find((c) => c.id === `x.host.drive-${oldId}-info`)?.value === null &&
          ep4?.capabilities.find((c) => c.id === `x.host.drive-${oldId}-health`)?.value === null &&
          ep4?.capabilities.find((c) => c.id === oldTempCap)?.value === null &&
          typeof ep4?.capabilities.find((c) => c.id === `x.host.drive-${newId}-info`)?.value === "string" &&
          ep4?.capabilities.find((c) => c.id === `x.host.drive-${newId}-health`)?.value === true &&
          ep4?.capabilities.find((c) => c.id === newTempCap)?.value === 37
        );
      }, 120);

      // Wait until replacement drive's temperature reading is also flushed to PostgreSQL.
      await until(async () => {
        const res = await api(
          `devices/${buildDev.id}/telemetry?capabilities=${encodeURIComponent(newTempCap)}&from=${windowFrom}&to=${Date.now() + 5_000}&buckets=12`,
        );
        return res.series.some((s) => s.capability === newTempCap && s.points.length > 0);
      }, 120);

      const oldSeriesRow = queryDriveSeries(buildDev.id, oldTempCap);
      const newSeriesRow = queryDriveSeries(buildDev.id, newTempCap);
      const oldSeriesId = oldSeriesRow.split("|")[1];
      const newSeriesId = newSeriesRow.split("|")[1];
      assert(oldSeriesId && newSeriesId && oldSeriesId !== newSeriesId, `expected distinct SeriesIds: ${oldSeriesRow} vs ${newSeriesRow}`);

      const windowTo = Date.now() + 5_000;
      const oldHistory = await api(
        `devices/${buildDev.id}/telemetry?capabilities=${encodeURIComponent(oldTempCap)}&from=${windowFrom}&to=${windowTo}&buckets=12`,
      );
      const newHistory = await api(
        `devices/${buildDev.id}/telemetry?capabilities=${encodeURIComponent(newTempCap)}&from=${windowFrom}&to=${windowTo}&buckets=12`,
      );
      assert(oldHistory.series[0]?.points.length > 0, "old drive history must be retained after connected removal");
      assert.equal(oldHistory.series[0].points[0].v, 41);
      assert(newHistory.series[0]?.points.length > 0, "replacement drive must record independent history");
      assert.equal(newHistory.series[0].points[0].v, 37);
      console.log("Connected drive removal and independent replacement history E2E passed");
    } finally {
      repl.socket.destroy();
    }
  }

  {
    // Penatia #13 E2E: real penatia-agent binary with mutable Mali fixture root -> P1 -> packaged guest -> Postgres -> browser.
    const agentBin = fs.existsSync("target/release/penatia-agent")
      ? "target/release/penatia-agent"
      : "target/debug/penatia-agent";
    assert(
      fs.existsSync(agentBin),
      "Build penatia-agent first: cargo build -p penatia -p penatia-agent",
    );
    const queryGpuSeries = (deviceId) => {
      const raw = execFileSync(
        psqlBin,
        [
          db,
          "-At",
          "-F",
          "=",
          "-c",
          `SELECT extension, id FROM app.capabilities WHERE device_id = ${deviceId} AND extension LIKE 'x.host.gpu-%' ORDER BY extension;`,
        ],
        { encoding: "utf8" },
      ).trim();
      return Object.fromEntries(
        raw
          .split("\n")
          .filter(Boolean)
          .map((line) => {
            const [ext, sid] = line.split("=");
            return [ext, Number(sid)];
          }),
      );
    };
    const adoptNewAgent = async (name, envOverrides) => {
      const beforeIds = new Set(
        (await api("provisioning")).discovered.map((c) => c.id),
      );
      const proc = spawn(agentBin, ["--gateway", "127.0.0.1:14636"], {
        env: { ...process.env, ...envOverrides },
        stdio: "ignore",
      });
      try {
        const cand = await until(async () => {
          assert.equal(proc.exitCode, null, `penatia-agent exited early for ${name}`);
          return (await api("provisioning")).discovered.find((c) => !beforeIds.has(c.id));
        });
        await page.goto(base.split("/api/")[0] + "/#/");
        const shortId = cand.id.slice(0, 8);
        await page.getByText(shortId, { exact: true }).waitFor({ timeout: 20000 });
        const form = page.locator("form.enrollment").filter({ hasText: shortId });
        await form.waitFor({ timeout: 20000 });
        await form.getByLabel("Device name").fill(name);
        const post = page.waitForResponse(
          (r) => r.url() === base + "provisioning" && r.request().method() === "POST",
          { timeout: 45000 },
        );
        await form.getByRole("button", { name: "Adopt", exact: true }).click();
        assert.equal((await post).status(), 200);
        return proc;
      } catch (err) {
        proc.kill();
        throw err;
      }
    };

    const gpuRoot = fs.mkdtempSync(path.join(os.tmpdir(), "penatia-gpu-e2e-"));
    const agentHome = fs.mkdtempSync(path.join(os.tmpdir(), "penatia-gpu-home-"));
    const maliSrc = "crates/penatia-agent/tests/fixtures/gpu/mali-rk3568";
    fs.cpSync(maliSrc, gpuRoot, { recursive: true });
    fs.writeFileSync(path.join(gpuRoot, "sys/class/devfreq/fde60000.gpu/load"), "38@600000000Hz\n");
    const gpuWindowStart = Date.now() - 5000;
    let agentProc;
    try {
      agentProc = await adoptNewAgent("Mali E2E", {
        HOME: agentHome,
        PENATIA_GPU_ROOT: gpuRoot,
      });
      const gpuDev = await until(async () =>
        (await devices()).find(
          (d) =>
            d.name === "Mali E2E" &&
            d.endpoints.some((e) => e.capabilities.some((c) => c.id.endsWith("-utilization") && c.value === 38)),
        ),
      );
      const utilCap = gpuDev.endpoints
        .flatMap((e) => e.capabilities)
        .find((c) => c.id.endsWith("-utilization"));
      assert(utilCap, "Mali utilization capability declared");

      // Verify PostgreSQL series IDs and actual persisted 38% telemetry points.
      const seriesIdsBefore = queryGpuSeries(gpuDev.id);
      assert.equal(Object.keys(seriesIdsBefore).length, 9, `expected gpu-scan + 8 GPU capabilities: ${JSON.stringify(seriesIdsBefore)}`);
      const fetchUtilHistory = async () => {
        const res = await api(
          `devices/${gpuDev.id}/telemetry?capabilities=${encodeURIComponent(utilCap.id)}&from=${gpuWindowStart}&to=${Date.now() + 60000}&buckets=60`,
        );
        return res.series.length === 1 ? res.series[0].points : [];
      };
      await until(async () => {
        const pts = await fetchUtilHistory();
        return pts.some((p) => Math.abs(p.v - 38) < 1) ? pts : null;
      });

      // Browser renders the Mali card and attached chart line (robust to constant flat 38% line).
      await page.goto(`${base.split("/api/")[0]}/#/devices/${gpuDev.id}`);
      await page.locator(".gpu-card").waitFor({ timeout: 15000 });
      await page.locator(".gpu-charts .chart").first().waitFor({ state: "visible", timeout: 15000 });
      await page.locator(".gpu-charts .line").first().waitFor({ state: "attached", timeout: 15000 });
      const initialPath = await page.locator(".gpu-charts .line").first().getAttribute("d");
      assert(initialPath && initialPath.startsWith("M"), `expected non-empty SVG line path, got ${initialPath}`);
      assert.match(await page.locator(".gpu-card").innerText(), /Mali-G52/);

      // Remove GPU from sysfs -> confirmed empty scan and card disappears in browser.
      const gpuNode = path.join(gpuRoot, "sys/class/devfreq/fde60000.gpu");
      const gpuBackup = path.join(gpuRoot, "mali-backup");
      fs.renameSync(gpuNode, gpuBackup);
      await until(async () => {
        const d = (await devices()).find((x) => x.id === gpuDev.id);
        const caps = d?.endpoints.flatMap((e) => e.capabilities) ?? [];
        const u = caps.find((c) => c.id === utilCap.id);
        const scan = caps.find((c) => c.id === "x.host.gpu-scan");
        return u && u.value === null && scan && scan.value === '{"v":1,"n":0,"more":0}';
      });
      await page.locator(".gpu-empty").getByText("No GPU detected.").waitFor({ timeout: 15000 });
      assert.equal(await page.locator(".gpu-card").count(), 0, "GPU card must disappear after removal");

      // Restore GPU -> allow > 60 s for the Linux inventory cache TTL; verify same PostgreSQL series IDs
      // AND true historical continuity (both earlier 38% points and new 52% points in the same series).
      fs.renameSync(gpuBackup, gpuNode);
      fs.writeFileSync(path.join(gpuNode, "load"), "52@600000000Hz\n");
      await until(async () => {
        const d = (await devices()).find((x) => x.id === gpuDev.id);
        const cap = d?.endpoints.flatMap((e) => e.capabilities).find((c) => c.id === utilCap.id);
        return cap && cap.value === 52;
      }, 650);
      await page.locator(".gpu-card").waitFor({ timeout: 15000 });
      assert.match(await page.locator(".gpu-card").innerText(), /Mali-G52/);
      assert.deepEqual(
        queryGpuSeries(gpuDev.id),
        seriesIdsBefore,
        "PostgreSQL series IDs must stay identical after GPU removal and restore",
      );
      await until(async () => {
        const pts = await fetchUtilHistory();
        return pts.some((p) => p.min <= 39) && pts.some((p) => p.max >= 51) ? pts : null;
      });

      // Gateway restart -> card returns with exact same PostgreSQL series IDs and retained 38% + 52% history.
      await stop();
      await start();
      await until(async () => {
        const d = (await devices()).find((x) => x.id === gpuDev.id);
        const cap = d?.endpoints.flatMap((e) => e.capabilities).find((c) => c.id === utilCap.id);
        return cap && cap.value === 52;
      });
      assert.deepEqual(
        queryGpuSeries(gpuDev.id),
        seriesIdsBefore,
        "PostgreSQL series IDs must stay identical across gateway restart",
      );
      const ptsAfterRestart = await fetchUtilHistory();
      assert(
        ptsAfterRestart.some((p) => p.min <= 39) && ptsAfterRestart.some((p) => p.max >= 51),
        `expected both 38% and 52% history preserved after gateway restart: ${JSON.stringify(ptsAfterRestart)}`,
      );
      await page.goto(`${base.split("/api/")[0]}/#/devices/${gpuDev.id}`);
      await page.locator(".gpu-card").waitFor({ timeout: 15000 });
      await page.locator(".gpu-charts .line").first().waitFor({ state: "attached", timeout: 15000 });
      assert.match(await page.locator(".gpu-card").innerText(), /Mali-G52/);

      // PENATIA_GPU=off agent declares x.host.gpu-scan as null and renders no Graphics section.
      agentProc.kill();
      const offHome = fs.mkdtempSync(path.join(os.tmpdir(), "penatia-gpu-off-"));
      try {
        agentProc = await adoptNewAgent("GPU Off Host", {
          HOME: offHome,
          PENATIA_GPU: "off",
        });
        const offDev = await until(async () =>
          (await devices()).find((d) => d.name === "GPU Off Host" && d.availability === "available"),
        );
        const offScan = offDev.endpoints
          .flatMap((e) => e.capabilities)
          .find((c) => c.id === "x.host.gpu-scan");
        assert(offScan, "x.host.gpu-scan capability must exist on endpoint 1");
        assert.equal(offScan.value, null, "PENATIA_GPU=off must leave x.host.gpu-scan null");
        await page.goto(`${base.split("/api/")[0]}/#/devices/${offDev.id}`);
        await page.locator(".summary-tile").first().waitFor({ timeout: 15000 });
        assert.equal(await page.locator(".gpu-section").count(), 0);
        console.log("GPU E2E (real agent, Mali remove/restore, series IDs, history continuity, restart, PENATIA_GPU=off): PASS");
      } finally {
        fs.rmSync(offHome, { recursive: true, force: true });
      }
    } finally {
      agentProc?.kill();
      fs.rmSync(gpuRoot, { recursive: true, force: true });
      fs.rmSync(agentHome, { recursive: true, force: true });
    }
  }

  assert.deepEqual(errors, []);
  console.log("Re-adopted with fresh identity and session key. Chrome captures in", dir);
}

test()
  .catch((e) => {
    console.error(e);
    process.exitCode = 1;
  })
  .finally(async () => {
    relay?.kill();
    udp.close();
    await browser?.close();
    await stop();
  });
