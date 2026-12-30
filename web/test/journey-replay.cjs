// The part of journey.cjs that replays every source at its slot before the fixture instant T (CONTRACT.md §8.2), in
// databases of its own, and reads the result through the gateway. The figures are those of journey-stub.cjs.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { startStub, REPO, PULL, RUN } = require("./journey-stub.cjs");

const T = "2026-12-28T01:12:00Z";
const SLOTS = {
  github: "2026-12-28T01:05:00Z",
  anthropic: "2026-12-28T01:02:00Z",
  openai: "2026-12-28T01:02:00Z",
  openrouter: "2026-12-28T01:00:00Z",
  aws: "2026-12-28T01:00:00Z",
  fixed: "2026-12-28T00:00:00Z",
  fx: "2026-12-27T22:30:00Z",
  yahoo: "2026-12-27T23:00:00Z",
  coingecko: "2026-12-27T23:00:00Z",
};
const PULL_URL = `https://github.com/${REPO}/pull/${PULL}`;
const RUN_URL = `https://github.com/${REPO}/actions/runs/${RUN}`;

/** Every source on, the holdings of CONTRACT.md §8.6 and one that only gets prices by hand. */
function configuration(dir, key) {
  const secret = path.join(dir, "replay-key");
  const aws = path.join(dir, "replay-aws");
  fs.writeFileSync(secret, key, { mode: 0o600 });
  fs.writeFileSync(aws, `access_key_id = AKIDJOURNEY\nsecret_access_key = ${key}\n`, { mode: 0o600 });
  const holding = (id, account, name, kind, ccy, liquid, sort, opened, source) => `
[[holding]]
id = "${id}"
account_id = "${account}"
name = "${name}"
class = "${kind}"
ccy = "${ccy}"
liquid = ${liquid}
kind = "${source ? "market" : "manual"}"
${source ? `symbol = "${source[1]}"\nprice_source = "${source[0]}"\n` : ""}sort = ${sort}
opened_on = "${opened}"
`;
  const position = (id, from, quantity, cost) => `
[[position]]
holding_id = "${id}"
as_of = "${from}"
quantity = "${quantity}"
cost_total = "${cost}"
`;
  const open = "2025-12-23";
  const file = path.join(dir, "replay.toml");
  fs.writeFileSync(
    file,
    `local_utc_offset = "+08:00"
[github]
enabled = true
actor = "fixture"
pinned_repos = ["${REPO}"]
[[github.owner]]
login = "fixture"
token_file = "${secret}"
repos = ["penatia"]
${["anthropic", "openai", "openrouter"].map((id) => `[${id}]\nenabled = true\ntoken_file = "${secret}"\n`).join("")}[aws]
enabled = true
credentials_file = "${aws}"
region = "us-east-1"
[fixed]
enabled = true
[fx]
enabled = true
[yahoo]
enabled = true
[coingecko]
enabled = true
[[bill]]
id = "journey-plan"
name = "Journey plan"
starts_on = "2026-01-01"
amount = "10.00"
ccy = "USD"
interval = "monthly"
day_of_month = 1
${["bank", "broker", "wallet", "cpf", "property"].map((id, i) => `[[account]]\nid = "${id}"\nname = "Journey ${id}"\nsort = ${i + 1}\n`).join("")}` +
      holding("sgd", "bank", "SGD cash", "cash", "SGD", true, 1, open) +
      holding("usd", "broker", "USD cash", "cash", "USD", true, 2, open) +
      holding("dbs", "broker", "DBS", "equities", "SGD", true, 3, open, ["yahoo", "D05.SI"]) +
      holding("qqq", "broker", "QQQ", "equities", "USD", true, 4, open, ["yahoo", "QQQ"]) +
      holding("eth", "wallet", "ETH", "crypto", "USD", true, 5, open, ["coingecko", "ethereum"]) +
      holding("cpf", "cpf", "CPF", "cpf", "SGD", false, 6, open) +
      holding("prop", "property", "Home equity", "property", "SGD", false, 7, open) +
      holding("manual-test", "broker", "Manual test", "equities", "SGD", true, 8, "2026-12-01", ["manual", "TESTPRICE"]) +
      position("dbs", open, "300", "12360.00") +
      position("qqq", open, "13", "6475.30") +
      position("eth", open, "13.3", "24100.00") +
      position("manual-test", "2026-12-01", "1", "8.00"),
  );
  return file;
}

/**
 * `h` holds what journey.cjs has: `dir`, `random`, `sql`, `api`, `open`, `text`, `testbed(args, role)`, `start`, `stop`,
 * and `useDatabase(name, template)`, which makes a database and lets all of these work on it.
 */
async function replay(h) {
  const key = `test-only-${h.random()}`;
  const planted = `planted-${h.random()}`;
  const stub = await startStub({ key, planted });
  const config = configuration(h.dir, key);
  const collect = (source, at = SLOTS[source]) =>
    h.testbed(["collect", "--config", config, "--source", source, "--at", at, "--evaluate-at", T, ...(source === "fixed" ? [] : [`--${source}-url`, stub.url])], "collector");
  try {
    h.useDatabase("replay");
    await h.start({ insights: true });
    await h.stop();
    await h.testbed(["sync-config", "--config", config, "--at", "2025-12-01T00:00:00Z"], "config");
    h.useDatabase("failed", "replay");
    await failures(h, stub, collect);

    h.useDatabase("replay", null);
    await h.testbed(["replay-fixed", "--from", "2026-01-01", "--to", "2026-12-28"], "collector");
    for (const [source, at] of Object.entries(SLOTS)) {
      const { stdout } = await collect(source);
      assert.match(stdout, new RegExp(`age_s=Some\\(${(Date.parse(T) - Date.parse(at)) / 1000}\\)`), source);
    }
    assert.deepEqual(stub.refused, [], "requests the stub refused");
    await positive(h);

    const tables = h.sql("SELECT schemaname || '.' || tablename FROM pg_tables WHERE schemaname IN ('activity', 'ledger', 'wealth')").split("\n");
    const holds = (word) => h.sql(`SELECT count(*) FROM (${tables.map((t) => `SELECT x::text AS line FROM ${t} x`).join(" UNION ALL ")}) l WHERE position('${word}' IN line) > 0`);
    assert.equal(holds(PULL_URL), "1", "the search finds what is stored");
    for (const word of [key, planted, "evil.example", "AKIDJOURNEY", stub.url]) assert.equal(holds(word), "0", "a secret or a provider's address is stored");
  } finally {
    stub.close();
  }
}

async function positive(h) {
  assert.equal(
    h.sql("SELECT string_agg(to_char(day, 'MM-DD') || '=' || value || (fetched_at = day::timestamp AT TIME ZONE 'UTC')::text, ' ' ORDER BY day) FROM activity.observation WHERE source = 'fixed' AND metric = 'cost'"),
    Array.from({ length: 12 }, (_, i) => `${String(i + 1).padStart(2, "0")}-01=10.00true`).join(" "),
    "every charge of the plan, posted on its day",
  );
  assert.equal(
    h.sql(`SELECT string_agg(subject || ' ' || day || ' ' || trim_scale(value), ', ' ORDER BY subject COLLATE "C") FROM (
      SELECT DISTINCT ON (subject) subject, day, value FROM wealth.valuation WHERE subject LIKE 'px:%' ORDER BY subject, day DESC) v`),
    "px:D05.SI 2026-12-24 60.84, px:QQQ 2026-12-24 677.26, px:ethereum 2026-12-28 1522.92",
    "each price stands on the day its market gave it",
  );
  await h.start({ insights: true });
  const { sources } = await h.api("insights/sources");
  const collected = sources.filter((s) => SLOTS[s.id]);
  assert.deepEqual(
    collected.map((s) => [s.id, s.last_success_at, s.last_attempt_at, s.last_failure_at, s.error]).sort(),
    Object.entries(SLOTS).map(([id, at]) => [id, Date.parse(at), Date.parse(at), null, null]).sort(),
  );

  const day = await h.api("insights/activity/day?day=2026-12-27");
  assert.deepEqual([day.state, day.commits, day.reviews, day.ci_passed, day.ci_failed, day.lists_complete], ["complete", 1, 1, 1, 0, true]);
  assert.deepEqual([day.pull_requests.map((p) => p.url), day.runs.map((r) => r.url)], [[PULL_URL], [RUN_URL]]);

  const app = await h.open("owner", { hash: "#/insights/activity?day=2026-12-27" });
  await h.text(app.page, "Journey pull request");
  await app.page.getByText("Journey pull request").first().click();
  const link = app.page.locator(`a[href="${PULL_URL}"]`).first();
  await link.waitFor();
  assert.match(await link.getAttribute("rel"), /noreferrer/);
  const links = await app.page.locator('main a[href^="http"], [role="dialog"] a[href^="http"]').evaluateAll((all) => all.map((a) => a.href));
  assert.deepEqual([...new Set(links)].filter((href) => href !== PULL_URL && href !== RUN_URL), [], "the page links only to the canonical addresses");
  // The dialog states how old each answer is by the clock of today.
  await app.page.keyboard.press("Escape");
  await app.page.evaluate(() => { location.hash = "#/insights"; });
  await app.page.locator(".ins-sources-btn").click();
  const dialog = app.page.getByRole("dialog");
  for (const name of ["GitHub", "Anthropic", "OpenAI", "OpenRouter", "AWS", "Fixed bills", "USD / SGD", "Yahoo Finance", "CoinGecko"]) await dialog.getByText(name, { exact: true }).first().waitFor();
  app.clean("the replayed sources");
  await app.context.close();
  await h.stop();
  console.log("Replay: nine sources at their slots, one day of facts, canonical links, no secret stored");
}

/** One source never ran, one lost its second page, one was refused; the others are whole. */
async function failures(h, stub, collect) {
  await collect("fx");
  await collect("openrouter");
  stub.secondPage = 500;
  await assert.rejects(collect("openai"), /failed/);
  stub.secondPage = 0;
  stub.fail = 401;
  await assert.rejects(collect("anthropic"), /failed/);
  stub.fail = 0;
  for (const source of ["openai", "anthropic", "aws"]) {
    assert.equal(h.sql(`SELECT (SELECT count(*) FROM activity.observation WHERE source = '${source}') + (SELECT count(*) FROM activity.coverage WHERE source = '${source}')`), "0", `${source} stored a part of a failed run`);
  }
  await h.start({ insights: true });
  const { sources } = await h.api("insights/sources");
  const of = (id) => sources.find((s) => s.id === id);
  assert.deepEqual([of("aws").last_attempt_at, of("aws").last_success_at, of("aws").error], [null, null, null], "aws never ran");
  assert.deepEqual([of("openai").last_success_at, of("openai").last_failure_at, of("openai").error?.kind], [null, Date.parse(SLOTS.openai), "upstream"], JSON.stringify(of("openai")));
  assert.deepEqual([of("anthropic").last_success_at, of("anthropic").last_failure_at, of("anthropic").error?.kind], [null, Date.parse(SLOTS.anthropic), "auth"], JSON.stringify(of("anthropic")));
  assert.equal(of("openrouter").last_success_at, Date.parse(SLOTS.openrouter));
  const work = await h.api("insights/spending/work?range=mtd&fixed=1");
  const spent = (id) => work.providers.find((p) => p.id === id)?.spent;
  assert.deepEqual([spent("openai") ?? null, spent("anthropic") ?? null, spent("aws") ?? null], [null, null, null], "an unmeasured provider has no amount");
  await h.stop();
  // The refusal is over: the next run is whole.
  await collect("anthropic");
  assert.equal(h.sql("SELECT last_failure_at IS NULL AND last_success_at IS NOT NULL FROM activity.source WHERE id = 'anthropic'"), "t");
  console.log("Replay: a source that never ran, a lost second page and a refused key leave no part behind");
}

module.exports = { replay };
