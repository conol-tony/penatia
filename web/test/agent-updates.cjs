// End-to-end real-process + Playwright acceptance harness for penatia#11.
// Prerequisites: disposable local PostgreSQL 17 (PENATIA_TEST_DATABASE_URL),
// built web/dist, `cargo build --locked -p penatia`, `cargo xtask plugins`,
// `cargo xtask agent-fixtures`, and Playwright + Chrome.
const { chromium } = require("playwright");
const assert = require("node:assert/strict");
const { createHash, randomBytes } = require("node:crypto");
const { spawn, execFileSync } = require("node:child_process");
const { once } = require("node:events");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { setTimeout: sleep } = require("node:timers/promises");

const db = process.env.PENATIA_TEST_DATABASE_URL;
assert(
  db && ["127.0.0.1", "localhost"].includes(new URL(db).hostname),
  "Set PENATIA_TEST_DATABASE_URL to a disposable local PostgreSQL database",
);

const fixturesDir = path.resolve(process.env.PENATIA_AGENT_FIXTURES || "target/agent-fixtures");
const manifestPath = path.join(fixturesDir, "manifest.json");
assert(fs.existsSync(manifestPath), `Run \`cargo xtask agent-fixtures\` first (missing ${manifestPath})`);
const fixtureMeta = JSON.parse(fs.readFileSync(manifestPath, "utf8"));
const targetTag = `${fixtureMeta.os}-${fixtureMeta.arch}`;
const fixtureBin = (ver) => path.join(fixturesDir, `penatia-agent-${ver}-${targetTag}`);
const fixtureSidecar = (ver) => `${fixtureBin(ver)}.release`;

const host = "127.0.0.1";
const httpPort = 18094;
const tcpPort = 14646;
const udpPort = 14647;
const origin = `http://${host}:${httpPort}`;
const base = `${origin}/api/v1/`;

const randHex = () => randomBytes(16).toString("hex");
const adminToken = randHex() + randHex();
const viewerToken = randHex() + randHex();
const legacyKey = randHex() + randHex();
const appPass = randHex();
const telPass = randHex();

// Install directory must live outside Cargo `target/` so the agent treats it as a real install.
const runDir = fs.mkdtempSync(path.join(os.tmpdir(), "penatia-au-e2e-"));
const homeDir = path.join(runDir, "home");
const binDir = path.join(homeDir, ".local", "bin");
const cfgDir = path.join(homeDir, ".config", "penatia-agent");
fs.mkdirSync(binDir, { recursive: true, mode: 0o700 });
fs.mkdirSync(cfgDir, { recursive: true, mode: 0o700 });
const installedBin = path.join(binDir, "penatia-agent");
const prevBin = path.join(binDir, "penatia-agent.prev");

const sha256File = (p) => createHash("sha256").update(fs.readFileSync(p)).digest("hex");

fs.copyFileSync(fixtureBin("9.0.0"), installedBin);
fs.chmodSync(installedBin, 0o700);
const sha900 = sha256File(installedBin);
const sha910 = sha256File(fixtureBin("9.1.0"));
const sha940 = sha256File(fixtureBin("9.4.0"));

const gatewayConfig = path.join(runDir, "gateway.toml");
fs.writeFileSync(
  gatewayConfig,
  `agent_release_keys = ["${fixtureMeta.public_key}"]

[[principal]]
name = "owner"
kind = "user"
token_env = "PENATIA_OWNER_TOKEN"
grant = "admin"

[[principal]]
name = "viewer"
kind = "user"
token_env = "PENATIA_VIEWER_TOKEN"
grant = "view"

[[plugin]]
manifest = "${path.resolve("target/plugins/daikin-remote/plugin.toml")}"
allow_unsigned = true
auto_adopt = true
serial = ["session://device"]

[plugin.session]
bind = "${host}:${tcpPort}"
key_env = "PENATIA_DAIKIN_KEY"
discovery = "${host}:${udpPort}"
host_env = "PENATIA_DEVICE_BIND"

[plugin.settings]
port = "session://device"
board = "sf32"

[[plugin]]
manifest = "${path.resolve("target/plugins/host/plugin.toml")}"
allow_unsigned = true
auto_adopt = true
enrollment_only = true
serial = ["session://device"]

[plugin.settings]
port = "session://device"
`,
);

let gateway = null;
let browser = null;
let supervisorActive = false;
let agentChild = null;
let agentRestarts = 0;

async function api(rel, { method = "GET", body, token = adminToken, headers = {} } = {}) {
  const res = await fetch(base + rel, {
    method,
    headers: {
      Authorization: "Bearer " + token,
      ...(body !== undefined ? { "Content-Type": "application/json" } : {}),
      ...headers,
    },
    body: body !== undefined ? JSON.stringify(body) : undefined,
    signal: AbortSignal.timeout(60_000),
  });
  const text = await res.text();
  let json = null;
  try {
    json = text ? JSON.parse(text) : null;
  } catch {}
  return { status: res.status, ok: res.ok, json, text };
}

async function until(label, fn, timeoutMs = 60_000, stepMs = 250) {
  const end = Date.now() + timeoutMs;
  let last;
  while (Date.now() < end) {
    last = await fn();
    if (last) return last;
    await sleep(stepMs);
  }
  throw new Error(`Timed out waiting for: ${label}`);
}

async function startGateway() {
  gateway = spawn(
    path.resolve("target/debug/penatia"),
    ["serve", "--listen", `${host}:${httpPort}`, "--config", gatewayConfig, "--web-dir", path.resolve("web/dist")],
    {
      stdio: "inherit",
      env: {
        PATH: process.env.PATH,
        PENATIA_DATABASE_URL: db,
        PENATIA_DEVICE_BIND: host,
        PENATIA_OWNER_TOKEN: adminToken,
        PENATIA_VIEWER_TOKEN: viewerToken,
        PENATIA_DAIKIN_KEY: legacyKey,
        PENATIA_APP_DB_PASSWORD: appPass,
        PENATIA_TELEMETRY_DB_PASSWORD: telPass,
      },
    },
  );
  await until(
    "gateway HTTP ready",
    async () => {
      assert.equal(gateway.exitCode, null, "gateway exited prematurely");
      const r = await api("provisioning").catch(() => null);
      return r && r.ok;
    },
    180_000,
    250,
  );
}

async function stopGateway() {
  if (gateway && gateway.exitCode === null && !gateway.signalCode) {
    const exited = once(gateway, "exit");
    gateway.kill("SIGTERM");
    await exited;
  }
  gateway = null;
}

function startSupervisor() {
  supervisorActive = true;
  const launch = () => {
    if (!supervisorActive) return;
    agentChild = spawn(installedBin, [], {
      stdio: "inherit",
      env: {
        PATH: process.env.PATH,
        HOME: homeDir,
        PENATIA_GATEWAY: `${host}:${tcpPort}`,
      },
    });
    agentChild.once("exit", () => {
      agentChild = null;
      if (supervisorActive) {
        agentRestarts++;
        setTimeout(launch, 300);
      }
    });
  };
  launch();
}

async function stopSupervisor() {
  supervisorActive = false;
  if (agentChild && agentChild.exitCode === null && !agentChild.signalCode) {
    const exited = once(agentChild, "exit");
    agentChild.kill("SIGTERM");
    await Promise.race([exited, sleep(3000)]);
    if (agentChild && agentChild.exitCode === null) {
      agentChild.kill("SIGKILL");
      await exited;
    }
  }
  agentChild = null;
}

async function uploadViaBrowser(page, ver) {
  await page.locator('input[aria-label="Release binary"]').setInputFiles(fixtureBin(ver));
  await page.locator('input[aria-label="Signed sidecar"]').setInputFiles(fixtureSidecar(ver));
  await page.getByText(`sha256:`).waitFor();
  const resp = page.waitForResponse(
    (r) => r.url() === base + "agent-releases" && r.request().method() === "POST",
    { timeout: 60_000 },
  );
  await page.getByRole("button", { name: "Upload as draft" }).click();
  assert.equal((await resp).status(), 201);
  await page.getByText(`Uploaded ${ver} (${targetTag}) as draft.`).waitFor();
}

async function run() {
  await startGateway();
  const prov0 = await api("provisioning");
  assert.equal(prov0.status, 200);
  assert.equal(prov0.json.agent_updates, true);

  // Start supervised agent 9.0.0 and adopt via provisioning API.
  startSupervisor();
  const candidate = await until("agent TCP claim discovered", async () => {
    const r = await api("provisioning");
    return r.ok && r.json.discovered.find((d) => d.kind === "host");
  });
  const adoptRes = await api("provisioning", {
    method: "POST",
    body: { id: candidate.id, kind: "host", name: "Canary Host" },
  });
  assert.equal(adoptRes.status, 200);
  const enrollment = candidate.id;

  const device = await until("host device reports 9.0.0", async () => {
    const r = await api("devices");
    if (!r.ok) return null;
    const d = r.json.devices.find((x) => x.plugin === `dev.conol.host@${enrollment}`);
    if (!d || d.availability !== "available") return null;
    const verCap = d.endpoints.flatMap((e) => e.capabilities).find((c) => c.id === "x.host.agent-version");
    return verCap && verCap.value === "9.0.0" ? d : null;
  });
  const baselineDeviceId = device.id;
  console.log(`Adopted host device #${baselineDeviceId} (${enrollment.slice(0, 8)}) running 9.0.0`);

  // Open browser as admin (prefer system Chrome channel to match CI, fallback to Playwright Chromium).
  try {
    browser = await chromium.launch({ channel: "chrome", headless: true });
  } catch {
    browser = await chromium.launch({ headless: true });
  }
  const page = await browser.newPage();
  page.setDefaultTimeout(15_000);
  const consoleErrors = [];
  page.on("pageerror", (e) => consoleErrors.push(e.message));

  await page.goto(origin);
  await page.locator("#token").fill(adminToken);
  await page.getByRole("button", { name: "Connect to gateway" }).click();
  await page.locator('nav a[href="#/updates"]').waitFor();
  await page.locator('nav a[href="#/updates"]').click();
  await page.getByRole("heading", { name: "Agent updates" }).waitFor();

  // Check narrow mobile viewport layout has no horizontal overflow.
  await page.setViewportSize({ width: 390, height: 844 });
  const narrowOverflow = await page.evaluate(
    () => document.documentElement.scrollWidth > window.innerWidth + 1,
  );
  assert.equal(narrowOverflow, false, "mobile layout overflowed horizontally");
  await page.setViewportSize({ width: 1280, height: 900 });

  // 1. Upload 9.1.0 via browser as draft -> verify no offer on draft.
  await uploadViaBrowser(page, "9.1.0");
  await sleep(3000);
  let fleet = (await api("agent-updates")).json.computers;
  let hostRow = fleet.find((c) => c.enrollment === enrollment);
  assert.equal(hostRow.version, "9.0.0");
  assert.equal(hostRow.offered_version, null);

  // Promote 9.1.0 to canary -> still no offer while host policy is auto.
  const row910 = page.locator("tr", { hasText: targetTag }).first();
  await row910.getByRole("button", { name: "Promote to canary" }).click();
  await row910.getByRole("button", { name: "Confirm" }).click();
  await sleep(3000);
  hostRow = (await api("agent-updates")).json.computers.find((c) => c.enrollment === enrollment);
  assert.equal(hostRow.offered_version, null);

  // Switch host to canary -> observe upgrade to 9.1.0, preserved device ID, and .prev == 9.0.0!
  await page
    .locator(`tr[data-enrollment="${enrollment}"] select`)
    .selectOption("canary");

  // Interrupt once mid-upgrade with a gateway restart to exercise reconnect/resume!
  await sleep(2500);
  await stopGateway();
  await startGateway();

  await until(
    "host upgrades to 9.1.0 and confirms applied",
    async () => {
      const r = await api("agent-updates");
      if (!r.ok) return false;
      const c = r.json.computers.find((x) => x.enrollment === enrollment);
      return c && c.version === "9.1.0" && c.state === "applied";
    },
    120_000,
    500,
  );
  assert.equal(sha256File(installedBin), sha910);
  assert.equal(sha256File(prevBin), sha900);
  const devicesAfter910 = (await api("devices")).json.devices;
  const devAfter910 = devicesAfter910.find((x) => x.id === baselineDeviceId);
  assert(devAfter910 && devAfter910.availability === "available");
  const caps910 = devAfter910.endpoints.flatMap((e) => e.capabilities);
  assert.equal(caps910.find((c) => c.id === "x.host.agent-version").value, "9.1.0");
  assert.equal(caps910.find((c) => c.id === "x.host.agent-update").value, "applied");
  console.log("Upgraded 9.0.0 -> 9.1.0 across gateway restart with verified .prev and stable device ID");

  // Promote 9.1.0 to active.
  await page.reload();
  await page.getByRole("heading", { name: "Agent updates" }).waitFor();
  const rels = (await api("agent-releases")).json.releases;
  const rel910 = rels.find((r) => r.version === "9.1.0");
  await api(`agent-releases/${rel910.id}`, {
    method: "PATCH",
    body: { expected_state: "canary", state: "active" },
  });

  // 2. Upload & activate crashing 9.2.0 -> supervisor restarts -> auto rollback to 9.1.0!
  await uploadViaBrowser(page, "9.2.0");
  const rel920 = (await api("agent-releases")).json.releases.find((r) => r.version === "9.2.0");
  await api(`agent-releases/${rel920.id}`, {
    method: "PATCH",
    body: { expected_state: "draft", state: "active" },
  });

  const restartsBefore = agentRestarts;
  await until(
    "crashing 9.2.0 automatically rolls back to 9.1.0",
    async () => {
      const r = await api("agent-updates");
      if (!r.ok) return false;
      const c = r.json.computers.find((x) => x.enrollment === enrollment);
      return c && c.version === "9.1.0" && c.state === "rolled-back" && c.code === "probation";
    },
    120_000,
    500,
  );
  assert(agentRestarts > restartsBefore, "expected supervisor to restart crashed 9.2.0");
  assert.equal(sha256File(installedBin), sha910, "live binary must be exact 9.1.0 after rollback");
  // Withdraw 9.2.0.
  await api(`agent-releases/${rel920.id}`, {
    method: "PATCH",
    body: { expected_state: "active", state: "withdrawn" },
  });
  console.log("Verified automatic probation rollback from crashing 9.2.0 -> 9.1.0");

  // 3. Hold policy + tampered DB artifact 9.3.0 -> digest failure, live binary unchanged!
  await api(`agent-updates/${enrollment}`, {
    method: "PUT",
    body: { expected_policy: "canary", policy: "hold" },
  });
  await uploadViaBrowser(page, "9.3.0");
  const rel930 = (await api("agent-releases")).json.releases.find((r) => r.version === "9.3.0");
  await api(`agent-releases/${rel930.id}`, {
    method: "PATCH",
    body: { expected_state: "draft", state: "active" },
  });
  // Flip one byte inside the stored artifact in the disposable DB without changing its size.
  execFileSync(
    "psql",
    [
      db,
      "-v",
      "ON_ERROR_STOP=1",
      "-c",
      `UPDATE app.agent_release_artifacts SET bytes = set_byte(bytes, 100, (get_byte(bytes, 100) # 255)) WHERE release_id = ${rel930.id};`,
    ],
    { stdio: "inherit" },
  );
  // Release hold -> auto; agent downloads 9.3.0 and rejects checksum mismatch!
  await api(`agent-updates/${enrollment}`, {
    method: "PUT",
    body: { expected_policy: "hold", policy: "auto" },
  });
  await until(
    "tampered 9.3.0 rejected with digest failure",
    async () => {
      const r = await api("agent-updates");
      if (!r.ok) return false;
      const c = r.json.computers.find((x) => x.enrollment === enrollment);
      return c && c.version === "9.1.0" && c.state === "failed" && c.code === "digest";
    },
    90_000,
    500,
  );
  assert.equal(sha256File(installedBin), sha910);
  await api(`agent-releases/${rel930.id}`, {
    method: "PATCH",
    body: { expected_state: "active", state: "withdrawn" },
  });
  console.log("Verified DB-tampered 9.3.0 rejected with digest mismatch and unchanged live binary");

  // 4. Clean 9.4.0 upgrade, then stop supervisor and verify offline `--rollback` back to 9.1.0!
  await uploadViaBrowser(page, "9.4.0");
  const rel940 = (await api("agent-releases")).json.releases.find((r) => r.version === "9.4.0");
  await api(`agent-releases/${rel940.id}`, {
    method: "PATCH",
    body: { expected_state: "draft", state: "active" },
  });
  await until(
    "clean 9.4.0 applied",
    async () => {
      const r = await api("agent-updates");
      if (!r.ok) return false;
      const c = r.json.computers.find((x) => x.enrollment === enrollment);
      return c && c.version === "9.4.0" && c.state === "applied";
    },
    120_000,
    500,
  );
  assert.equal(sha256File(installedBin), sha940);

  await stopSupervisor();
  execFileSync(installedBin, ["--rollback"], {
    env: { PATH: process.env.PATH, HOME: homeDir },
    stdio: "inherit",
  });
  assert.equal(sha256File(installedBin), sha910, "offline --rollback must restore exact 9.1.0 bytes");
  console.log("Verified clean 9.4.0 upgrade and offline --rollback to 9.1.0");

  // 5. Viewer sees device data, no Updates link, and direct #/updates visit is denied cleanly.
  const viewerCtx = await browser.newContext();
  const viewerPage = await viewerCtx.newPage();
  viewerPage.on("pageerror", (e) => consoleErrors.push(e.message));
  await viewerPage.goto(origin);
  await viewerPage.locator("#token").fill(viewerToken);
  await viewerPage.getByRole("button", { name: "Connect to gateway" }).click();
  await viewerPage.getByText("Canary Host").first().waitFor();
  assert.equal(await viewerPage.locator('nav a[href="#/updates"]').count(), 0);
  await viewerPage.goto(`${origin}/#/updates`);
  await viewerPage.getByText("Agent updates unavailable").waitFor();
  await viewerCtx.close();

  assert.deepEqual(consoleErrors, [], `unexpected browser errors: ${consoleErrors.join("; ")}`);
  console.log("agent-updates.cjs: ALL end-to-end assertions passed!");
}

run()
  .catch((err) => {
    console.error(err);
    process.exitCode = 1;
  })
  .finally(async () => {
    await stopSupervisor();
    await browser?.close();
    await stopGateway();
    fs.rmSync(runDir, { recursive: true, force: true });
  });
