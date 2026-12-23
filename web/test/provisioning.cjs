// From repository root with a fresh disposable PostgreSQL cluster, Playwright,
// built web/dist, cargo build -p penatia and cargo xtask plugins. No LAN access.
const { chromium } = require("playwright");
const assert = require("node:assert/strict");
const { randomBytes, createHmac } = require("node:crypto");
const { spawn } = require("node:child_process");
const { once } = require("node:events");
const fs = require("node:fs");
const net = require("node:net");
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
    .replace("/usr/share/penatia/plugins", process.cwd() + "/target/plugins")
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

async function until(f) {
  for (let i = 0; i < 200; i++) {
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
  });
}

async function stop() {
  for (const socket of sockets) socket.destroy();
  if (gateway && gateway.exitCode === null && !gateway.signalCode) {
    const exited = once(gateway, "exit");
    gateway.kill();
    await exited;
  }
}

async function connect(id, key, revoked = false) {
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
  const report = {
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

async function enroll(page, name) {
  const id = random(),
    code = random();
  const body = "PD1 " + id + " daikin-remote sf32 1";
  const packet = body + " " + mac(code, body);
  const announce = () => udp.send(packet, 14638, host);
  announce();
  await until(async () => (await api("provisioning")).discovered.some((d) => d.id === id));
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
  await form.getByLabel("Device name").fill(name);
  const submit = async (value) => {
    await form.getByLabel("Setup code").fill(value);
    const response = page.waitForResponse(
      (r) => r.url() === base + "provisioning" && r.request().method() === "POST",
    );
    await form.getByRole("button", { name: "Approve" }).click();
    return (await response).status();
  };
  assert.equal(await submit("0".repeat(32)), 409);
  await form.getByText(/does not match/i).waitFor();
  assert.equal(await submit(code.toUpperCase().match(/..../g).join(" ")), 200);
  const listing = JSON.stringify(await api("provisioning"));
  assert(!listing.includes(code));
  const reply = once(udp, "message", { signal: AbortSignal.timeout(3000) });
  announce();
  const data = (await reply)[0].toString();
  const payload = data.slice(0, -65);
  assert.equal(data.slice(-65), " " + mac(code, payload));
  assert.equal(payload.slice(0, -33), "PG1 " + id + " daikin-remote sf32 1 127.0.0.1 14636");
  const salt = payload.slice(-32);
  const key = mac(Buffer.from(mac(salt, code), "hex"), payload + "\x01");
  assert(!listing.includes(key));
  console.log("Discovery, wrong code rejection, dashboard approval and verified delivery:", name);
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
  assert.deepEqual(await api("provisioning"), { discovered: [], paired: [] });
  await stop();
  console.log("Fresh install starts with no legacy key or placeholder device");
  await start();
  await connect("legacy", legacy);
  await until(async () => (await devices()).some((d) => d.id === 1 && d.availability === "available"));
  browser = await chromium.launch({ channel: "chrome", headless: true });
  const page = await browser.newPage();
  page.setDefaultTimeout(12000);
  const errors = [];
  page.on("pageerror", (e) => errors.push(e.message));
  await page.goto(base.split("/api/")[0]);
  await page.locator("#token").fill(token);
  await page.getByRole("button", { name: "Connect to gateway" }).click();
  await page.getByText("Discovered devices").waitFor();
  const first = await enroll(page, "Study");
  await stop();
  await start();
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
  remote.send(
    "done " + command.split(" ")[1] + " 12 " + JSON.stringify({ ...remote.report, temp: 25.5, sends: 13 }),
  );
  assert.equal(await remote.read(), ".");
  assert.equal((await result).status, "succeeded");
  console.log("Legacy device 1, restored pairing, telemetry, command and acknowledgement:", command);
  await page.reload();
  await page.locator("nav a").filter({ hasText: "Study" }).click();
  await page.getByRole("button", { name: "Remove device" }).click();
  await page.screenshot({ path: dir + "/remove.png", fullPage: true });
  await page.getByRole("button", { name: "Confirm removal" }).click();
  assert.equal(await remote.read(), "leave");
  await until(async () => !(await devices()).some((d) => d.id === device.id));
  await stop();
  await start();
  await connect(first.id, first.key, true);
  assert(!(await devices()).some((d) => d.id === device.id));
  console.log("Signed leave, persistent removal and old credential rejected");
  const next = await enroll(page, "Study again");
  assert.notEqual(next.key, first.key);
  await connect(next.id, next.key);
  const added = await until(async () =>
    (await devices()).find((d) => d.name === "Study again" && d.availability === "available"),
  );
  assert.notEqual(added.id, device.id);
  assert((await devices()).some((d) => d.id === 1));
  // Remove offline after detaching the station. Even the environment key
  // must not resurrect the original slot after a restart.
  await api("provisioning/legacy", "DELETE");
  await stop();
  await start();
  await connect("legacy", legacy, true);
  assert(!(await devices()).some((d) => d.id === 1));
  await connect(next.id, next.key);
  console.log("Legacy revocation survives the environment key, new remote unaffected");
  assert.deepEqual(errors, []);
  console.log("Re-paired with fresh identity and session key. Chrome captures in", dir);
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
