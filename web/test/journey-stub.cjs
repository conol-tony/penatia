// Provider stubs for journey.cjs, on loopback only: Anthropic cost and usage, and Frankfurter rates.
// Every day asked for has the same made-up figures: US$4.75 a day and 1.30 SGD for one USD.
const http = require("node:http");
const { once } = require("node:events");

const daysBetween = (from, to) => {
  const out = [];
  for (let at = Date.parse(from); at < Date.parse(to); at += 86_400_000) out.push(new Date(at));
  return out;
};
const iso = (date) => `${date.toISOString().slice(0, 19)}Z`;

async function startStub({ key }) {
  const stub = { requests: [], refused: [], fail: 0 };
  const server = http.createServer((req, res) => {
    const url = new URL(req.url, "http://stub");
    stub.requests.push(url.pathname);
    const answer = (status, body) => {
      res.writeHead(status, { "Content-Type": "application/json" });
      res.end(JSON.stringify(body));
    };
    const rates = /^\/v1\/(\d{4}-\d\d-\d\d)\.\.(\d{4}-\d\d-\d\d)$/.exec(url.pathname);
    if (rates) {
      const days = daysBetween(rates[1], new Date(Date.parse(rates[2]) + 86_400_000));
      return answer(200, { base: "USD", start_date: rates[1], end_date: rates[2], rates: Object.fromEntries(days.map((d) => [d.toISOString().slice(0, 10), { SGD: 1.3 }])) });
    }
    const report = /^\/v1\/organizations\/(cost_report|usage_report\/messages)$/.exec(url.pathname);
    if (!report) {
      stub.refused.push(req.url);
      return answer(404, {});
    }
    if (req.headers["x-api-key"] !== key) {
      stub.refused.push(`key of ${req.url}`);
      return answer(401, {});
    }
    if (stub.fail) return answer(stub.fail, { error: { message: `invalid key ${key}` } });
    const result =
      report[1] === "cost_report"
        ? { amount: "475", currency: "USD", model: "claude-opus" }
        : { model: "claude-opus", uncached_input_tokens: 1000, cache_read_input_tokens: 0, output_tokens: 500, cache_creation: { ephemeral_5m_input_tokens: 0, ephemeral_1h_input_tokens: 0 } };
    const data = daysBetween(url.searchParams.get("starting_at"), url.searchParams.get("ending_at")).map((d) => ({
      starting_at: iso(d),
      ending_at: iso(new Date(d.getTime() + 86_400_000)),
      results: [result],
    }));
    return answer(200, { data, has_more: false, next_page: null });
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return Object.assign(stub, { url: `http://127.0.0.1:${server.address().port}`, close: () => server.close() });
}

module.exports = { startStub };
