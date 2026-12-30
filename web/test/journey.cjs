// One journey through the real gateway, PostgreSQL and Chrome: monitoring only, then Insights and Locations together.
// No first-party request is intercepted. The clock is the wall clock, so it asserts behaviour and stored effects,
// never the numbers of the fixtures (insights.cjs and places.cjs do that).
//
// From the repository root, with Playwright on NODE_PATH, `psql` on PATH, a built web/dist and web/dist-private,
// `cargo build -p penatia -p penatia-insights-collector`, `cargo build -p penatia-insights-collector --example testbed`
// and `cargo xtask plugins`:
//   PENATIA_TEST_DATABASE_URL=postgres://… node web/test/journey.cjs [screenshot directory]
// The address must belong to the superuser of a DISPOSABLE cluster: the journey makes databases of its own there,
// drops them at the end, and sets the passwords of the Penatia roles. PENATIA_TEST_BIN_DIR is the directory of the
// binaries (default target/debug). It uses the same device ports as provisioning.cjs; do not run both at once.
const { chromium } = require("playwright");
const assert = require("node:assert/strict");
const { randomBytes, randomUUID, createHmac, createECDH, hkdfSync } = require("node:crypto");
const { spawn, execFileSync, execFile } = require("node:child_process");
const { once } = require("node:events");
const fs = require("node:fs");
const net = require("node:net");
const os = require("node:os");
const path = require("node:path");
const readline = require("node:readline");
const { promisify } = require("node:util");
const { setTimeout: sleep } = require("node:timers/promises");
const { startStub } = require("./journey-stub.cjs");
const { replay } = require("./journey-replay.cjs");
const { loadManifest } = require("./fixtures/places/manifest.cjs");
const { T } = require("./fixtures/places/engine.cjs");

const ROOT = path.join(__dirname, "../..");
const cluster = process.env.PENATIA_TEST_DATABASE_URL;
assert(cluster && ["127.0.0.1", "localhost"].includes(new URL(cluster).hostname), "Use a disposable local test cluster");
const BIN = path.resolve(process.env.PENATIA_TEST_BIN_DIR || path.join(ROOT, "target/debug"));
const HOST = "127.0.0.1";
const DEVICE_PORT = 14636;
const ROLE_LOCK = 7310017; // the lock of the Rust tests that change cluster roles
const ROLES = ["insights_web", "insights_config", "insights_collector"];
const random = () => randomBytes(24).toString("hex");
const mac = (key, data) => createHmac("sha256", key).update(data).digest("hex");
const dir = fs.mkdtempSync(path.join(os.tmpdir(), "penatia-journey-"));
const shots = process.argv[2] || dir;
fs.mkdirSync(shots, { recursive: true });

const tokens = { owner: random(), second: random(), reader: random() };
const secret = { app: random(), telemetry: random(), web: random(), config: random(), collector: random() };
const mainDb = `penatia_journey_${process.pid}_${Date.now()}`;
const databases = new Set([mainDb]);
let dbName = mainDb;
const database = (name, user, password) => {
  const url = new URL(cluster);
  url.pathname = `/${name}`;
  if (user) Object.assign(url, { username: user, password });
  return url.href;
};
const sql = (text, name = dbName) =>
  execFileSync("psql", ["-XAtq", "-v", "ON_ERROR_STOP=1", database(name), "-c", text], { encoding: "utf8" }).trim();
/** From now on everything works on this database. `template` makes it: null means that it is there. */
function useDatabase(name, template) {
  dbName = name ? `${mainDb}_${name}` : mainDb;
  if (name && template !== null) {
    sql(`CREATE DATABASE "${dbName}"${template ? ` TEMPLATE "${mainDb}_${template}"` : ""}`, "postgres");
    databases.add(dbName);
  }
}
const logins = () => sql(`SELECT string_agg(rolname || '=' || rolcanlogin, ' ' ORDER BY rolname) FROM pg_roles WHERE rolname IN ('${ROLES.join("','")}')`);

let gateway, browser, lock, stub, port, origin, current;
const sockets = new Set();
const gatewayLog = path.join(dir, "gateway.log");

async function until(what, f, ms = 30_000) {
  const end = Date.now() + ms;
  for (;;) {
    const value = await f();
    if (value) return value;
    if (Date.now() > end) throw new Error(`Timed out waiting for ${what}`);
    await sleep(100);
  }
}

async function freePort() {
  const server = net.createServer().listen(0, HOST);
  await once(server, "listening");
  const { port: free } = server.address();
  server.close();
  await once(server, "close");
  return free;
}

function configuration(insights) {
  const base = fs
    .readFileSync(path.join(ROOT, "deploy/penatia.toml"), "utf8")
    .split("# Insights (money and work pages)")[0]
    .replaceAll("/usr/share/penatia/plugins", path.join(ROOT, "target/plugins"))
    .replace("0.0.0.0:14626", `${HOST}:${DEVICE_PORT}`)
    .replace("0.0.0.0:14627", `${HOST}:14637`);
  const more = `
[[principal]]
name = "second"
kind = "user"
token_env = "SECOND_TOKEN"
grant = "admin"

[[principal]]
name = "reader"
kind = "user"
token_env = "READER_TOKEN"
grant = "view"
`;
  const file = path.join(dir, "penatia.toml");
  fs.writeFileSync(file, base + more + (insights ? `\n[insights]\nenabled = true\nowner = "owner"\norigin = "${origin}"\n` : ""));
  return file;
}

async function start({ insights }) {
  const log = fs.openSync(gatewayLog, "a");
  gateway = spawn(
    path.join(BIN, "penatia"),
    ["serve", "--listen", `${HOST}:${port}`, "--config", configuration(insights), "--web-dir", path.join(ROOT, "web/dist")],
    {
      cwd: ROOT,
      stdio: ["ignore", log, log],
      env: {
        PATH: process.env.PATH,
        PENATIA_DATABASE_URL: database(dbName),
        PENATIA_DEVICE_BIND: HOST,
        PENATIA_DAIKIN_KEY: "",
        PENATIA_OWNER_TOKEN: tokens.owner,
        SECOND_TOKEN: tokens.second,
        READER_TOKEN: tokens.reader,
        PENATIA_APP_DB_PASSWORD: secret.app,
        PENATIA_TELEMETRY_DB_PASSWORD: secret.telemetry,
        ...(insights && {
          PENATIA_INSIGHTS_WEB_DB_PASSWORD: secret.web,
          PENATIA_INSIGHTS_CONFIG_DB_PASSWORD: secret.config,
          PENATIA_INSIGHTS_COLLECTOR_DB_PASSWORD: secret.collector,
        }),
      },
    },
  );
  fs.closeSync(log);
  // A debug build compiles the plugins of every stored device before it listens.
  await until("the gateway", async () => {
    assert.equal(gateway.exitCode, null, `the gateway ended:\n${fs.readFileSync(gatewayLog, "utf8").slice(-3000)}`);
    return (await fetch(`${origin}/health`).catch(() => null))?.ok;
  }, 180_000);
}

async function stop() {
  for (const socket of sockets) socket.destroy();
  sockets.clear();
  if (gateway && gateway.exitCode === null && !gateway.signalCode) {
    const exited = once(gateway, "exit");
    gateway.kill();
    await exited;
  }
}

async function request(url, { token, method = "GET", body, headers = {} } = {}) {
  const res = await fetch(origin + url, {
    method,
    headers: { ...(token && { Authorization: `Bearer ${token}` }), ...(body !== undefined && { "Content-Type": "application/json" }), ...headers },
    body: body === undefined ? undefined : JSON.stringify(body),
    signal: AbortSignal.timeout(15_000),
  });
  const kept = Object.fromEntries([...res.headers].filter(([name]) => name !== "date"));
  return { status: res.status, headers: kept, text: await res.text() };
}

async function api(url, options = {}) {
  const res = await request(`/api/v1/${url}`, { token: tokens.owner, ...options });
  assert.equal(res.status, 200, `${options.method ?? "GET"} ${url}: ${res.status} ${res.text}`);
  return JSON.parse(res.text);
}

/** A signed-in browser that records what it asked for and what went wrong. */
async function open(role, { hash = "", width = 1440, height = 900, colorScheme = "dark", touch = false, module = role === "owner" } = {}) {
  const context = await browser.newContext({ viewport: { width, height }, hasTouch: touch, isMobile: touch, colorScheme, reducedMotion: "reduce", timezoneId: "Asia/Singapore", locale: "en-GB" });
  // Only at the first start: a later one finds what the page left, also a changed token.
  await context.addInitScript((token) => {
    if (location.protocol === "about:" || sessionStorage.getItem("journey.signed-in")) return;
    sessionStorage.setItem("journey.signed-in", "1");
    localStorage.setItem("penatia.token", token);
  }, tokens[role]);
  const page = (current = await context.newPage());
  page.setDefaultTimeout(10_000);
  const seen = [], errors = [];
  // The monitoring app has always asked for the pending devices and hidden them when the login may not see them.
  let expected = (pathname, status) => role === "reader" && pathname === "/api/v1/provisioning" && status === 403;
  page.on("request", (r) => {
    const url = new URL(r.url());
    if (url.protocol === "data:" || url.protocol === "blob:") return;
    if (url.origin !== origin) errors.push(`request to ${r.url()}`);
    seen.push(url.pathname);
  });
  page.on("response", (r) => {
    const { pathname } = new URL(r.url());
    if (r.status() >= 400 && !(r.status() === 404 && pathname === "/api/v1/modules" && !module) && !expected(pathname, r.status())) {
      errors.push(`${r.status()} ${r.request().method()} ${pathname}`);
    }
  });
  page.on("pageerror", (e) => errors.push(`page error: ${e.message}`));
  page.on("console", (m) => {
    // A failed request is judged by its response above.
    if (m.type() === "error" && !/Failed to load resource/.test(m.text())) errors.push(`console: ${m.text()}`);
  });
  await page.goto(`${origin}/${hash}`);
  return { context, page, seen, errors, expect: (f) => (expected = f), clean: (what) => assert.deepEqual(errors, [], what) };
}

/** The page shows this text; capitals do not matter, because the style sheet changes some headings. */
const text = (page, value) =>
  page.waitForFunction((v) => document.body.innerText.toLowerCase().includes(v), value.toLowerCase(), { timeout: 10_000 }).catch(async () => {
    throw new Error(`"${value}" is not on ${page.url()}:\n${(await page.locator("body").innerText()).slice(0, 1500)}`);
  });

async function baseAppOnly(role, what) {
  const app = await open(role, { module: false });
  await app.page.locator('a[href="#/locations"]').first().waitFor();
  await text(app.page, "NAS");
  for (const hash of ["#/insights/wealth", "#/insights/today"]) {
    await app.page.evaluate((h) => { location.hash = h; }, hash);
    await text(app.page, "NAS");
  }
  assert.equal(app.seen.filter((p) => p === "/api/v1/modules").length, 1, `${what}: the module list is asked for once`);
  // A start at the root shows all locations and leaves the room that was chosen for Overview.
  const room = () => app.page.evaluate(() => sessionStorage.getItem("penatia.overview.at"));
  await app.page.evaluate(() => { location.hash = "#/devices?at=1/1"; });
  await until(`${what}: the saved room`, async () => (await room()) === "1/1");
  for (const bare of ["/", "/#"]) {
    await app.page.goto("about:blank");
    const polled = app.page.waitForResponse((r) => new URL(r.url()).pathname === "/api/v1/locations");
    await app.page.goto(origin + bare);
    await polled;
    await app.page.locator("main h1", { hasText: "Overview" }).waitFor();
    await text(app.page, "NAS");
    await app.page.waitForTimeout(300);
    assert.deepEqual([await room(), await app.page.evaluate(() => location.hash)], ["1/1", ""], `${what}: a start at ${bare}`);
    assert.equal(decodeURIComponent(await app.page.locator('nav.rail a[href^="#/devices"]').first().getAttribute("href")), "#/devices?at=1/1", what);
  }
  await app.page.evaluate(() => { location.hash = "#/devices"; });
  await until(`${what}: all locations chosen`, async () => (await room()) === null);
  await app.page.goto(`${origin}/#/insights/wealth`);
  await app.page.reload();
  await text(app.page, "NAS");
  assert.deepEqual(app.seen.filter((p) => p.startsWith("/api/v1/insights") || p.startsWith("/api/v1/modules/")), [], `${what}: nothing private is asked for`);
  const dom = await app.page.evaluate(() => ({ html: document.documentElement.outerHTML, text: document.body.innerText }));
  assert(!/class="[^"]*\bins-/.test(dom.html), `${what}: no private element`);
  assert(!/money & work|wealth|spending/i.test(dom.text), `${what}: no private word`);
  app.clean(what);
  await app.context.close();
}

// ---- Structure of the recorded Locations answers (CONTRACT.md §8.1) ----

const TIME_KEYS = new Set(["from", "to", "at"]);
function shift(query, offset) {
  const out = new URLSearchParams();
  for (const [key, value] of new URLSearchParams(query)) {
    out.append(key, TIME_KEYS.has(key) ? value.split(",").map((v) => (/^\d{13}$/.test(v) ? String(Number(v) + offset) : v)).join(",") : value);
  }
  return out;
}

/** Paths and types of a value; the entries of a list count as one. */
function shape(value, at = "$", out = new Map()) {
  const type = value === null ? "null" : Array.isArray(value) ? "array" : typeof value;
  if (!out.has(at)) out.set(at, new Set());
  out.get(at).add(type);
  if (type === "array") for (const item of value) shape(item, `${at}[]`, out);
  else if (type === "object") for (const [key, item] of Object.entries(value)) shape(item, `${at}.${/^\d+$/.test(key) ? "<id>" : key}`, out);
  return out;
}

async function replayPlaces(offset) {
  const manifest = loadManifest();
  const entries = manifest.entries.filter(
    (e) => e.overlay === "base" && e.step === "" && e.method === "GET" && /^\/api\/v1\/(locations(\/|$)|devices\/\d+\/measurements$)/.test(e.path),
  );
  const modes = new Set();
  let compared = 0;
  const recorded = new Map();
  const answered = new Map();
  for (const e of entries) {
    const res = await request(`${e.path}?${shift(e.query, offset)}`, { token: tokens[e.role === "reader" ? "reader" : "owner"] });
    const label = `${e.role} ${e.path}?${e.query}`;
    assert.equal(res.status, e.status, `${label}: ${res.text}`);
    const mine = JSON.parse(res.text);
    const theirs = JSON.parse(fs.readFileSync(path.join(__dirname, "fixtures/places/bodies", e.file), "utf8"));
    assert.equal(mine.mode, theirs.mode, label);
    const group = `${e.role} ${e.path.replace(/\d+/g, "<id>")} ${theirs.mode ?? ""}`;
    modes.add(group);
    for (const [map, value] of [[recorded, theirs], [answered, mine]]) {
      if (!map.has(group)) map.set(group, new Map());
      shape(value, "$", map.get(group));
    }
    compared++;
  }
  // Over all answers of a kind, every key and type of one side must occur on the other.
  // The two values that CONTRACT.md §4 lets be null, and that are null until a device has reported to this gateway.
  const beforeReport = new Set(["$.measurements[].label", "$.measurements[].reported_at"]);
  const differences = [];
  for (const [group, theirs] of recorded) {
    const mine = answered.get(group);
    for (const at of new Set([...theirs.keys(), ...mine.keys()])) {
      const [a, b] = [theirs, mine].map((m) => [...(m.get(at) ?? [])].sort().join("|") || "(absent)");
      if (b === "null" && beforeReport.has(at)) continue;
      if (a !== b) differences.push(`${group} ${at}: recorded ${a}, gateway ${b}`);
    }
  }
  assert.deepEqual(differences, [], "structure of the recorded Locations answers");
  for (const role of ["second", "reader"]) {
    const audit = await request("/api/v1/locations/audit", { token: tokens[role] });
    assert.equal(audit.status, role === "reader" ? 403 : 200, `${role} reads the audit: ${audit.text}`);
  }
  console.log(`Locations structure: ${compared} recorded answers of ${modes.size} kinds agree with the gateway`);
}

// ---- One computer that really reports, over the device port ----

async function lines(socket) {
  sockets.add(socket);
  socket.on("error", () => {});
  return readline.createInterface({ input: socket })[Symbol.asyncIterator]();
}

async function adoptComputer(name) {
  const id = randomBytes(16).toString("hex");
  const dh = createECDH("prime256v1");
  const socket = net.connect(DEVICE_PORT, HOST);
  const reader = await lines(socket);
  assert.match((await reader.next()).value, /^[0-9a-f]{32}$/);
  socket.write(`PC2 ${id} host linux 2 ${dh.generateKeys("hex").slice(2)} via test-box gateway.example 24626\n`);
  const { kind } = await until("the pending computer", async () => (await api("provisioning")).discovered.find((d) => d.id === id));
  await api("provisioning", { method: "POST", body: { id, name, kind } });
  const offer = (await reader.next()).value;
  const payload = offer.slice(0, -65);
  const shared = dh.computeSecret(Buffer.from(`04${payload.slice(-128)}`, "hex"));
  const key = Buffer.from(hkdfSync("sha256", shared, id, payload, 32)).toString("hex");
  assert.equal(offer.slice(-65), ` ${mac(key, payload)}`);
  socket.destroy();
  return { id, key };
}

async function connectComputer({ id, key }) {
  const socket = net.connect(DEVICE_PORT, HOST);
  const reader = await lines(socket);
  const line = async () => {
    const { value } = await reader.next();
    assert(value, "the session closed");
    return value;
  };
  const mine = randomBytes(16).toString("hex");
  const nonces = (await line()) + mine;
  socket.write(`${mine}\n`);
  let tx = 0, rx = 0;
  const sign = (way, n, body) => mac(key, `P1${way}${nonces}${n.toString(16).padStart(8, "0")}${body}`);
  const send = (body) => socket.write(`${sign("D", tx++, body)} ${body}\n`);
  const read = async () => {
    const record = await line();
    assert.equal(record.slice(0, 65), `${sign("G", rx++, record.slice(65))} `);
    return record.slice(65);
  };
  send(`hello ${id}`);
  assert.equal(await read(), "ready");
  return async (cpu) => {
    send(JSON.stringify({ cpu_count: 8, cpu_model: "Example CPU", os_version: "Linux", cpu, load: [1, 2, 3], memory: [4e9, 8e9], swap: [0, 0], root: [1e11, 2e11], network: [100, 200], disk: [300, 400], agents: [1, 2, 0, 0, 1, 0, 0, 0] }));
    assert.equal(await read(), ".");
  };
}

// ---- The journey ----

async function disabled(offset) {
  const nope = await request("/api/v1/nope");
  assert.deepEqual([nope.status, nope.text], [404, '{"error":"not found"}']);
  for (const url of ["modules", "modules/a/x/module.js", "insights/sources", "insights/today", "insights/wealth/prices"]) {
    for (const token of [undefined, tokens.owner]) {
      for (const method of ["GET", "POST", "DELETE"]) {
        const res = await request(`/api/v1/${url}`, { token, method });
        assert.deepEqual(res, await request("/api/v1/nope", { token, method }), `${method} ${url}`);
      }
    }
  }
  for (const url of ["/module.js", "/module.css", "/assets/module.js", "/web-private/module.js", "/dist-private/module.js", "/..%2fdist-private%2fmodule.js"]) {
    const res = await request(url);
    assert(!res.text.includes("insights"), `${url} serves a private file`);
  }
  for (const role of ["penatia_app", "penatia_telemetry"]) {
    for (const schema of ["activity", "ledger", "wealth"]) {
      assert.equal(sql(`SELECT has_schema_privilege('${role}', '${schema}', 'USAGE')`), "f", `${role} on ${schema}`);
    }
  }
  assert.equal(logins(), "insights_collector=false insights_config=false insights_web=false");
  await replayPlaces(offset);
  await baseAppOnly("owner", "Insights off, owner");
  console.log("Insights off: ordinary 404 on every path, the owner sees the monitoring app only");
}

function runCollector(name, args, env) {
  return promisify(execFile)(path.join(BIN, name), args, { env: { PATH: process.env.PATH, ...env }, timeout: 60_000 }).catch((e) => {
    throw new Error(`${name} ${args[0]}: ${e.stdout}${e.stderr}`);
  });
}

async function collect() {
  const config = path.join(dir, "insights.toml");
  const key = path.join(dir, "anthropic-key");
  const keyText = `test-only-${random()}`;
  fs.writeFileSync(key, keyText, { mode: 0o600 });
  fs.writeFileSync(config, `
local_utc_offset = "+08:00"
[github]
enabled = false
[anthropic]
enabled = true
token_file = "${key}"
[openai]
enabled = false
[openrouter]
enabled = false
[aws]
enabled = false
[fixed]
enabled = true
[fx]
enabled = true
[yahoo]
enabled = false
[coingecko]
enabled = false
[[budget]]
scope = "anthropic"
effective_from = "2026-01-01"
amount = "100.00"
ccy = "USD"
[[bill]]
id = "journey-plan"
name = "Journey plan"
starts_on = "2026-01-01"
amount = "10.00"
ccy = "USD"
interval = "monthly"
day_of_month = 1
[[account]]
id = "journey-savings"
name = "Journey savings"
sort = 1
[[holding]]
id = "cpf"
account_id = "journey-savings"
name = "CPF"
class = "cpf"
ccy = "SGD"
liquid = false
kind = "manual"
sort = 1
opened_on = "2026-12-01"
[[holding]]
id = "manual-test"
account_id = "journey-savings"
name = "Manual test"
class = "equities"
ccy = "SGD"
liquid = true
kind = "market"
symbol = "TESTPRICE"
price_source = "manual"
sort = 2
opened_on = "2026-12-01"
[[position]]
holding_id = "manual-test"
as_of = "2026-12-01"
quantity = "1"
cost_total = "8.00"
`);
  const configUrl = { PENATIA_INSIGHTS_CONFIG_DATABASE_URL: database(dbName, "insights_config", secret.config) };
  const collectorUrl = { PENATIA_INSIGHTS_DATABASE_URL: database(dbName, "insights_collector", secret.collector) };
  const at = `${new Date().toISOString().slice(0, 19)}Z`;
  await runCollector("penatia-insights-collector", ["check-config", "--config", config], {});
  const synced = await runCollector("penatia-insights-collector", ["sync-config", "--config", config], configUrl);
  assert.match(synced.stdout + synced.stderr, /Configuration synced/);
  stub = await startStub({ key: keyText });
  for (const source of ["anthropic", "fx", "fixed"]) {
    const extra = source === "fixed" ? [] : [`--${source}-url`, stub.url];
    await runCollector("examples/testbed", ["collect", "--config", config, "--source", source, "--at", at, "--evaluate-at", at, ...extra], collectorUrl);
  }
  assert(stub.requests.length > 0 && stub.refused.length === 0, `the stub refused ${stub.refused}`);
  assert(!sql("SELECT string_agg(s::text, ' ') FROM activity.source s").includes(keyText), "a secret is stored");
  // A failed run is stated, and the figures already collected stay.
  const before = sql("SELECT last_success_at FROM activity.source WHERE id = 'anthropic'");
  stub.fail = 401;
  await assert.rejects(runCollector("examples/testbed", ["collect", "--config", config, "--source", "anthropic", "--at", at, "--anthropic-url", stub.url], collectorUrl), /failed/);
  assert.equal(sql("SELECT last_success_at || '|' || (last_failure_at IS NOT NULL) FROM activity.source WHERE id = 'anthropic'"), `${before}|true`);
  stub.fail = 0;
  await sleep(1100); // the next instant has another second
  await runCollector("examples/testbed", ["collect", "--config", config, "--source", "anthropic", "--at", `${new Date().toISOString().slice(0, 19)}Z`, "--anthropic-url", stub.url], collectorUrl);
}

async function insights() {
  const nope = async (token) => request("/api/v1/nope", { token });
  for (const token of [tokens.second, tokens.reader, "unknown", undefined]) {
    for (const url of ["modules", "insights/sources", "insights/today"]) {
      assert.deepEqual(await request(`/api/v1/${url}`, { token }), await nope(token), `${url} for another login`);
    }
  }
  assert.equal((await request("/api/v1/modules", { token: tokens.owner, headers: { Origin: "http://evil.example" } })).status, 404);
  await baseAppOnly("second", "another admin");
  await baseAppOnly("reader", "a reader");

  const app = await open("owner");
  await text(app.page, "Money & work");
  await app.page.waitForFunction(() => location.hash === "#/insights" && document.querySelector("h1")?.textContent.includes("Today"));
  assert.equal(app.seen.filter((p) => p === "/api/v1/modules").length, 1);
  assert.equal(app.seen.filter((p) => /^\/api\/v1\/modules\/a\/[^/]+\/module\.(js|css)$/.test(p)).length, 2, "script and style by ticket");
  const sources = await api("insights/sources");
  assert(sources.sources.every((s) => s.status === "not_configured"), JSON.stringify(sources.sources.map((s) => [s.id, s.status])));
  await app.page.evaluate(() => { location.hash = "#/insights/spending/work"; });
  await text(app.page, "Not configured");
  assert(!/\$0\.00/.test(await app.page.locator("main").innerText()), "an unmeasured value is not zero");
  app.clean("Insights without data");
  await app.context.close();
  console.log("Insights on: Today for the owner; ordinary 404 and the base app for everyone else");

  await collect();
  const work = await open("owner", { hash: "#/insights/spending/work" });
  await text(work.page, "Anthropic");
  // The stub reports US$4.75 for every day; the plan costs US$10.00 on the first of the month.
  await text(work.page, `US$${(new Date().getUTCDate() * 4.75 + 10).toFixed(2)} recorded`);
  await work.page.screenshot({ path: path.join(shots, "work.png"), fullPage: true });
  work.clean("collected work spending");
  await work.context.close();
  console.log("Collector: configuration, provider stubs, a refused key and the recovery reach the page");
}

/** The two rows of one purchase stand as a pair until the owner decides; the bank's row and the note stay. */
async function duplicate(page, personal) {
  const pair = () => sql("SELECT string_agg(origin || ' ' || booked_on || ' ' || status || ' ' || coalesce(superseded_by::text, '-'), ', ' ORDER BY booked_on) FROM ledger.transaction WHERE amount = -186.20 AND account = 'dbs-savings'");
  const before = await personal();
  const [manual, bank] = ["2026-12-24", "2026-12-25"].map((day) => before.transactions.find((t) => t.merchant === "Burnt Ends" && t.day === day));
  assert.equal(manual?.duplicate_of, bank?.id, `the pair: ${JSON.stringify([manual, bank])}`);
  assert.equal(sql("SELECT count(*) FROM ledger.transaction WHERE duplicate_of IS NOT NULL"), "1", pair());
  const row = page.locator(".ins-row", { hasText: "Burnt Ends" }).filter({ hasText: "Possible duplicate" });
  await row.getByRole("button", { name: "Compare" }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("button", { name: "Same purchase" }).click();
  await dialog.waitFor({ state: "detached" });
  await row.waitFor({ state: "detached" });
  const after = await personal();
  const left = after.transactions.filter((t) => t.merchant === "Burnt Ends");
  assert.deepEqual(left.map((t) => [t.id, t.day, t.note, t.provisional]), [[bank.id, "2026-12-25", "Dinner", false]], pair());
  assert.equal(after.summary.spent, before.summary.spent, "the purchase counts once before and after");
}

/** A rule made in the browser changes the rows its preview named; a rule that stands is not replaced. */
async function rules(page, add) {
  const count = () => sql("SELECT count(*) FROM ledger.rule");
  const seeded = count();
  const review = (merchant) => page.locator(".ins-row", { hasText: merchant }).getByRole("button", { name: /^Choose category/ }).first();
  const dialog = page.getByRole("dialog");
  await review("SQ *KIOSK").click();
  await dialog.locator('select[name="category"]').selectOption("Dining");
  await dialog.getByRole("checkbox", { name: "Apply to future matches" }).check();
  await dialog.getByText("Also changes 1 existing transaction").waitFor();
  assert.match(await dialog.innerText(), /Contains “SQ \*KIOSK” → Dining/);
  await dialog.getByRole("button", { name: "Save category and rule" }).click();
  await dialog.waitFor({ state: "detached" });
  assert.equal(sql("SELECT string_agg(category || ' ' || category_by, ', ' ORDER BY category_by) FROM ledger.transaction WHERE description LIKE 'SQ *KIOSK%'"), "Dining manual, Dining rule");
  assert.equal(Number(count()), Number(seeded) + 1);

  // The seeded rule GRAB → Transport rests while the entry is made; otherwise the entry has its category already and
  // the page does not offer to choose one.
  sql("UPDATE ledger.rule SET enabled = false WHERE pattern = 'GRAB'");
  await add({ merchant: "GRAB 123", amount: "5.00", day: "2026-12-26" });
  sql("UPDATE ledger.rule SET enabled = true WHERE pattern = 'GRAB'");
  const state = () => sql(`SELECT coalesce(t.category, '-') || '|' || coalesce(t.category_by, '-') || '|' || t.version || '|' || (SELECT string_agg(r::text, ' ' ORDER BY id) FROM ledger.rule r) FROM ledger.transaction t WHERE merchant = 'GRAB 123'`);
  const before = state();
  await review("GRAB 123").click();
  await dialog.locator('select[name="category"]').selectOption("Shopping");
  await dialog.getByRole("checkbox", { name: "Apply to future matches" }).check();
  await dialog.getByText("Contains “GRAB” → Shopping").waitFor();
  const refused = page.waitForResponse((r) => r.request().method() === "POST" && /\/transactions\/\d+\/category$/.test(new URL(r.url()).pathname));
  await dialog.getByRole("button", { name: "Save category and rule" }).click();
  const answer = await refused;
  const body = await answer.json();
  assert.deepEqual([answer.status(), body.code, body.category, body.flow], [409, "rule_exists", "Transport", null], JSON.stringify(body));
  await dialog.getByText("A rule for this pattern already exists for category “Transport”.").waitFor();
  assert.equal(state(), before, "a refused rule writes nothing");
  await page.keyboard.press("Escape");
  await dialog.waitFor({ state: "detached" });
  console.log("Duplicate resolved, a file with a bad row, a new rule and a refused one, all in the browser");
}

async function money() {
  // The categories come with the migration, the rules from the fixtures (CONTRACT.md §8.5); no transaction.
  const base = fs.readFileSync(path.join(ROOT, "crates/penatia-store/tests/fixtures/insights/base.sql"), "utf8");
  const seed = base.split("\n").filter((line) => line.startsWith("INSERT INTO ledger.rule ") || /setval.*'ledger\.rule'/.test(line));
  assert.equal(seed.length, 29);
  sql(seed.join("\n"));
  const app = await open("owner", { hash: "#/insights/spending/personal?month=2026-12" });
  const { page } = app;
  const file = (name) => path.join(__dirname, "fixtures/insights/requests", name);
  async function choose(csv = file("dbs-savings-dec-clean.csv"), account = "dbs-savings") {
    await page.getByRole("button", { name: "Import CSV" }).first().click();
    const dialog = page.locator(".ins-dialog");
    await dialog.locator('input[type="file"]').setInputFiles(csv);
    await dialog.locator('input[name="account"]').fill(account);
    const period = dialog.locator('input[type="checkbox"]');
    if (!(await period.isChecked())) await period.check();
    await dialog.locator('input[name="period_from"]').fill("2026-12-24");
    await dialog.locator('input[name="period_to"]').fill("2026-12-28");
    await dialog.getByRole("button", { name: /Preview/i }).click();
    return dialog;
  }
  const personal = () => api("insights/spending/personal?month=2026-12");
  async function add(fields) {
    await page.getByRole("button", { name: "Add transaction" }).click();
    const form = page.getByRole("dialog");
    for (const [name, value] of Object.entries(fields)) await form.locator(`input[name="${name}"]`).fill(value);
    await form.getByRole("button", { name: "Save transaction" }).click();
    await form.waitFor({ state: "detached" });
  }

  // On an empty ledger: a purchase entered by hand, and later the bank's row of the same purchase. The form offers
  // only accounts that have a row or an import, so this first entry names its account in a request (§8.5).
  await text(page, "Add transaction");
  assert.equal((await personal()).transactions.length, 0, "the ledger is empty");
  const entry = { client_id: randomUUID(), merchant: "Burnt Ends", amount: "186.20", day: "2026-12-24", flow: "spend", category: null, note: "Dinner", account: "dbs-savings" };
  const added = await request("/api/v1/insights/ledger/transactions", { token: tokens.owner, method: "POST", body: entry });
  assert.equal(added.status, 201, added.text);
  await page.reload();
  await text(page, "Manual · provisional");
  let dialog = await choose();
  await dialog.getByRole("button", { name: /Import \d+ new/i }).click();
  await dialog.waitFor({ state: "detached" });
  await text(page, "Burnt Ends");
  const rows = sql("SELECT count(*) FROM ledger.transaction WHERE account = 'dbs-savings'");
  assert(Number(rows) >= 8, `${rows} rows`);
  await duplicate(page, personal);
  app.expect((p, status) => status === 409 && /^\/api\/v1\/insights\/ledger\/(imports|transactions\/\d+\/category)$/.test(p));
  dialog = await choose();
  await text(page, "8 duplicates");
  await dialog.getByRole("button", { name: "Confirm import" }).click();
  await text(page, "already imported");
  assert.equal(sql("SELECT count(*) FROM ledger.transaction WHERE account = 'dbs-savings'"), rows, "a second import adds nothing");
  await page.keyboard.press("Escape");
  await dialog.waitFor({ state: "detached" });

  // A file with a row that cannot be read stores the other rows and certifies no day.
  dialog = await choose(file("dbs-savings-dec.csv"), "dbs-second");
  await text(page, "Statement period will not be recorded because 1 row could not be read");
  await dialog.getByRole("button", { name: /Import \d+ new|Confirm import/ }).click();
  await dialog.waitFor({ state: "detached" });
  await text(page, "statement period was not recorded because a row could not be read");
  assert.equal(
    sql("SELECT string_agg(account || ' ' || rows_new || ' ' || rows_rejected || ' ' || coalesce(period_from || '..' || period_to, 'none'), ', ' ORDER BY account) FROM ledger.import_batch"),
    "dbs-savings 8 0 2026-12-24..2026-12-28, dbs-second 8 1 none",
  );
  assert.equal((await personal()).coverage.accounts.find((a) => a.account === "dbs-second").rows_only, true);
  await rules(page, add);

  await page.evaluate(() => { location.hash = "#/insights/wealth"; });
  await page.getByRole("button", { name: "Update a balance" }).click();
  dialog = page.locator(".ins-dialog");
  await dialog.locator('input[name="amount"]').fill("51000.00");
  await dialog.locator('button[type="submit"]').click();
  await dialog.waitFor({ state: "detached" });
  await text(page, "S$51,000.00");
  await page.evaluate(() => { location.hash = "#/insights/wealth?holding=manual-test"; });
  await page.getByRole("button", { name: "Set price" }).first().click();
  await dialog.locator('input[name="price"]').fill("10.00");
  await dialog.locator('button[type="submit"]').click();
  await dialog.waitFor({ state: "detached" });
  await text(page, "S$51,010.00");
  app.clean("writes");
  await app.context.close();

  await stop();
  await start({ insights: true });
  const after = await open("owner", { hash: "#/insights/wealth" });
  await text(after.page, "S$51,010.00");
  await after.page.evaluate(() => { location.hash = "#/insights/spending/personal?month=2026-12"; });
  await text(after.page, "Burnt Ends");
  await after.page.screenshot({ path: path.join(shots, "personal.png"), fullPage: true });
  after.clean("after a restart");
  await after.context.close();
  console.log("Import, balance and price entered in the browser are there after a restart; the same file is refused");
}

async function places(b) {
  const revision = async () => (await api("locations")).revision;
  const roomOf = async (id) => (await api("locations")).placements.find((p) => p.device_id === id)?.room_id;
  const auditRows = () => Number(sql("SELECT count(*) FROM app.location_audit"));

  // The reading of one hour before the seed belongs to Studio.
  const at = b - 3_600_000;
  const point = async (place, moment) =>
    (await api(`locations/telemetry?${new URLSearchParams({ place, capabilities: "x.host.cpu-percent", at: String(moment), max_age_ms: "900000" })}`)).moments[0].devices;
  const seeded = (await point("1/2", at)).find((d) => d.device === 5);
  assert(seeded.inside && seeded.readings[0].value !== undefined && seeded.readings[0].sample_at <= at, JSON.stringify(seeded));

  const app = await open("owner");
  const { page } = app;
  await text(page, "Machines");
  await page.locator('main a[href="#/locations/1/2"]').first().click();
  await text(page, "Studio");
  await page.getByRole("button", { name: "Move for NAS" }).waitFor();
  const [rev, audits] = [await revision(), auditRows()];
  await page.getByRole("button", { name: "Move for NAS" }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("combobox", { name: "Room" }).selectOption("1");
  await dialog.getByRole("button", { name: "Save" }).click();
  await dialog.waitFor({ state: "hidden" });
  await page.locator("#plc-move-result").getByText(/NAS/).waitFor();
  assert.deepEqual([await roomOf(5), await revision(), auditRows()], [1, rev + 1, audits + 1]);
  const moved = (await point("1/1", Date.now())).find((d) => d.device === 5);
  assert.equal(moved.inside, true);
  assert.equal(moved.readings[0].reason, "missing", "a reading from before the move is not shown for the new room");

  // Undo survives a visit to the private pages.
  await page.evaluate(() => { location.hash = "#/insights/today"; });
  await text(page, "Machines");
  await page.evaluate(() => { location.hash = "#/locations/1/2"; });
  await page.locator("#plc-move-result").getByRole("button", { name: "Undo" }).click();
  await until("Undo", async () => (await roomOf(5)) === 2);
  assert.deepEqual([await revision(), auditRows()], [rev + 2, audits + 2]);

  // Three devices in one step: three audit rows with one time.
  await api("locations", { method: "POST", body: { op: "place_many", revision: await revision(), placements: [1, 4, 5].map((device_id) => ({ device_id, site_id: 1, room_id: 4 })) } });
  assert.equal(sql(`SELECT count(*) || '|' || count(DISTINCT at) || '|' || count(DISTINCT revision) FROM (SELECT * FROM app.location_audit ORDER BY seq DESC LIMIT 3) a`), "3|1|3");

  // A computer that reports: its reading reaches the new room only with the next report.
  const computer = await adoptComputer("Journey box");
  const report = await connectComputer(computer);
  await report(41);
  const box = await until("the computer", async () => (await api("devices")).devices.find((d) => d.name === "Journey box" && d.availability === "available"));
  await api("locations", { method: "POST", body: { op: "place_many", revision: await revision(), placements: [{ device_id: box.id, site_id: 1, room_id: 1 }] } });
  const since = Date.now();
  await report(43);
  const fresh = await until("a reading in the new room", async () => {
    const reading = (await point("1/1", Date.now())).find((d) => d.device === box.id)?.readings[0];
    return reading?.value === 43 && reading;
  });
  assert(fresh.sample_at >= since - 1000, JSON.stringify(fresh));
  await page.evaluate(() => { location.hash = "#/locations/1/1"; });
  await text(page, "Journey box");
  await text(page, "43%");
  await page.evaluate(() => { location.hash = "#/devices?at=1/1"; });
  await text(page, "Journey box");
  // A start at the root opens Today and leaves the chosen room for Overview.
  const room = () => page.evaluate(() => sessionStorage.getItem("penatia.overview.at"));
  await until("the saved room", async () => (await room()) === "1/1");
  await page.goto("about:blank");
  await page.goto(`${origin}/`);
  await page.waitForFunction(() => location.hash === "#/insights" && document.querySelector("h1")?.textContent.includes("Today"));
  await page.locator('main a[href="#/locations/1/1"]').first().waitFor();
  assert.equal(await room(), "1/1", "the room after a start at the root");
  await page.locator('nav.rail a[href^="#/devices"]').first().click();
  await text(page, "Journey box");
  assert.equal(decodeURIComponent(await page.evaluate(() => location.hash)), "#/devices?at=1/1");
  app.clean("Locations with Insights");

  // Both halves at every size, in both colours.
  await page.evaluate(() => { location.hash = "#/insights/today"; });
  for (const width of [360, 390, 680, 681, 768, 859, 860, 1024, 1440, 1920]) {
    await page.setViewportSize({ width, height: 900 });
    for (const colorScheme of ["dark", "light"]) {
      await page.emulateMedia({ colorScheme, reducedMotion: "reduce" });
      for (const hash of ["#/insights", "#/insights/activity", "#/insights/spending/personal?month=2026-12", "#/insights/wealth", "#/locations", "#/locations/1/1", "#/devices"]) {
        await page.evaluate((h) => { location.hash = h; }, hash);
        // A page may drop a parameter that is its default.
        await page.waitForFunction((h) => location.hash.split("?")[0] === h && document.querySelector("h1"), hash.split("?")[0]).catch(async () => {
          throw new Error(`${hash} at ${width} px shows ${page.url()}`);
        });
        await page.waitForTimeout(60);
        const wide = await page.evaluate(() => document.documentElement.scrollWidth - innerWidth);
        assert(wide <= 0, `${hash} is ${wide} px too wide at ${width} px`);
        if (colorScheme === "dark" && [390, 1440].includes(width)) await page.screenshot({ path: path.join(shots, `${hash.replace(/\W+/g, "-")}-${width}.png`), fullPage: true });
      }
    }
  }
  app.clean("every size");
  await app.context.close();

  const reader = await open("reader", { hash: "#/locations/1/1" });
  await text(reader.page, "Journey box");
  assert.equal(await reader.page.getByRole("button", { name: /^(Move|Manage|Add)/ }).count(), 0, "a reader has no write control");
  reader.clean("a reader in a room");
  await reader.context.close();
  const refused = await request("/api/v1/locations", { token: tokens.reader, method: "POST", body: { op: "place_many", revision: 1, placements: [{ device_id: 5, site_id: 1, room_id: 1 }] } });
  assert.equal(refused.status, 403, refused.text);
  console.log("Locations: move, Undo across the private pages, bulk move, a live computer, a reader, every size");
}

// ---- Withdrawal and sign-in while the page is open ----

async function access() {
  const own = "kind = 'user' AND name = 'owner'";
  const owner = sql(`SELECT id FROM app.principals WHERE ${own} AND revoked_at IS NULL`);
  const digest = sql(`SELECT encode(token_sha256, 'hex') FROM app.principals WHERE id = ${owner}`);
  const written = () => sql("SELECT count(*) || '|' || coalesce(max(id), 0) FROM ledger.transaction");
  const nothingPrivate = async (page, what) => {
    await page.waitForFunction(() => !document.querySelector('[class*="ins-"], link[href*="/modules/a/"]')).catch(() => assert.fail(`${what}: a private element stays`));
    assert(!/money & work|wealth|spending/i.test(await page.locator("body").innerText()), `${what}: a private word stays`);
  };
  for (const [what, withdraw, restore] of [
    ["revoked", `UPDATE app.principals SET revoked_at = now() WHERE id = ${owner}`, `UPDATE app.principals SET revoked_at = NULL WHERE id = ${owner}`],
    ["grant expired", `UPDATE app.grants SET expires_at = now() - interval '1 minute' WHERE principal_id = ${owner}`, `UPDATE app.grants SET expires_at = NULL WHERE principal_id = ${owner}`],
    ["token replaced", `UPDATE app.principals SET token_sha256 = decode(repeat('ab', 32), 'hex') WHERE id = ${owner}`, `UPDATE app.principals SET token_sha256 = decode('${digest}', 'hex') WHERE id = ${owner}`],
  ]) {
    const app = await open("owner", { hash: "#/insights/spending/personal?month=2026-12" });
    await text(app.page, "Burnt Ends");
    await app.page.getByRole("button", { name: "Add transaction" }).click();
    const form = app.page.getByRole("dialog");
    await form.locator('input[name="merchant"]').fill("Too late");
    await form.locator('input[name="amount"]').fill("1.00");
    const ticket = (await api("modules")).modules[0].script;
    assert.equal((await request(ticket)).status, 200);
    const before = written();
    app.expect((p, status) => status === 404 && /^\/api\/v1\/(insights\/|modules$)/.test(p));
    try {
      sql(withdraw);
      await form.getByRole("button", { name: "Save transaction" }).click();
      await nothingPrivate(app.page, what);
      assert.equal(written(), before, `${what}: the write did not land`);
      const nope = await request("/api/v1/nope", { token: tokens.owner });
      for (const url of ["/api/v1/modules", "/api/v1/insights/today", ticket]) assert.deepEqual(await request(url, { token: tokens.owner }), nope, `${what}: ${url}`);
      // The monitoring app goes on, and asks for nothing private any more.
      const asked = app.seen.length;
      await app.page.locator('a[href="#/locations"]').first().click();
      await text(app.page, "Studio");
      await app.page.waitForTimeout(500);
      assert.deepEqual(app.seen.slice(asked).filter((p) => p.startsWith("/api/v1/insights")), [], what);
    } finally {
      sql(restore);
    }
    app.clean(what);
    await app.context.close();
    const back = await open("owner");
    await text(back.page, "Money & work");
    back.clean(`${what}, then restored`);
    await back.context.close();
  }

  // The same browser window goes from the owner to another admin.
  const app = await open("owner", { hash: "#/insights/wealth" });
  await text(app.page, "S$51,010.00");
  await app.page.getByLabel("Gateway menu").click();
  await app.page.getByRole("button", { name: "Sign out" }).click();
  await app.page.locator('input[type="password"]').waitFor();
  await nothingPrivate(app.page, "signed out");
  const asked = app.seen.length;
  app.expect((p, status) => status === 404 && p === "/api/v1/modules");
  await app.page.locator('input[type="password"]').fill(tokens.second);
  await app.page.keyboard.press("Enter");
  await text(app.page, "NAS");
  await app.page.evaluate(() => { location.hash = "#/insights/wealth"; });
  await text(app.page, "NAS");
  await app.page.waitForTimeout(500);
  await nothingPrivate(app.page, "another admin after the owner");
  const later = app.seen.slice(asked);
  assert.equal(later.filter((p) => p === "/api/v1/modules").length, 1);
  assert.deepEqual(later.filter((p) => p.startsWith("/api/v1/insights") || p.startsWith("/api/v1/modules/")), []);
  assert(!(await app.page.evaluate(() => JSON.stringify([{ ...localStorage }, { ...sessionStorage }, history.state]))).includes("51,010"));
  app.clean("a change of the login");
  await app.context.close();
  console.log("Access withdrawn in three ways with a form open, and another admin after the owner: nothing private stays");
}

// ---- Without a mouse, and with a finger ----

async function keyboard() {
  const app = await open("owner");
  const { page } = app;
  await text(page, "Machines");
  /** Tab until `selector` has the focus; everything on the way must show that it has it. */
  async function tabTo(selector, name) {
    for (let i = 0; i < 200; i++) {
      await page.keyboard.press("Tab");
      const at = await page.evaluate(([css, label]) => {
        const el = document.activeElement;
        if (!el || el === document.body) return { outside: true };
        const visible = (e) => { const s = getComputedStyle(e); return (s.outlineStyle !== "none" && parseFloat(s.outlineWidth) > 0) || s.boxShadow !== "none"; };
        const text = (el.getAttribute("aria-label") || el.innerText || "").trim();
        return { hit: el.matches(css) && (!label || text.includes(label)), shown: visible(el) || (el.parentElement && visible(el.parentElement)), text: `${el.tagName} ${text.slice(0, 40)}` };
      }, [selector, name]);
      if (at.outside) continue;
      assert(at.shown, `the focus on ${at.text} cannot be seen`);
      if (at.hit) return;
    }
    assert.fail(`the keyboard does not reach ${selector} ${name ?? ""} on ${page.url()}`);
  }
  const press = async (selector, name) => {
    await tabTo(selector, name);
    await page.keyboard.press("Enter");
  };
  const heading = (value) => page.waitForFunction((v) => document.querySelector("main h1")?.textContent.includes(v), value);
  const closes = async (label) => {
    const dialog = page.getByRole("dialog");
    await dialog.waitFor();
    for (let i = 0; i < 25; i++) {
      await page.keyboard.press("Tab");
      assert(await page.evaluate(() => Boolean(document.activeElement.closest('[role="dialog"], dialog'))), `${label}: the focus left the dialog`);
    }
    await page.keyboard.press("Escape");
    await dialog.waitFor({ state: "hidden" });
    assert.equal(await page.evaluate(() => (document.activeElement.getAttribute("aria-label") || document.activeElement.innerText).trim()), label, "the focus returns to the button");
  };
  await press("nav.rail a", "Spending");
  await heading("Spending");
  await press("main :is(a, button)", "Personal");
  await text(page, "Add transaction");
  await press("main button", "Add transaction");
  await closes("Add transaction");
  await page.keyboard.press("Control+Home");
  await press('a[href="#/locations"]');
  await heading("Locations");
  await press('main a[href^="#/locations/1/4"]');
  await heading("Bedroom");
  await page.getByRole("button", { name: "Move for NAS" }).waitFor();
  await press("main button", "Move for NAS");
  await closes("Move for NAS");
  app.clean("the keyboard alone");
  await app.context.close();
  console.log("Keyboard: from Today to a dialog of each half and back, the focus always visible");
}

async function touch() {
  const app = await open("owner", { width: 390, height: 844, touch: true });
  const { page } = app;
  await text(page, "Machines");
  const tabs = page.locator("nav.ins-tabs");
  for (const [tab, title] of [["Activity", "Activity"], ["Wealth", "Wealth"], ["Spending", "Spending"], ["Today", "Today"]]) {
    await tabs.getByText(tab, { exact: true }).tap();
    await page.locator("main h1", { hasText: title }).waitFor();
  }
  await page.locator(".ins-sources-btn").tap();
  await page.getByRole("dialog").getByText("GitHub").first().waitFor();
  await page.getByRole("dialog").getByRole("button", { name: /close/i }).first().tap();
  await page.getByRole("dialog").waitFor({ state: "detached" });
  await tabs.getByText("Monitoring", { exact: true }).tap();
  await page.getByRole("dialog").getByRole("link", { name: "Locations" }).first().tap();
  await page.locator("main h1", { hasText: "Locations" }).waitFor();
  await page.locator('main a[href^="#/locations/1/4"]').first().tap();
  await page.locator("main h1", { hasText: "Bedroom" }).waitFor();
  await page.getByRole("button", { name: "Move for NAS" }).tap();
  await page.getByRole("dialog").getByRole("button", { name: "Cancel" }).tap();
  await page.getByRole("dialog").waitFor({ state: "hidden" });
  const wide = await page.evaluate(() => document.documentElement.scrollWidth - innerWidth);
  assert(wide <= 0, `${wide} px too wide`);
  app.clean("touch");
  await app.context.close();
  console.log("Touch at 390 px: the tabs, Source status, the Monitoring drawer, a room and its dialog");
}

/** Insights off again keeps the logins until the operator closes them; on again opens them. */
async function offAndOn() {
  const connects = (role, password) => {
    try {
      return execFileSync("psql", ["-XAtq", database(dbName, role, password), "-c", "SELECT 1"], { encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] }).trim() === "1";
    } catch {
      return false;
    }
  };
  const all = () => [connects("insights_web", secret.web), connects("insights_config", secret.config), connects("insights_collector", secret.collector)];
  await stop();
  await start({ insights: false });
  await baseAppOnly("owner", "Insights off again");
  assert.deepEqual(all(), [true, true, true], "off alone closes no login");
  for (const role of ROLES) sql(`ALTER ROLE ${role} NOLOGIN`);
  assert.deepEqual(all(), [false, false, false]);
  await stop();
  await start({ insights: true });
  assert.deepEqual(all(), [true, true, true]);
  const app = await open("owner", { hash: "#/insights/wealth" });
  await text(app.page, "S$51,010.00");
  app.clean("on again");
  await app.context.close();
  console.log("Insights off, the logins closed, and on again with the same data");
}

/** The function of docs/insights.md that empties the queue after rows were loaded with SQL, as it stands there. */
async function drainQueue() {
  const guide = fs.readFileSync(path.join(ROOT, "docs/insights.md"), "utf8");
  const block = /```bash\n(drain_queue\(\) \([\s\S]*?)```/.exec(guide)[1].replace("http://127.0.0.1:18080", origin);
  // The oldest row gets a note that the gateway would refuse, and that must stay as it is.
  sql(`INSERT INTO ledger.transaction (account, booked_on, amount, description, merchant, origin, fingerprint, note, created_at, updated_at)
       VALUES ('dbs-savings', '2026-11-02', -1, 'LOADED', 'LOADED', 'manual', 'journey-loaded', E'\\t loaded  ', now(), now())`);
  const row = () => sql("SELECT version || '|' || (updated_at > created_at) || '|' || amount || '|' || replace(note, E'\\t', '<tab>') || '|' FROM ledger.transaction WHERE fingerprint = 'journey-loaded'");
  const queued = () => Number(sql("SELECT (SELECT count(*) FROM ledger.merchant_queue) + (SELECT count(*) FROM ledger.month_queue)"));
  assert(queued() > 0, "the loaded row is queued");
  assert.equal(row(), "1|false|-1.00|<tab> loaded  |");
  const env = { PATH: process.env.PATH, HOME: dir, PENATIA_OWNER_TOKEN: tokens.owner, PENATIA_DATABASE_URL: database(dbName) };
  await promisify(execFile)("bash", ["-c", block], { env, timeout: 60_000 });
  assert.equal(queued(), 0);
  assert.match(row(), /^[2-9]\|true\|-1\.00\|<tab> loaded  \|$/);
  console.log("The guide's function empties the queue and leaves a note as it is");
}

const testbed = (args, role) =>
  runCollector("examples/testbed", args, { [role === "config" ? "PENATIA_INSIGHTS_CONFIG_DATABASE_URL" : "PENATIA_INSIGHTS_DATABASE_URL"]: database(dbName, `insights_${role}`, secret[role]) });

async function main() {
  // The lock lives as long as this session.
  lock = spawn("psql", ["-XAtq", database("postgres")], { stdio: ["pipe", "pipe", "inherit"] });
  lock.stdin.write(`SELECT pg_advisory_lock(${ROLE_LOCK}); SELECT 'locked';\n`);
  for await (const line of readline.createInterface({ input: lock.stdout })) if (line === "locked") break;
  sql(`CREATE DATABASE "${dbName}"`, "postgres");
  port = await freePort();
  origin = `http://${HOST}:${port}`;
  try {
    browser = await chromium.launch({ channel: "chrome", headless: true });
  } catch {
    browser = await chromium.launch({ headless: true });
  }

  await start({ insights: false });
  await stop();
  const b = Number(
    execFileSync("psql", ["-XAtq", "-v", "ON_ERROR_STOP=1", database(dbName), "-f", path.join(ROOT, "crates/penatia-store/tests/fixtures/places/live.sql")], { encoding: "utf8" }).trim().split("\n").pop(),
  );
  assert(Math.abs(b - Date.now()) < 60_000, `seed instant ${b}`);
  await start({ insights: false });
  await disabled(b - T);
  await stop();
  await start({ insights: true });
  assert.equal(logins(), "insights_collector=true insights_config=true insights_web=true");
  await insights();
  await money();
  await places(b);
  await access();
  await keyboard();
  await touch();
  await offAndOn();
  await drainQueue();
  await stop();
  await replay({ dir, random, sql, api, open, text, testbed, start, stop, useDatabase });
  const log = fs.readFileSync(gatewayLog, "utf8");
  for (const value of [...Object.values(tokens), ...Object.values(secret)]) assert(!log.includes(value), "a secret is in the log of the gateway");
  assert(!/module\.(js|css)/.test(log), "the log names a module file");
  console.log("PASS", shots);
}

main()
  .catch(async (e) => {
    console.error(e);
    process.exitCode = 1;
    await current?.screenshot({ path: path.join(shots, "failed.png"), fullPage: true }).catch(() => {});
  })
  .finally(async () => {
    await browser?.close();
    await stop();
    stub?.close();
    if (lock) {
      sql(ROLES.map((r) => `DO $$BEGIN IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '${r}') THEN ALTER ROLE ${r} NOLOGIN PASSWORD NULL; END IF; END$$;`).join(" "), "postgres");
      for (const name of databases) sql(`DROP DATABASE IF EXISTS "${name}" WITH (FORCE)`, "postgres");
      lock.stdin.end();
    }
  });
