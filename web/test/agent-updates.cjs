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
const sha920 = sha256File(fixtureBin("9.2.0"));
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
  const binInput = page.locator('input[aria-label="Release binary"]');
  const sidecarInput = page.locator('input[aria-label="Signed sidecar"]');
  await binInput.setInputFiles(fixtureBin(ver));
  await sidecarInput.setInputFiles(fixtureSidecar(ver));
  await page.getByText(`sha256:`).waitFor();
  const resp = page.waitForResponse(
    (r) => r.url() === base + "agent-releases" && r.request().method() === "POST",
    { timeout: 60_000 },
  );
  await page.getByRole("button", { name: "Upload as draft" }).click();
  assert.equal((await resp).status(), 201);
  await page.getByText(`Uploaded ${ver} (${targetTag}) as draft.`).waitFor();
  // Assert NO simultaneous failure error appears (B2/B11 regression guard) and inputs were reset!
  const uploadForm = page.locator(".updates-upload-form");
  assert.equal(
    await uploadForm.locator(".alert-text").count(),
    0,
    `unexpected upload error shown after successful 201 upload of ${ver}`,
  );
  const remainingFiles = await uploadForm.evaluate((el) =>
    Array.from(el.querySelectorAll('input[type="file"]')).map((i) => i.files.length),
  );
  assert.deepEqual(remainingFiles, [0, 0], `file inputs were not cleared after uploading ${ver}`);
}

async function waitForNextCheck(enrollment, afterTs) {
  return until(
    `next au1 check after ${afterTs}`,
    async () => {
      const r = await api("agent-updates");
      if (!r.ok) return null;
      const c = r.json.computers.find((x) => x.enrollment === enrollment);
      if (!c || !c.last_check_at) return null;
      return c.last_check_at > afterTs ? c : null;
    },
    30_000,
    250,
  );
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

  // Assign host to a site & room BEFORE updates and capture baseline telemetry window
  // so we can verify placement and telemetry series continuity across 9.0.0 -> 9.1.0 (R3-4)!
  const telemetryStartMs = Date.now() - 10_000;
  const siteRes = await api("locations", {
    method: "POST",
    body: { op: "create_site", revision: 0, name: "Lab" },
  });
  assert.equal(siteRes.status, 201);
  const roomRes = await api("locations", {
    method: "POST",
    body: { op: "create_room", revision: siteRes.json.revision, site_id: siteRes.json.id, name: "Rack" },
  });
  assert.equal(roomRes.status, 201);
  const placeRes = await api("locations", {
    method: "POST",
    body: {
      op: "place",
      revision: roomRes.json.revision,
      device_id: baselineDeviceId,
      site_id: siteRes.json.id,
      room_id: roomRes.json.id,
    },
  });
  assert.equal(placeRes.status, 200);
  // Wait for at least one persisted 9.0.0 telemetry point before upgrading.
  await until(
    "baseline 9.0.0 CPU telemetry persisted",
    async () => {
      const r = await api(
        `devices/${baselineDeviceId}/telemetry?capabilities=x.host.cpu-percent&from=${telemetryStartMs}&to=${Date.now() + 2000}&buckets=24`,
      );
      return r.ok && r.json.series?.[0]?.points?.length > 0;
    },
    20_000,
    500,
  );
  const preUpgradeTs = Date.now();

  // Open browser as admin (prefer system Chrome channel to match CI, fallback to Playwright Chromium).
  try {
    browser = await chromium.launch({ channel: "chrome", headless: true });
  } catch {
    browser = await chromium.launch({ headless: true });
  }
  const page = await browser.newPage();
  page.setDefaultTimeout(15_000);
  let gatewayRestarting = false;
  let expectingConflict = false;
  const consoleErrors = [];
  page.on("pageerror", (e) => consoleErrors.push(`pageerror: ${e.message}`));
  page.on("console", (msg) => {
    const text = msg.text();
    if (text.includes(adminToken) || text.includes(viewerToken)) {
      consoleErrors.push("secret token leaked to browser console");
    }
    if (msg.type() === "error") {
      if (gatewayRestarting && text.includes("ERR_CONNECTION_REFUSED")) {
        return;
      }
      if (expectingConflict && text.includes("status of 409")) {
        return;
      }
      // The shell asks once per page whether there is a module; a gateway without one answers its ordinary 404.
      if (msg.location().url === `${origin}/api/v1/modules` && text.includes("status of 404")) {
        return;
      }
      consoleErrors.push(`console.error: ${text}`);
    }
  });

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

  // Verify all 7 x.host.agent-* capabilities on endpoint 1 before updates.
  const ep1Caps0 = device.endpoints.find((e) => e.number === 1).capabilities;
  for (const capId of [
    "x.host.agent-version",
    "x.host.agent-platform",
    "x.host.agent-build",
    "x.host.agent-update-mode",
    "x.host.agent-update",
    "x.host.agent-update-version",
    "x.host.agent-update-code",
  ]) {
    assert(ep1Caps0.some((c) => c.id === capId), `missing capability ${capId} on endpoint 1`);
  }
  const initialPid = agentChild.pid;

  // 1. Upload 9.1.0 via browser as draft while concurrently changing host policy
  //    (Fable R2-3 regression guard: changing policy during upload MUST NOT cancel upload!).
  {
    const uploadForm = page.locator(".updates-upload-form");
    await uploadForm.locator('input[type="file"]').nth(0).setInputFiles(fixtureBin("9.1.0"));
    await uploadForm.locator('input[type="file"]').nth(1).setInputFiles(fixtureSidecar("9.1.0"));
    await page.getByText("9.1.0").first().waitFor();

    // Briefly delay the POST /api/v1/agent-releases request so policy PUT overlaps in flight!
    await page.route("**/api/v1/agent-releases", async (route) => {
      if (route.request().method() === "POST") {
        await sleep(400);
      }
      await route.continue();
    });
    const uploadRespP = page.waitForResponse(
      (r) => r.url().endsWith("/api/v1/agent-releases") && r.request().method() === "POST",
    );
    await uploadForm.getByRole("button", { name: "Upload as draft" }).click();
    // Immediately change host policy auto -> hold -> auto while upload is in flight!
    const polHoldP = page.waitForResponse(
      (r) => r.url().includes(`/api/v1/agent-updates/${enrollment}`) && r.request().method() === "PUT",
    );
    await page.locator(`tr[data-enrollment="${enrollment}"] select`).selectOption("hold");
    assert.equal((await polHoldP).status(), 200);
    const uploadResp = await uploadRespP;
    assert.equal(uploadResp.status(), 201, "concurrent policy change MUST NOT cancel in-flight upload");
    await page.unroute("**/api/v1/agent-releases");
    await page.getByText(`Uploaded 9.1.0 (${targetTag}) as draft.`).waitFor();
    assert.equal(
      await uploadForm.locator(".alert-text").count(),
      0,
      "unexpected upload error shown after concurrent policy change + 201 upload",
    );
    const remainingFiles = await uploadForm.evaluate((el) =>
      Array.from(el.querySelectorAll('input[type="file"]')).map((i) => i.files.length),
    );
    assert.deepEqual(remainingFiles, [0, 0], "file inputs must reset after upload");
    // Restore policy back to auto before testing draft/canary checks.
    const polAutoP = page.waitForResponse(
      (r) => r.url().includes(`/api/v1/agent-updates/${enrollment}`) && r.request().method() === "PUT",
    );
    await page.locator(`tr[data-enrollment="${enrollment}"] select`).selectOption("auto");
    assert.equal((await polAutoP).status(), 200);
  }
  const checkBeforeDraft = (await api("agent-updates")).json.computers.find((c) => c.enrollment === enrollment)
    ?.last_check_at ?? 0;
  let hostRow = await waitForNextCheck(enrollment, checkBeforeDraft);
  assert.equal(hostRow.version, "9.0.0");
  assert.equal(hostRow.offered_version, null);
  assert.equal(agentChild.pid, initialPid, "agent PID must not change on draft release");

  // Exercise keyboard focus + Escape on confirmation alertdialog before promoting to canary.
  const row910 = page.locator("tr", { hasText: targetTag }).first();
  await row910.getByRole("button", { name: "Promote to canary" }).click();
  const dialog = row910.locator('[role="alertdialog"]');
  await dialog.waitFor();
  assert.equal(
    await dialog.evaluate((el) => el.contains(document.activeElement)),
    true,
    "focus must move inside alertdialog on open",
  );
  await page.keyboard.press("Escape");
  assert.equal(await dialog.count(), 0, "Escape must dismiss alertdialog");

  // Promote 9.1.0 to canary -> wait for a real subsequent check and verify auto host is NOT offered it.
  await row910.getByRole("button", { name: "Promote to canary" }).click();
  const promoteCanaryResp = page.waitForResponse(
    (r) => r.url().includes("/api/v1/agent-releases/") && r.request().method() === "PATCH",
  );
  await row910.getByRole("button", { name: "Confirm" }).click();
  assert.equal((await promoteCanaryResp).status(), 200);
  const checkBeforeCanary = (await api("agent-updates")).json.computers.find((c) => c.enrollment === enrollment)
    ?.last_check_at ?? 0;
  hostRow = await waitForNextCheck(enrollment, checkBeforeCanary);
  assert.equal(hostRow.offered_version, null);
  assert.equal(agentChild.pid, initialPid);

  // Switch host to canary -> wait for a REAL partial file on disk (0 < size < total),
  // THEN restart gateway to prove genuine nonzero-offset reconnect/resume!
  const swapStartTs = Date.now();
  const policyResp = page.waitForResponse(
    (r) => r.url().includes(`/api/v1/agent-updates/${enrollment}`) && r.request().method() === "PUT",
  );
  await page.locator(`tr[data-enrollment="${enrollment}"] select`).selectOption("canary");
  assert.equal((await policyResp).status(), 200);

  const partial910 = path.join(binDir, ".penatia-agent-update", `stage-${sha910}.part`);
  const total910 = fs.statSync(fixtureBin("9.1.0")).size;
  const partialBeforeRestart = await until(
    "partial file on disk with 0 < size < total before gateway restart",
    async () => {
      if (!fs.existsSync(partial910)) return 0;
      const sz = fs.statSync(partial910).size;
      return sz > 0 && sz < total910 ? sz : 0;
    },
    30_000,
    50,
  );
  const partialInoBefore = fs.statSync(partial910).ino;
  assert(
    partialBeforeRestart > 0 && partialBeforeRestart < total910,
    `expected partial between 1 and ${total910 - 1}, got ${partialBeforeRestart}`,
  );
  console.log(
    `Caught live partial on disk (${partialBeforeRestart}/${total910} bytes, ino=${partialInoBefore}); restarting gateway to verify resume`,
  );
  gatewayRestarting = true;
  await stopGateway();
  // Confirm partial file survived gateway stop intact before starting gateway again!
  assert(fs.existsSync(partial910), "partial file must survive gateway stop");
  const partialDuringStop = fs.statSync(partial910);
  assert.equal(partialDuringStop.ino, partialInoBefore, "partial inode must stay unchanged across stop");
  assert(
    partialDuringStop.size >= partialBeforeRestart && partialDuringStop.size < total910,
    `partial size must stay monotonic and incomplete across stop (${partialDuringStop.size}/${total910})`,
  );
  await startGateway();
  gatewayRestarting = false;

  // Observe AND ASSERT monotonic same-inode nonzero resume after restart (R3-4)!
  let observedResume = false;
  await until(
    "host upgrades to 9.1.0 and confirms applied",
    async () => {
      if (fs.existsSync(partial910)) {
        const st = fs.statSync(partial910);
        assert(
          st.size >= partialBeforeRestart,
          `partial truncated after restart: ${st.size} < ${partialBeforeRestart}`,
        );
        if (st.ino === partialInoBefore && st.size > partialDuringStop.size) {
          observedResume = true;
        }
      }
      const r = await api("agent-updates");
      if (!r.ok) return false;
      const c = r.json.computers.find((x) => x.enrollment === enrollment);
      return c && c.version === "9.1.0" && c.state === "applied";
    },
    120_000,
    40,
  );
  assert.equal(
    observedResume,
    true,
    "MUST observe same-inode nonzero partial growth after gateway restart (R3-4)",
  );
  const postUpgradeTs = Date.now();
  assert.equal(agentChild.pid, initialPid, "in-place exec upgrade must keep supervised PID");
  assert.equal(agentRestarts, 0, "clean upgrade must not crash/restart supervisor");
  assert.equal(sha256File(installedBin), sha910);
  assert.equal(sha256File(prevBin), sha900);
  const devicesAfter910 = (await api("devices")).json.devices;
  const devAfter910 = devicesAfter910.find((x) => x.id === baselineDeviceId);
  assert(devAfter910 && devAfter910.availability === "available");
  // Verify ALL 7 x.host.agent-* capability values after 9.1.0 upgrade (R3-4)!
  const caps910 = devAfter910.endpoints.flatMap((e) => e.capabilities);
  assert.equal(caps910.find((c) => c.id === "x.host.agent-version").value, "9.1.0");
  assert.equal(caps910.find((c) => c.id === "x.host.agent-platform").value, targetTag);
  assert.equal(caps910.find((c) => c.id === "x.host.agent-build").value, "f00000000910");
  assert.equal(caps910.find((c) => c.id === "x.host.agent-update-mode").value, "auto");
  assert.equal(caps910.find((c) => c.id === "x.host.agent-update").value, "applied");
  assert.equal(caps910.find((c) => c.id === "x.host.agent-update-version").value, "9.1.0");
  assert.equal(caps910.find((c) => c.id === "x.host.agent-update-code").value, null);

  // Verify placement (site + room) was preserved across upgrade (R3-4)!
  const locAfter910 = await api("locations");
  assert.equal(locAfter910.status, 200);
  const placement = locAfter910.json.placements?.find((p) => p.device_id === baselineDeviceId);
  assert(
    placement && placement.site_id === siteRes.json.id && placement.room_id === roomRes.json.id,
    `host placement lost across upgrade: ${JSON.stringify(locAfter910.json)}`,
  );

  // Verify fresh telemetry cadence AND series continuity before & after upgrade (R3-4)!
  const prevCpuAt = caps910.find((c) => c.id === "x.host.cpu-percent")?.reported_at ?? 0;
  assert(prevCpuAt > 0, "expected x.host.cpu-percent reported_at timestamp on host device");
  await until(
    "fresh host telemetry after 9.1.0 upgrade",
    async () => {
      const r = await api("devices");
      if (!r.ok) return false;
      const d = r.json.devices.find((x) => x.id === baselineDeviceId);
      const cpu = d?.endpoints.flatMap((e) => e.capabilities).find((c) => c.id === "x.host.cpu-percent");
      return cpu && cpu.reported_at > prevCpuAt;
    },
    20_000,
    500,
  );
  await until(
    "telemetry series continuous across 9.0.0 -> 9.1.0 swap",
    async () => {
      const r = await api(
        `devices/${baselineDeviceId}/telemetry?capabilities=x.host.cpu-percent&from=${telemetryStartMs}&to=${Date.now() + 2000}&buckets=48`,
      );
      if (!r.ok) return false;
      const pts = r.json.series?.[0]?.points ?? [];
      return (
        pts.some((p) => p.t <= preUpgradeTs && p.t <= swapStartTs) &&
        pts.some((p) => p.t >= postUpgradeTs)
      );
    },
    25_000,
    500,
  );

  // Verify Overview tile, Device detail view, navigation away from Updates, and
  // stale 409 conflict recovery in the browser (R3-4)!
  await page.goto(`${origin}/#/`);
  await page.getByText("Canary Host").first().waitFor();
  await page.goto(`${origin}/#/devices/${baselineDeviceId}`);
  await page.getByText("9.1.0").first().waitFor();
  await page.goto(`${origin}/#/updates`);
  await page.getByRole("heading", { name: "Agent updates" }).waitFor();

  // Trigger a genuine 409 stale-policy conflict in the browser (change policy via API
  // out-of-band while the browser still shows `canary`, then select `hold` in UI -> 409
  // triggers conflict message + reload, then restore `canary` cleanly!).
  {
    const polRow = page.locator(`tr[data-enrollment="${enrollment}"] select`);
    await until("UI shows canary policy", async () => (await polRow.inputValue()) === "canary", 10_000, 200);
    assert.equal(
      (
        await api(`agent-updates/${enrollment}`, {
          method: "PUT",
          body: { expected_policy: "canary", policy: "auto" },
        })
      ).status,
      200,
    );
    expectingConflict = true;
    const conflictRespP = page.waitForResponse(
      (r) => r.url().includes(`/api/v1/agent-updates/${enrollment}`) && r.request().method() === "PUT",
    );
    await polRow.selectOption("hold");
    assert.equal((await conflictRespP).status(), 409, "stale UI policy change must return 409 Conflict");
    await page.getByText(/Refreshing/i).first().waitFor();
    expectingConflict = false;
    // Wait for automatic reload to reflect `auto`, then set back to `canary`.
    await until("UI refreshed to auto after 409", async () => (await polRow.inputValue()) === "auto", 10_000, 200);
    const restoreCanaryP = page.waitForResponse(
      (r) => r.url().includes(`/api/v1/agent-updates/${enrollment}`) && r.request().method() === "PUT",
    );
    await polRow.selectOption("canary");
    assert.equal((await restoreCanaryP).status(), 200);
  }

  // Verify audit trail recorded publish, state, policy, offered, and result events.
  const audit910 = await api("agent-updates/audit?limit=100");
  assert.equal(audit910.status, 200);
  const ops = new Set(audit910.json.events.map((e) => e.op));
  for (const expectedOp of ["publish", "state", "policy", "offered", "result"]) {
    assert(ops.has(expectedOp), `missing audit op ${expectedOp}`);
  }
  console.log(
    `Upgraded 9.0.0 -> 9.1.0 across gateway restart (same-inode growth observed=${observedResume}), .prev, overview/detail UI, and stable device ID`,
  );

  // Promote 9.1.0 to active.
  await page.reload();
  await page.getByRole("heading", { name: "Agent updates" }).waitFor();
  const rels = (await api("agent-releases")).json.releases;
  const rel910 = rels.find((r) => r.version === "9.1.0");
  assert.equal(
    (
      await api(`agent-releases/${rel910.id}`, {
        method: "PATCH",
        body: { expected_state: "canary", state: "active" },
      })
    ).status,
    200,
  );

  // 2. Upload & activate crashing 9.2.0 -> supervisor restarts -> auto rollback to 9.1.0!
  await uploadViaBrowser(page, "9.2.0");
  const rel920 = (await api("agent-releases")).json.releases.find((r) => r.version === "9.2.0");
  assert.equal(
    (
      await api(`agent-releases/${rel920.id}`, {
        method: "PATCH",
        body: { expected_state: "draft", state: "active" },
      })
    ).status,
    200,
  );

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
  // Verify failed-version suppression persists across a full supervised restart
  // while 9.2.0 is STILL active: NO re-download partial for 9.2.0, stays on 9.1.0 (R3-4)!
  const partial920 = path.join(binDir, ".penatia-agent-update", `stage-${sha920}.part`);
  await stopSupervisor();
  startSupervisor();
  const rbCheckAt = (await api("agent-updates")).json.computers.find((c) => c.enrollment === enrollment)
    ?.last_check_at ?? 0;
  const suppressedRow = await waitForNextCheck(enrollment, rbCheckAt);
  assert.equal(suppressedRow.version, "9.1.0");
  assert.equal(suppressedRow.state, "rolled-back");
  assert.equal(sha256File(installedBin), sha910);
  assert.equal(
    fs.existsSync(partial920),
    false,
    "suppressed 9.2.0 must NOT be re-downloaded after supervised restart",
  );
  // Now withdraw 9.2.0.
  assert.equal(
    (
      await api(`agent-releases/${rel920.id}`, {
        method: "PATCH",
        body: { expected_state: "active", state: "withdrawn" },
      })
    ).status,
    200,
  );
  console.log("Verified automatic probation rollback and failed-version suppression for crashing 9.2.0 -> 9.1.0");

  // 3. Hold policy + tampered DB artifact 9.3.0 -> digest failure, live binary unchanged!
  assert.equal(
    (
      await api(`agent-updates/${enrollment}`, {
        method: "PUT",
        body: { expected_policy: "canary", policy: "hold" },
      })
    ).status,
    200,
  );
  await uploadViaBrowser(page, "9.3.0");
  const rel930 = (await api("agent-releases")).json.releases.find((r) => r.version === "9.3.0");
  assert.equal(
    (
      await api(`agent-releases/${rel930.id}`, {
        method: "PATCH",
        body: { expected_state: "draft", state: "active" },
      })
    ).status,
    200,
  );
  // Wait for a REAL subsequent check while host policy is `hold` and 9.3.0 is active!
  const checkBeforeHold = (await api("agent-updates")).json.computers.find((c) => c.enrollment === enrollment)
    ?.last_check_at ?? 0;
  const holdRow = await waitForNextCheck(enrollment, checkBeforeHold);
  assert.equal(holdRow.policy, "hold");
  assert.equal(holdRow.offered_version, null, "held host MUST NOT be offered active 9.3.0");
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
  assert.equal(
    (
      await api(`agent-updates/${enrollment}`, {
        method: "PUT",
        body: { expected_policy: "hold", policy: "auto" },
      })
    ).status,
    200,
  );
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
  assert.equal(
    (
      await api(`agent-releases/${rel930.id}`, {
        method: "PATCH",
        body: { expected_state: "active", state: "withdrawn" },
      })
    ).status,
    200,
  );
  console.log("Verified DB-tampered 9.3.0 rejected with digest mismatch and unchanged live binary");

  // 4. Clean 9.4.0 upgrade, then stop supervisor and verify offline `--rollback` back to 9.1.0!
  await uploadViaBrowser(page, "9.4.0");
  const rel940 = (await api("agent-releases")).json.releases.find((r) => r.version === "9.4.0");
  assert.equal(
    (
      await api(`agent-releases/${rel940.id}`, {
        method: "PATCH",
        body: { expected_state: "draft", state: "active" },
      })
    ).status,
    200,
  );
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
  const statusOut = execFileSync(installedBin, ["--update-status"], {
    env: { PATH: process.env.PATH, HOME: homeDir },
    encoding: "utf8",
  });
  assert(!statusOut.includes("9.4.0(attempts="), `applied version must not appear as suppressed: ${statusOut}`);
  execFileSync(installedBin, ["--rollback"], {
    env: { PATH: process.env.PATH, HOME: homeDir },
    stdio: "inherit",
  });
  assert.equal(sha256File(installedBin), sha910, "offline --rollback must restore exact 9.1.0 bytes");
  console.log("Verified clean 9.4.0 upgrade, --update-status, and offline --rollback to 9.1.0");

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
