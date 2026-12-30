import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { createRequire } from "node:module";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);
const { canonicalQuery, entryFileName, loadManifest } = require("./fixtures/insights/manifest.cjs");
const { personalProblems, stateProblems } = require("./fixtures/insights/coverage-rules.cjs");

const here = path.dirname(fileURLToPath(import.meta.url));
const fixtureDir = path.join(here, "fixtures", "insights");

describe("insights fixture manifest (§8.1)", () => {
  it("matches the §8.1 check value hash verbatim", () => {
    const query = canonicalQuery("/api/v1/insights/spending/work", "fixed=1&range=mtd");
    assert.equal(query, "fixed=1&range=mtd");
    const file = entryFileName({
      overlay: "base",
      role: "owner",
      method: "GET",
      path: "/api/v1/insights/spending/work",
      query,
      step: "",
    });
    assert.equal(file, "07e65c0b20112cf3953818f11c3fd72486918b1a00f1c10155da66490139f23f.json");
  });

  it("canonicalises queries with RFC 3986 percent-encoding and endpoint defaults", () => {
    assert.equal(canonicalQuery("/api/v1/insights/activity", ""), "range=30d");
    assert.equal(canonicalQuery("/api/v1/insights/spending/work", ""), "fixed=1&range=mtd");
    assert.equal(canonicalQuery("/api/v1/insights/spending/personal", ""), "month=2026-12");
    assert.equal(canonicalQuery("/api/v1/insights/wealth", ""), "ccy=SGD&range=12m&scope=all");
    assert.equal(
      canonicalQuery("/api/v1/insights/spending/personal", "category=food_drink&month=2026-12"),
      "category=food_drink&month=2026-12",
    );
    assert.equal(
      canonicalQuery("/api/v1/insights/activity/repo", "repo=tony%2Fpenatia"),
      "range=30d&repo=tony%2Fpenatia",
    );
  });

  it("loads manifest.json, verifies every SHA-256 entry and resolves all shared write scripts", () => {
    const loader = loadManifest(fixtureDir);
    assert.equal(loader.manifest.version, 1);
    assert.ok(loader.manifest.entries.length >= 100);

    const baseWork = loader.lookup({
      overlay: "base",
      method: "GET",
      path: "/api/v1/insights/spending/work",
      query: "",
    });
    assert.equal(baseWork.entry.status, 200);
    assert.equal(baseWork.entry.file, "07e65c0b20112cf3953818f11c3fd72486918b1a00f1c10155da66490139f23f.json");

    // Verify all 9 §8.5 shared write scripts have their expected manifest entries
    for (const [overlay, method, reqPath, query, step] of [
      ["base", "POST", "/api/v1/insights/ledger/transactions", "", "a09-success/002"],
      ["base", "POST", "/api/v1/insights/ledger/transactions", "", "retry-add/003"],
      ["base", "PATCH", "/api/v1/insights/ledger/transactions/108", "", "a10-success/002"],
      ["base", "POST", "/api/v1/insights/ledger/transactions/93/category", "", "a11-success/003"],
      ["base", "POST", "/api/v1/insights/ledger/transactions/116/duplicate", "", "a12-success/002"],
      ["base", "PUT", "/api/v1/insights/ledger/subscriptions/SIMPLY%20FITNESS", "month=2026-12", "a13-success/002"],
      [
        "base",
        "POST",
        "/api/v1/insights/ledger/imports/preview",
        "account=dbs-savings&name=dbs-savings-dec-clean.csv&period_from=2026-12-24&period_to=2026-12-28",
        "a15-success/002",
      ],
      ["base", "POST", "/api/v1/insights/wealth/balances", "", "a17-success/002"],
      ["partial-qqq", "POST", "/api/v1/insights/wealth/prices", "", "a18-success/002"],
    ]) {
      const hit = loader.lookup({ overlay, method, path: reqPath, query, step });
      assert.ok(hit.entry.status >= 200 && hit.entry.status < 300, `${overlay} ${step}`);
    }

    // Strict lookup must throw on unknown key with zero fallback
    assert.throws(
      () => loader.lookup({ overlay: "does-not-exist", method: "GET", path: "/api/v1/insights/today" }),
      /Missing fixture manifest entry/,
    );
  });
});

describe("join with the answers the gateway's own tests record (§8.1)", () => {
  it("uses every recorded answer to a request both trees hold, and holds every shared script read", () => {
    const goldenDir = path.join(here, "../../crates/penatia-app-http/tests/golden/insights");
    const key = (e) => JSON.stringify([e.overlay, e.role, e.method, e.path, e.query, e.step]);
    const web = new Map(loadManifest(fixtureDir).manifest.entries.map((e) => [key(e), e]));
    const read = (dir, file) => JSON.parse(fs.readFileSync(path.join(dir, "bodies", file), "utf8"));
    const golden = JSON.parse(fs.readFileSync(path.join(goldenDir, "manifest.json"), "utf8")).entries;
    assert.equal(golden.filter((e) => e.step && web.has(key(e))).length, 18, "the 18 shared reads of §8.5");
    let joined = 0;
    for (const entry of golden) {
      const mine = web.get(key(entry));
      if (!mine) continue;
      joined += 1;
      assert.equal(mine.status, entry.status, key(entry));
      assert.deepEqual(read(fixtureDir, mine.file), read(goldenDir, entry.file), key(entry));
    }
    assert.ok(joined >= 88, `${joined} joined`);
  });
});

describe("coverage rules of the recorded ledger states (§§2.2-2.3)", () => {
  const loader = loadManifest(fixtureDir);
  const PERSONAL = "/api/v1/insights/spending/personal";
  const reads = (path_) => loader.manifest.entries.filter((e) => e.method === "GET" && e.status === 200 && e.path === path_);
  const has = (e) => loader.manifest.entries.some((o) => o.overlay === e.overlay && o.step === e.step && o.path === PERSONAL && o.query === "month=2026-12");
  const stateOf = (overlay, step = "") => {
    const read = (path_, query = "", from = { overlay, step }) => loader.lookup({ ...from, method: "GET", path: path_, query }).body;
    // An overlay that leaves the ledger alone records no Personal body of its own.
    return {
      sources: read("/api/v1/insights/sources"),
      today: read("/api/v1/insights/today"),
      personal: read(PERSONAL, "month=2026-12", has({ overlay, step }) ? undefined : { overlay: "base", step: "" }),
    };
  };

  it("holds for every recorded Personal body and every state", () => {
    const personal = reads(PERSONAL);
    const today = reads("/api/v1/insights/today");
    assert.ok(personal.length >= 40 && today.length >= 40, `${personal.length} and ${today.length} bodies`);
    for (const e of personal) assert.deepEqual(personalProblems(loader.lookup(e).body), [], `${e.overlay} ${e.step} ${e.query}`);
    for (const e of today) assert.deepEqual(stateProblems(stateOf(e.overlay, e.step)), [], `${e.overlay} ${e.step}`);
  });

  it("lists the same months and accounts in every month of one state", () => {
    const states = new Map();
    for (const e of reads(PERSONAL)) {
      const { months, accounts } = loader.lookup(e).body;
      const key = `${e.overlay} ${e.step}`;
      if (states.has(key)) assert.deepEqual({ months, accounts }, states.get(key), `${key} ${e.query}`);
      states.set(key, { months, accounts });
    }
    // Pinned by hand from §8.9: one batch for 1-30 November on an otherwise empty ledger.
    assert.deepEqual(states.get("empty-month "), { months: ["2026-12", "2026-11"], accounts: ["dbs-savings"] });
  });

  it("has the dates and unknown days the contract gives, pinned by hand", () => {
    const range = (from, to) => [{ from: `2026-12-${from}`, to: `2026-12-${to}` }];
    const days = (from, to) => Array.from({ length: to - from + 1 }, (_, k) => from + k);
    for (const [overlay, step, ranges, through, status, coveredThrough, unknown] of [
      ["base", "", range("01", "26"), "2026-12-26", "current", "2026-12-26", [27, 28]],
      ["base", "browser-state-dirty", range("01", "26"), "2026-12-26", "current", "2026-12-26", [27, 28]],
      ["base", "browser-state-a09", range("01", "26"), "2026-12-26", "current", "2026-12-26", [27]],
      ["base", "browser-state-a15", range("01", "28"), "2026-12-28", "current", "2026-12-28", []],
      ["base", "browser-state-drift", range("01", "28"), "2026-12-28", "current", "2026-12-28", []],
      ["no-csv", "", [], null, "not_configured", null, days(1, 28)],
      ["no-csv", "browser-state-empty-clean", range("24", "28"), null, "partial", "2026-12-28", days(1, 23)],
      ["no-csv", "browser-state-empty-dirty", [], null, "partial", null, days(1, 28)],
      ["empty-month", "", [], null, "partial", "2026-11-30", days(1, 28)],
    ]) {
      const { sources, today, personal } = stateOf(overlay, step);
      const ledger = sources.sources.find((s) => s.id === "dbs_csv");
      assert.deepEqual(
        [personal.coverage.ranges, personal.coverage.through, ledger.status, ledger.covered_through, today.personal.daily.values.flatMap((v, k) => (v === null ? [k + 1] : []))],
        [ranges, through, status, coveredThrough, unknown],
        `${overlay} ${step}`,
      );
    }
  });

  it("fails for a state that contradicts the rules", () => {
    const broken = (overlay, step, change) => {
      const state = stateOf(overlay, step);
      const ledgers = [state.sources, state.today, state.personal].map((r) => r.sources.find((s) => s.id === "dbs_csv"));
      change(state, (patch) => ledgers.forEach((l) => Object.assign(l, patch)));
      return stateProblems(state).join("; ");
    };
    const DIRTY = ["base", "browser-state-dirty"];
    const LATE = ["no-csv", "browser-state-empty-clean"];
    for (const [state, change, message] of [
      [DIRTY, (s) => { s.today.personal.daily.values[26] = "23.00"; }, /2026-12-27 is 23.00, must be null/],
      [DIRTY, (s) => { s.today.personal.daily.values[25] = null; }, /2026-12-26 is null, must be 192.85/],
      [DIRTY, (s) => { s.personal.coverage.through = "2026-12-28"; }, /through is 2026-12-28, the verified prefix ends 2026-12-26/],
      [DIRTY, (s) => { s.personal.summary.income = "7200.00"; }, /income is stated/],
      [DIRTY, (s, ledger) => ledger({ covered_through: "2026-12-28" }), /covered_through is 2026-12-28, the latest verified day is 2026-12-26/],
      [LATE, (s, ledger) => ledger({ covered_through: null }), /covered_through is null, the latest verified day is 2026-12-28/],
      [LATE, (s, ledger) => ledger({ status: "current", flags: [] }), /must be partial/],
      [LATE, (s) => { s.today.sources.find((x) => x.id === "dbs_csv").covered_through = null; }, /Today and Sources disagree/],
      [LATE, (s) => { s.sources.issues = []; }, /import:dbs_csv is not an issue/],
      [DIRTY, (s) => { s.personal.months = ["2026-11", "2026-10"]; }, /must be distinct, newest first and hold 2026-12/],
      [DIRTY, (s) => { s.personal.accounts = []; }, /accounts \[\] must be \[dbs-savings\]/],
      [["rows-only-alias", ""], (s) => { s.personal.coverage.ranges = [{ from: "2026-12-01", to: "2026-12-26" }]; }, /ocbc-card has no verified period/],
    ]) {
      assert.match(broken(...state, change), message);
    }
    // Two accounts without a common verified day (CONTRACT.md 2.3): DBS is verified in October, the other one only before.
    const shared = loader.lookup({ overlay: "empty-month", method: "GET", path: PERSONAL, query: "month=2026-10" }).body;
    const two = (through, months, other = { through: null, rows_only: false }) => personalProblems({
      ...shared,
      months,
      accounts: ["dbs-savings", "ocbc-card"],
      coverage: { ...shared.coverage, accounts: [{ account: "dbs-savings", through, rows_only: false }, { account: "ocbc-card", ...other }] },
    });
    const [WITH, WITHOUT] = [["2026-12", "2026-11", "2026-10"], ["2026-12", "2026-11"]];
    assert.deepEqual(two("2026-10-31", WITH), []);
    assert.match(two("2026-10-31", WITHOUT).join("; "), /2026-10 is missing from months/);
    // Without a prefix the body does not say whether a period touches the month, so neither list is a contradiction.
    assert.deepEqual([two(null, WITH), two(null, WITHOUT)], [[], []]);
    const october = loader.lookup({ overlay: "empty-month", method: "GET", path: PERSONAL, query: "month=2026-10" }).body;
    assert.match(personalProblems({ ...october, months: ["2026-12", "2026-11", "2026-10"] }).join("; "), /2026-10 is in months, but has no rows/);
  });
});
