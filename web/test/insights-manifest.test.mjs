import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { createRequire } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);
const { canonicalQuery, entryFileName, loadManifest } = require("./fixtures/insights/manifest.cjs");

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
