// Provider stubs for journey.cjs, on loopback only. Every day asked for has the same made-up figures: US$4.75 at
// Anthropic, US$1.00 at OpenAI, US$0.40 at OpenRouter, US$1.02 at AWS and 1.30 SGD for one USD. The answers have the
// shapes of crates/penatia-insights-collector/tests/fixtures. GitHub has one commit, one merged pull request, one
// review and one workflow run, all on 27 December 2026.
const http = require("node:http");
const { once } = require("node:events");

const DAY = 86_400_000;
const daysBetween = (from, to) => {
  const out = [];
  for (let at = Date.parse(from); at < Date.parse(to); at += DAY) out.push(new Date(at));
  return out;
};
const iso = (date) => `${date.toISOString().slice(0, 19)}Z`;
const dayOf = (date) => date.toISOString().slice(0, 10);

const REPO = "fixture/penatia";
const SHA = "1".repeat(40);
const PULL = 101;
const RUN = 7300000000;

/** `planted` stands in fields that the collector must not store: links, bodies and names. */
async function startStub({ key, planted = "planted" }) {
  // `fail` is the status of every Anthropic answer; `secondPage` that of the second page of OpenAI's costs.
  const stub = { requests: [], refused: [], fail: 0, secondPage: 0 };
  const bad = `https://user:${planted}@evil.example/x?token=${planted}#${planted}`;

  function github(path, query) {
    const inside = (from, to) => (from ?? "") <= "2026-12-27T23" && (to ?? "9") >= "2026-12-27";
    if (path !== "" && Number(query.get("page") ?? 1) > 1) return path === "/actions/runs" ? { total_count: 1, workflow_runs: [] } : [];
    const commit = { sha: SHA, html_url: bad, commit: { message: planted, author: { date: "2026-12-27T11:30:00Z", email: planted }, committer: { date: "2026-12-27T11:30:00Z" } } };
    const pull = { number: PULL, node_id: "PR_kwDOFixture101", title: "Journey pull request", state: "closed", created_at: "2026-12-27T10:00:00Z", updated_at: "2026-12-27T15:00:00Z", closed_at: "2026-12-27T15:00:00Z", merged_at: "2026-12-27T15:00:00Z", html_url: bad, body: planted };
    switch (path) {
      case "/commits":
        return inside(query.get("since"), query.get("until")) ? [commit] : [];
      case `/commits/${SHA}`:
        return { ...commit, stats: { additions: 37, deletions: 11, total: 48 } };
      case "/pulls":
        return [pull];
      case `/pulls/${PULL}`:
        return pull;
      case `/pulls/${PULL}/reviews`:
        return [{ id: 9000101, user: { login: "fixture" }, state: "APPROVED", submitted_at: "2026-12-27T14:10:00Z", html_url: bad, body: planted }];
      case "/actions/runs": {
        const [from, to] = (query.get("created") ?? "..").split("..");
        const runs = inside(from, to && `${to}T24`) ? [{ id: RUN, run_number: 41000, name: "web", display_title: "web", conclusion: "success", html_url: bad, run_started_at: "2026-12-27T05:56:48Z", updated_at: "2026-12-27T06:00:00Z" }] : [];
        return { total_count: runs.length, workflow_runs: runs };
      }
    }
  }

  function costs(url) {
    const days = daysBetween(new Date(url.searchParams.get("start_time") * 1000), new Date(url.searchParams.get("end_time") * 1000));
    const page = (result) => ({ data: days.map((d) => ({ start_time: d.getTime() / 1000, results: result })), has_more: false, next_page: null });
    if (url.pathname.endsWith("/completions")) return page([{ model: "gpt-5", input_tokens: 1000, output_tokens: 500 }]);
    if (url.pathname.endsWith("/embeddings")) return page([{ model: "text-embedding-3", input_tokens: 100 }]);
    const whole = page([{ amount: { value: "1.00", currency: "usd" }, line_item: "gpt-5, input" }]);
    return stub.secondPage && !url.searchParams.get("page") ? { ...whole, has_more: true, next_page: "page-2" } : whole;
  }

  /** The answer of one provider, or a status when it refuses. */
  function answer(req, url, body) {
    const { pathname, searchParams } = url;
    const bearer = req.headers.authorization === `Bearer ${key}`;
    if (pathname.startsWith(`/repos/${REPO}/`)) return bearer ? (github(pathname.slice(`/repos/${REPO}`.length), searchParams) ?? 404) : 401;
    if (pathname === "/v1/organization/costs" || /^\/v1\/organization\/usage\/(completions|embeddings)$/.test(pathname)) {
      if (!bearer) return 401;
      return searchParams.get("page") && stub.secondPage ? stub.secondPage : costs(url);
    }
    if (pathname === "/api/v1/activity") {
      if (!bearer) return 401;
      return { data: daysBetween("2026-11-28", "2026-12-28").map((d) => ({ date: dayOf(d), model: "deepseek-chat", usage: 0.4, prompt_tokens: 1000, completion_tokens: 500 })) };
    }
    const report = /^\/v1\/organizations\/(cost_report|usage_report\/messages)$/.exec(pathname);
    if (report) {
      if (req.headers["x-api-key"] !== key) return 401;
      if (stub.fail) return stub.fail;
      const result =
        report[1] === "cost_report"
          ? { amount: "475", currency: "USD", model: "claude-opus" }
          : { model: "claude-opus", uncached_input_tokens: 1000, cache_read_input_tokens: 0, output_tokens: 500, cache_creation: { ephemeral_5m_input_tokens: 0, ephemeral_1h_input_tokens: 0 } };
      const data = daysBetween(searchParams.get("starting_at"), searchParams.get("ending_at")).map((d) => ({ starting_at: iso(d), ending_at: iso(new Date(d.getTime() + DAY)), results: [result] }));
      return { data, has_more: false, next_page: null };
    }
    if (pathname === "/" && req.method === "POST") {
      if (!/^AWS4-HMAC-SHA256 Credential=AKIDJOURNEY\//.test(req.headers.authorization ?? "")) return 401;
      const { Start, End } = JSON.parse(body).TimePeriod;
      return {
        ResultsByTime: daysBetween(Start, End).map((d) => ({
          TimePeriod: { Start: dayOf(d), End: dayOf(new Date(d.getTime() + DAY)) },
          Estimated: true,
          Groups: [{ Keys: ["Lightsail"], Metrics: { UnblendedCost: { Amount: "1.02", Unit: "USD" }, UsageQuantity: { Amount: "24", Unit: "hours" } } }],
        })),
      };
    }
    const rates = /^\/v1\/(\d{4}-\d\d-\d\d)\.\.(\d{4}-\d\d-\d\d)$/.exec(pathname);
    if (rates) {
      const days = daysBetween(rates[1], new Date(Date.parse(rates[2]) + DAY));
      return { base: "USD", start_date: rates[1], end_date: rates[2], rates: Object.fromEntries(days.map((d) => [dayOf(d), { SGD: 1.3 }])) };
    }
    const quote = { "/v8/finance/chart/D05.SI": ["SGD", 28800, 1798102800, 60.84], "/v8/finance/chart/QQQ": ["USD", -18000, 1798146000, 677.26] }[pathname];
    if (quote) {
      const [currency, gmtoffset, at, close] = quote;
      return { chart: { result: [{ meta: { currency, symbol: pathname.split("/").pop(), gmtoffset }, timestamp: [at], indicators: { quote: [{ close: [close] }] } }], error: null } };
    }
    if (pathname === "/api/v3/simple/price") return { ethereum: { usd: 1522.92 } };
    return 404;
  }

  const server = http.createServer(async (req, res) => {
    const url = new URL(req.url, "http://stub");
    stub.requests.push(url.pathname);
    let body = "";
    for await (const chunk of req) body += chunk;
    let result = answer(req, url, body);
    if (typeof result === "number") {
      if (result !== stub.fail && result !== stub.secondPage) stub.refused.push(`${result} ${req.method} ${req.url}`);
      res.statusCode = result;
      result = { error: { message: `refused key ${key} at ${bad}` } };
    }
    res.setHeader("Content-Type", "application/json");
    res.end(JSON.stringify(result));
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return Object.assign(stub, { url: `http://127.0.0.1:${server.address().port}`, close: () => server.close() });
}

module.exports = { startStub, REPO, PULL, RUN };
