import test from "node:test";
import assert from "node:assert/strict";

import {
  claimsInsightsHash,
  parseInsightsRoute,
  serializeInsightsRoute,
  validateEventUrl,
} from "../src/insights/routes.ts";
import {
  centsToMoney,
  formatMoney,
  formatMoneyAxis,
  formatPercent,
  formatQuantity,
  formatRate,
  formatShare,
  formatSignedPercentString,
  formatUnitPrice,
  formatUsage,
  looksLikeAmount,
  MASK,
  matchesSearch,
  parseMoneyCents,
  parseUserMoneyInput,
  parseUserPriceInput,
  spokenText,
  sumMoneyCents,
  TRUE_MINUS,
} from "../src/insights/money.ts";
import {
  addDays,
  daysBetween,
  daysInMonth,
  daysOutside,
  formatDayFull,
  formatDayLong,
  formatDayRange,
  formatDayShort,
  formatDuration,
  formatOffsetLabel,
  formatTimeInOffset,
  isValidDay,
  mondayIndex,
  prevMonth,
} from "../src/insights/dates.ts";
import {
  buildBrowserIssues,
  canClaimNothingNeedsYou,
  combineUnifiedIssues,
  dayStateMark,
  deviceClimateStale,
  evaluateDeviceIssue,
  formatAttentionItem,
  formatCoverageQualifications,
  formatSourceStatus,
  latestReview,
  latestSourceStatus,
  mergeAttentionItems,
} from "../src/insights/issues.ts";
import { findDuplicatePair, findTransaction } from "../src/insights/dialogs/outcome.ts";
import { createRequire } from "node:module";
const require = createRequire(import.meta.url);
const { canonicalQuery } = require("./fixtures/insights/manifest.cjs");
import {
  deviceHref,
  isValidOverviewScope,
  LOCATIONS_HREF,
  OVERVIEW_RESUME_KEY,
  placeLinkForDevice,
  readOverviewResumeHref,
  roomHref,
  siteDirectHref,
  siteHref,
  UNASSIGNED_HREF,
} from "../src/insights/placeLinks.ts";
import {
  buildHeatmapGrid,
  heatmapIntensity,
  monthTickIndices,
  niceTicks,
  regularTicks,
} from "../src/insights/charts/scale.ts";

test("routes: claims, round-trips, defaults, and normalization", () => {
  assert.equal(claimsInsightsHash("#/insights"), true);
  assert.equal(claimsInsightsHash("#/insights/activity?range=7d"), true);
  assert.equal(claimsInsightsHash("#/insights/spending/work"), true);
  assert.equal(claimsInsightsHash("#/devices"), false);
  assert.equal(claimsInsightsHash("#/locations"), false);
  assert.equal(claimsInsightsHash("#/"), false);
  assert.equal(claimsInsightsHash(""), false);

  // Today default and stripping unknown keys
  const t = parseInsightsRoute("#/insights?foo=bar");
  assert.deepEqual(t.route, { view: "today" });
  assert.equal(t.normalizedHash, "#/insights");
  assert.equal(t.changed, true);

  // Spending redirect respects defaultSegment
  assert.equal(parseInsightsRoute("#/insights/spending").normalizedHash, "#/insights/spending/work?range=mtd");
  assert.equal(
    parseInsightsRoute("#/insights/spending", { defaultSegment: "personal" }).normalizedHash,
    "#/insights/spending/personal",
  );

  // Activity round-trip & invalid normalization
  const act = parseInsightsRoute("#/insights/activity?range=7d&repo=fixture%2Fpenatia&day=2026-12-28&focus=events");
  assert.equal(act.changed, false);
  assert.equal(serializeInsightsRoute(act.route), "#/insights/activity?range=7d&repo=fixture%2Fpenatia&day=2026-12-28&focus=events");

  const actBad = parseInsightsRoute("#/insights/activity?range=999d&day=2026-02-30&focus=events&bogus=1");
  assert.deepEqual(actBad.route, { view: "activity", range: "30d", repo: "", day: null, focus: null });
  assert.equal(actBad.normalizedHash, "#/insights/activity?range=30d");
  assert.equal(actBad.changed, true);

  // Work round-trip & fixed=0
  const work = parseInsightsRoute("#/insights/spending/work?range=30d&provider=aws&fixed=0");
  assert.equal(work.changed, false);
  assert.deepEqual(work.route, { view: "work", range: "30d", provider: "aws", fixed: false });

  const workBad = parseInsightsRoute("#/insights/spending/work?range=28d&fixed=1");
  assert.deepEqual(workBad.route, { view: "work", range: "mtd", provider: "", fixed: true });
  assert.equal(workBad.normalizedHash, "#/insights/spending/work?range=mtd");

  // Personal round-trip & invalid month
  const pers = parseInsightsRoute("#/insights/spending/personal?month=2026-12&category=Dining&all=1&focus=review");
  assert.equal(pers.changed, false);
  const persBad = parseInsightsRoute("#/insights/spending/personal?month=2026-13&all=0&focus=other");
  assert.deepEqual(persBad.route, { view: "personal", month: null, category: "", all: false, focus: null });

  // Wealth round-trip & normalization
  const wealth = parseInsightsRoute("#/insights/wealth?range=90d&ccy=USD&scope=liquid&holding=qqq");
  assert.equal(wealth.changed, false);
  const wealthBad = parseInsightsRoute("#/insights/wealth?range=5y&ccy=EUR&scope=all");
  assert.equal(wealthBad.normalizedHash, "#/insights/wealth?range=12m&ccy=SGD");
});

test("routes: canonical GitHub event URL validation rejects every invalid form", () => {
  // Valid PR and CI run
  assert.equal(
    validateEventUrl("https://github.com/fixture/penatia/pull/101", "pull_request", "fixture/penatia", 101),
    "https://github.com/fixture/penatia/pull/101",
  );
  assert.equal(
    validateEventUrl("https://github.com/fixture/penatia/actions/runs/7300000000", "ci_run", "fixture/penatia", "run:7300000000"),
    "https://github.com/fixture/penatia/actions/runs/7300000000",
  );

  // Wrong host, http scheme, path kind, repo, ID, zero, dot segment, userinfo, query, fragment
  assert.equal(validateEventUrl("https://evil.example/fixture/penatia/pull/101", "pull_request", "fixture/penatia", 101), null);
  assert.equal(validateEventUrl("http://github.com/fixture/penatia/pull/101", "pull_request", "fixture/penatia", 101), null);
  assert.equal(validateEventUrl("https://github.com/fixture/penatia/issues/101", "pull_request", "fixture/penatia", 101), null);
  assert.equal(validateEventUrl("https://github.com/fixture/other/pull/101", "pull_request", "fixture/penatia", 101), null);
  assert.equal(validateEventUrl("https://github.com/fixture/penatia/pull/102", "pull_request", "fixture/penatia", 101), null);
  assert.equal(validateEventUrl("https://github.com/fixture/penatia/pull/0", "pull_request", "fixture/penatia", 0), null);
  assert.equal(validateEventUrl("https://github.com/../penatia/pull/101", "pull_request", "../penatia", 101), null);
  assert.equal(validateEventUrl("https://github.com/./penatia/pull/101", "pull_request", "./penatia", 101), null);
  assert.equal(validateEventUrl("https://user@github.com/fixture/penatia/pull/101", "pull_request", "fixture/penatia", 101), null);
  assert.equal(validateEventUrl("https://github.com/fixture/penatia/pull/101?tab=1", "pull_request", "fixture/penatia", 101), null);
  assert.equal(validateEventUrl("https://github.com/fixture/penatia/pull/101#diff", "pull_request", "fixture/penatia", 101), null);
  assert.equal(validateEventUrl("https://github.com/fixture/penatia/actions/runs/0", "ci_run", "fixture/penatia", "run:0"), null);
  assert.equal(validateEventUrl("https://github.com/fixture/penatia/actions/runs/41000", "ci_run", "fixture/penatia", "run:7300000000"), null);
  assert.equal(validateEventUrl("https://github.com/fixture/penatia/pull/7300000000", "ci_run", "fixture/penatia", "run:7300000000"), null);
  assert.equal(validateEventUrl(null, "pull_request", "fixture/penatia", 101), null);
});

test("money: exact bigint arithmetic, formatting, true minus, masking, null never zero", () => {
  assert.equal(parseMoneyCents("0.10"), 10n);
  assert.equal(parseMoneyCents("0.20"), 20n);
  assert.equal(parseMoneyCents("-39.90"), -3990n);
  assert.equal(parseMoneyCents("99999999.99"), 9999999999n);
  assert.equal(parseMoneyCents("12.345"), null);
  assert.equal(parseMoneyCents(null), null);

  assert.equal(centsToMoney(sumMoneyCents(["0.10", "0.20"]) ?? 0n), "0.30");
  assert.equal(sumMoneyCents([null, null]), null);
  assert.equal(sumMoneyCents(["10.00", null, "-3.50"]), 650n);

  // Formatting & true minus
  assert.equal(formatMoney(null, "SGD"), "—");
  assert.equal(formatMoney(undefined, "USD"), "—");
  assert.equal(formatMoney("0.00", "SGD"), "S$0.00");
  assert.equal(formatMoney("298179.55", "SGD"), "S$298,179.55");
  assert.equal(formatMoney("-39.90", "SGD"), `${TRUE_MINUS}S$39.90`);
  assert.equal(formatMoney("737.85", "SGD", { signed: true }), "+S$737.85");
  assert.equal(formatMoney("488.29", "USD", { decimals: 0 }), "US$488");
  assert.equal(formatMoney("488.50", "USD", { decimals: 0 }), "US$489");

  // Masking hides sign and digits
  assert.equal(formatMoney("-39.90", "SGD", { signed: true, hide: true }), `S$${MASK}`);
  assert.equal(formatMoney("488.29", "USD", { hide: true }), `US$${MASK}`);
  assert.equal(formatMoneyAxis(12000000n, "SGD", false, true), "S$120k");
  assert.equal(formatMoneyAxis(12000000n, "SGD", true, true), `S$${MASK}`);
  assert.equal(spokenText(`S$${MASK}`), "S$amount hidden");

  // Shares & percent strings pass through untouched
  assert.equal(formatShare("58.0"), "58.0%");
  assert.equal(formatShare(null), "—");
  assert.equal(formatShare("58.0", true), MASK);
  assert.equal(formatPercent(70), "70%");
  assert.equal(formatPercent(-2, { signed: true, suffix: " pp" }), `${TRUE_MINUS}2 pp`);
  assert.equal(formatPercent(null), "—");
  assert.equal(formatPercent(70, { hide: true }), MASK);
  assert.equal(formatSignedPercentString("+47.7"), "+47.7%");
  assert.equal(formatSignedPercentString("-16.0"), `${TRUE_MINUS}16.0%`);
  assert.equal(formatSignedPercentString(null), "—");
  assert.equal(formatSignedPercentString("+47.7", true), MASK);

  // Rates, prices, quantities, usage
  assert.equal(formatRate("1.30025"), "1.30025");
  assert.equal(formatRate("1.30025", true), MASK);
  assert.equal(formatUnitPrice("677.26", "USD"), "US$677.26");
  assert.equal(formatUnitPrice("0.000125", "USD"), "US$0.000125");
  assert.equal(formatUnitPrice("677.26", "USD", true), `US$${MASK}`);
  assert.equal(formatQuantity("13.300"), "13.3");
  assert.equal(formatQuantity("13.3", true), MASK);
  assert.equal(formatUsage(null), "—");
  assert.equal(formatUsage({ value: "672", unit: "hours", kind: "sum" }), "672 h");
  assert.equal(formatUsage({ value: "412", unit: "gb", kind: "level" }), "412 GB");
  assert.equal(formatUsage({ value: "3", unit: "zones", kind: "level" }), "3 zones");
  assert.equal(formatUsage({ value: "41200000", unit: "tokens", kind: "sum" }), "41.2 M");

  // User input validation
  assert.equal(parseUserMoneyInput("1,234.5"), "1234.50");
  assert.equal(parseUserMoneyInput("0", { allowZero: false }), null);
  assert.equal(parseUserMoneyInput("0", { allowZero: true }), "0.00");
  assert.equal(parseUserMoneyInput("12.345"), null);
  assert.equal(parseUserPriceInput("677.26"), "677.26");
  assert.equal(parseUserPriceInput("0.00000001"), "0.00000001");
  assert.equal(parseUserPriceInput("0.000000001"), null);
  assert.equal(parseUserPriceInput("0"), null);
});

test("dates: explicit UTC and server-offset formatting independent of browser zone", () => {
  const T = Date.parse("2026-12-28T01:12:00Z");
  assert.equal(formatTimeInOffset(T, 480), "09:12");
  assert.equal(formatTimeInOffset(T, 0), "01:12");
  assert.equal(formatOffsetLabel(480), "SGT");
  assert.equal(formatOffsetLabel(0), "UTC");
  assert.equal(formatOffsetLabel(-300), `UTC${TRUE_MINUS}05:00`);

  assert.equal(isValidDay("2026-12-28"), true);
  assert.equal(isValidDay("2024-02-29"), true);
  assert.equal(isValidDay("2026-02-29"), false);
  assert.equal(formatDayShort("2026-12-28"), "28 Dec");
  assert.equal(formatDayFull("2026-12-28"), "Mon 28 Dec 2026");
  assert.equal(formatDayLong("2026-12-28"), "Monday, 28 December 2026");
  assert.equal(formatDayRange("2026-12-27", "2026-12-28"), "27–28 Dec");
  assert.equal(formatDayRange("2026-11-29", "2026-12-28"), "29 Nov – 28 Dec");
  assert.equal(formatDayRange("2025-12-29", "2026-12-28"), "29 Dec 2025 – 28 Dec 2026");
  // Gaps are all days outside the verified ranges: before the first, between them and after the last.
  const r = (from, to) => ({ from: `2026-12-${from}`, to: `2026-12-${to}` });
  const gaps = (...ranges) => daysOutside(ranges, "2026-12-01", "2026-12-28");
  assert.deepEqual(gaps(), [r("01", "28")]);
  assert.deepEqual(gaps(r("01", "28")), []);
  assert.deepEqual(gaps(r("05", "26")), [r("01", "04"), r("27", "28")]);
  assert.deepEqual(gaps(r("01", "10"), r("13", "18"), r("20", "26")), [r("11", "12"), r("19", "19"), r("27", "28")]);
  assert.deepEqual(gaps(r("20", "28"), r("02", "10")), [r("01", "01"), r("11", "19")], "the order of the ranges does not matter");
  assert.deepEqual(gaps(r("01", "20"), r("05", "10"), r("21", "28")), [], "overlapping and adjacent ranges have no gap");
  assert.deepEqual(gaps(r("01", "10"), r("30", "31")), [r("11", "28")], "a range past the end adds nothing");
  assert.deepEqual(daysOutside([], "2027-01-01", "2026-12-28"), [], "a month still to come has no gap");
  assert.equal(addDays("2026-12-28", -364), "2025-12-29");
  assert.equal(daysBetween("2026-09-12", "2026-12-28"), 107);
  assert.equal(daysInMonth("2026-02"), 28);
  assert.equal(prevMonth("2026-01"), "2025-12");
  assert.equal(mondayIndex("2026-12-28"), 0); // Monday
  assert.equal(formatDuration(192), "3m 12s");
  assert.equal(formatDuration(41), "41s");
  assert.equal(formatDuration(null), "—");
});

test("placeLinks: room, site, direct, unassigned, failed catalogue, overview resume", () => {
  const catalog = {
    can_manage: true,
    revision: 12,
    sites: [{ id: 1, name: "Home" }],
    rooms: [{ id: 2, site_id: 1, name: "Studio" }],
    placements: [
      { device_id: 1, site_id: 1, room_id: 2 },
      { device_id: 2, site_id: 1, room_id: null },
      { device_id: 3, site_id: null, room_id: null },
    ],
  };

  assert.equal(LOCATIONS_HREF, "#/locations");
  assert.equal(UNASSIGNED_HREF, "#/locations/unassigned");
  assert.equal(siteHref(1), "#/locations/1");
  assert.equal(roomHref(1, 2), "#/locations/1/2");
  assert.equal(siteDirectHref(1), "#/locations/1/direct");
  assert.equal(deviceHref(5), "#/devices/5");

  assert.deepEqual(placeLinkForDevice(1, catalog, undefined), {
    href: "#/locations/1/2",
    leafLabel: "Studio",
    siteHref: "#/locations/1",
    siteLabel: "Home",
    label: "Home › Studio",
    groupKey: "1/2",
    isUnassigned: false,
  });
  assert.deepEqual(placeLinkForDevice(2, catalog, undefined), {
    href: "#/locations/1/direct",
    leafLabel: "Site only",
    siteHref: "#/locations/1",
    siteLabel: "Home",
    label: "Home › Site only",
    groupKey: "1/direct",
    isUnassigned: false,
  });
  assert.deepEqual(placeLinkForDevice(3, catalog, undefined), {
    href: "#/locations/unassigned",
    leafLabel: "Unassigned",
    siteHref: null,
    siteLabel: null,
    label: "Unassigned",
    groupKey: "unassigned",
    isUnassigned: true,
  });

  // Unresolved site / room IDs in catalogue are treated as unknown, never broken links
  const badRefCatalog = {
    ...catalog,
    placements: [
      { device_id: 4, site_id: 999, room_id: null },
      { device_id: 5, site_id: 1, room_id: 888 },
    ],
  };
  assert.deepEqual(placeLinkForDevice(4, badRefCatalog, undefined), {
    href: null,
    leafLabel: "Unknown location",
    siteHref: null,
    siteLabel: null,
    label: "Unknown location",
    groupKey: "__unknown_site_999",
    isUnassigned: false,
  });
  assert.deepEqual(placeLinkForDevice(5, badRefCatalog, undefined), {
    href: null,
    leafLabel: "Unknown room",
    siteHref: "#/locations/1",
    siteLabel: "Home",
    label: "Home › Unknown room",
    groupKey: "1/__unknown_room_888",
    isUnassigned: false,
  });

  // Catalogue error renders no place link
  const failed = placeLinkForDevice(1, catalog, new Error("503"));
  assert.equal(failed.href, null);
  assert.equal(failed.label, "Locations unavailable");

  // Overview resume key validation
  const makeStore = (val) => ({ getItem: (k) => (k === OVERVIEW_RESUME_KEY ? val : null) });
  assert.equal(isValidOverviewScope("1"), true);
  assert.equal(isValidOverviewScope("1/2"), true);
  assert.equal(isValidOverviewScope("1/direct"), true);
  assert.equal(isValidOverviewScope("unassigned"), true);
  assert.equal(isValidOverviewScope("1/2/3"), false);
  assert.equal(isValidOverviewScope("../evil"), false);
  assert.equal(readOverviewResumeHref(makeStore("1/2")), "#/devices?at=1%2F2");
  assert.equal(readOverviewResumeHref(makeStore("unassigned")), "#/devices?at=unassigned");
  assert.equal(readOverviewResumeHref(makeStore("bad-value")), "#/devices");
  assert.equal(readOverviewResumeHref(makeStore(null)), "#/devices");
});

test("issues: copy builders for all Status/Flag, Attention kinds, DayStates and unified keys", () => {
  const T = Date.parse("2026-12-28T01:12:00Z");
  const baseSrc = {
    id: "github",
    name: "GitHub",
    kind: "activity",
    status: "current",
    flags: ["open"],
    day_basis: "utc",
    covered_through: "2026-12-28",
    data_as_of: Date.parse("2026-12-28T01:05:00Z"),
    last_attempt_at: Date.parse("2026-12-28T01:05:00Z"),
    last_success_at: Date.parse("2026-12-28T01:05:00Z"),
    last_failure_at: null,
    last_incomplete_at: null,
    next_attempt_at: Date.parse("2026-12-28T02:05:00Z"),
    error: null,
    note: null,
  };

  assert.deepEqual(formatSourceStatus(baseSrc, 480), { tone: "ok", text: "Current · 09:05" });
  assert.deepEqual(
    formatSourceStatus({ ...baseSrc, id: "anthropic", status: "partial", flags: ["settling"], data_as_of: Date.parse("2026-12-27T21:00:00Z") }, 480),
    { tone: "info", text: "Settling · through 05:00" },
  );
  assert.deepEqual(
    formatSourceStatus({ ...baseSrc, id: "openrouter", status: "partial", flags: ["pending"] }, 480),
    { tone: "info", text: "Pending UTC close" },
  );
  assert.deepEqual(
    formatSourceStatus({ ...baseSrc, id: "aws", status: "current", flags: ["estimated", "open"], last_success_at: Date.parse("2026-12-28T01:00:00Z") }, 480),
    { tone: "info", text: "Estimated · 09:00" },
  );
  assert.deepEqual(
    formatSourceStatus({ ...baseSrc, id: "aws", status: "stale", flags: [], covered_through: "2026-12-26" }, 480),
    { tone: "warn", text: "Stale · through 26 Dec" },
  );
  assert.deepEqual(
    formatSourceStatus(
      {
        ...baseSrc,
        id: "openai",
        status: "error",
        flags: [],
        last_failure_at: Date.parse("2026-12-28T01:02:00Z"),
        last_success_at: Date.parse("2026-12-28T00:02:00Z"),
        error: { kind: "auth", http_status: 401, message: "Unauthorized" },
      },
      480,
    ),
    { tone: "crit", text: "Fetch failed · 401 at 09:02 · last success 08:02" },
  );
  assert.deepEqual(
    formatSourceStatus({ ...baseSrc, id: "openrouter", status: "not_configured", flags: [] }, 480),
    { tone: "warn", text: "Not configured" },
  );
  assert.deepEqual(
    formatSourceStatus({ ...baseSrc, id: "fixed", status: "current", flags: ["manual"] }, 480),
    { tone: "info", text: "Manual schedule" },
  );
  assert.deepEqual(
    formatSourceStatus({ ...baseSrc, id: "manual:cpf", status: "stale", flags: ["manual", "overdue"], covered_through: "2026-09-12" }, 480),
    { tone: "warn", text: "Update due · 12 Sep" },
  );
  assert.deepEqual(
    formatSourceStatus({ ...baseSrc, id: "manual:new", kind: "manual", status: "partial", flags: ["awaiting", "manual"], covered_through: null }, 480),
    { tone: "warn", text: "No balance entered yet" },
  );
  assert.deepEqual(
    formatSourceStatus({ ...baseSrc, id: "fixed", kind: "work", status: "partial", flags: ["awaiting", "manual"], covered_through: null }, 480),
    { tone: "warn", text: "Waiting for the first run" },
  );
  assert.deepEqual(
    formatSourceStatus({ ...baseSrc, id: "github", status: "partial", flags: ["awaiting"], covered_through: null }, 480),
    { tone: "warn", text: "Waiting for the first run" },
  );
  assert.deepEqual(
    formatSourceStatus({ ...baseSrc, id: "github", status: "partial", flags: ["incomplete"] }, 480),
    { tone: "warn", text: "Partly fetched" },
  );
  assert.deepEqual(
    formatSourceStatus({ ...baseSrc, id: "dbs_csv", status: "not_configured", flags: [] }, 480),
    { tone: "warn", text: "No bank import" },
  );

  // All 8 Attention kinds & Hide amounts
  const attentions = [
    { key: "source:aws", kind: "source", level: "warn", source: "aws", name: "AWS", reason: "stale", from: "2026-12-27", to: "2026-12-28", view: "work" },
    { key: "price:qqq", kind: "price_missing", level: "warn", holding_id: "qqq", name: "QQQ" },
    { key: "budget:aws", kind: "budget", level: "crit", state: "over", provider: "aws", name: "AWS", spent: "28.30", budget: "25.00", ccy: "USD", through: "2026-12-28", estimated: true },
    { key: "balance:new", kind: "balance_overdue", level: "warn", holding_id: "new", name: "New acct", reason: "no_balance", last_entry: null },
    { key: "personal_budget", kind: "personal_budget", level: "warn", percent: 85, spent: "2890.00", budget: "3400.00", ccy: "SGD", month: "2026-12" },
    { key: "review", kind: "review", level: "info", total: 6, uncategorised: 5, duplicates: 1, month: "2026-12" },
    { key: "budget:anthropic", kind: "budget_watch", level: "info", provider: "anthropic", name: "Anthropic", percent: 73, projected_percent: 83, month_end: "2026-12-31" },
    { key: "activity", kind: "activity_unavailable", level: "info" },
  ];
  for (const a of attentions) {
    const shown = formatAttentionItem(a, false);
    const hidden = formatAttentionItem(a, true);
    assert.ok(shown.title.length > 0 && shown.href.startsWith("#/insights"));
    if (a.kind === "budget" || a.kind === "personal_budget" || a.kind === "budget_watch") {
      assert.ok(hidden.title.includes(MASK) || hidden.detail.includes(MASK));
      assert.ok(!hidden.detail.includes("28.30") && !hidden.detail.includes("2,890"));
    }
  }
  assert.ok(formatAttentionItem(attentions[3], false).detail.includes("No balance entered yet"));

  // DayState marks
  assert.equal(dayStateMark("complete").hatched, false);
  assert.equal(dayStateMark("estimated").estimated, true);
  assert.equal(dayStateMark("open").hatched, true);
  assert.equal(dayStateMark("settling").hatched, true);
  assert.equal(dayStateMark("incomplete").hatched, true);
  assert.equal(dayStateMark("pending").missing, true);
  assert.equal(dayStateMark("missing").missing, true);

  // Unified issue keys & deduplication
  const server = {
    as_of: T,
    today: { utc: "2026-12-28", local: "2026-12-28", utc_offset_minutes: 480 },
    sources: [baseSrc],
    errors: {},
    issues: [{ key: "balance:cpf", level: "warn", reason: "CPF balance overdue" }],
    to_check: 1,
    worst: "warn",
    review: null,
  };
  const devices = [
    { id: 1, name: "node-1", model: null, vendor: null, plugin: "host", lifecycle: "ready", availability: "unavailable", endpoints: [] },
    {
      id: 2,
      name: "sensor-1",
      model: null,
      vendor: null,
      plugin: "climate",
      lifecycle: "ready",
      availability: "available",
      endpoints: [
        {
          number: 1,
          device_type: 0x0302,
          label: "Sensor",
          capabilities: [
            {
              id: "0x0402/0x0000",
              type: "float",
              unit: "°C",
              min: null,
              max: null,
              writable: false,
              can_set: false,
              nullable: false,
              label: "Temperature",
              choices: [],
              fidelity: "reported",
              value: 24.6,
              reported_at: T - 120 * 60_000,
              pending: false,
            },
          ],
        },
      ],
    },
  ];
  const browserIssues = buildBrowserIssues({
    connected: true,
    devices,
    healthOf: () => undefined,
    catalog: undefined,
    catalogError: new Error("503"),
    now: T,
    offsetMinutes: 480,
  });
  const combined = combineUnifiedIssues(server, {
    connected: true,
    devices,
    healthOf: () => undefined,
    catalog: undefined,
    catalogError: new Error("503"),
    now: T,
    offsetMinutes: 480,
  });
  // balance:cpf + locations + device:1 + device:2 = 4 distinct keys, worst = crit (device:1 offline)
  assert.equal(combined.count, 4);
  assert.equal(combined.worst, "crit");
  assert.equal(combined.checking, false);

  const emptyQueue = { summary: { total: 0, uncategorised: 0, duplicates: 0, first_month: null }, unavailable: false };
  const merged = mergeAttentionItems([], browserIssues, false);
  assert.equal(merged[0].level, "crit");
  assert.equal(merged.length, 3);

  assert.equal(
    canClaimNothingNeedsYou({
      checking: true,
      connected: true,
      catalogError: undefined,
      todayErrors: {},
      sources: [baseSrc],
      attentionCount: 0,
      issueCount: 0,
    }),
    false,
  );
  assert.equal(
    canClaimNothingNeedsYou({
      checking: false,
      connected: true,
      catalogError: undefined,
      todayErrors: {},
      sources: [baseSrc],
      attention: [],
      review: emptyQueue,
      attentionCount: 0,
      issueCount: 0,
    }),
    true,
  );
  // §2.3: only an empty array allows the claim, also when a newer source status has overtaken the items in it.
  for (const attention of [null, undefined, [{ key: "source:aws" }]]) {
    assert.equal(
      canClaimNothingNeedsYou({
        checking: false, connected: true, catalogError: undefined, todayErrors: {}, sources: [baseSrc],
        attention, review: emptyQueue, attentionCount: 0, issueCount: 0,
      }),
      false,
    );
  }
  // A device that has not reported is no issue (§5.2), but it cannot be called healthy.
  for (const [unknownDevices, clear] of [[0, true], [1, false]]) {
    assert.equal(
      canClaimNothingNeedsYou({
        checking: false, connected: true, catalogError: undefined, todayErrors: {}, sources: [baseSrc],
        attention: [], review: emptyQueue, attentionCount: 0, issueCount: 0, unknownDevices,
      }),
      clear,
    );
  }
  // The latest review queue has to be known and empty as well.
  for (const review of [undefined, { summary: null, unavailable: true }, { summary: { total: 2, uncategorised: 2, duplicates: 0, first_month: "2026-12" }, unavailable: false }]) {
    assert.equal(
      canClaimNothingNeedsYou({
        checking: false, connected: true, catalogError: undefined, todayErrors: {}, sources: [baseSrc],
        attention: [], review, attentionCount: 0, issueCount: 0,
      }),
      false,
    );
  }

  // Individual climate staleness: fresh humidity MUST NOT mask stale temperature
  const mixedClimateDevice = {
    id: 9,
    name: "Study sensor",
    model: null,
    vendor: null,
    plugin: "climate",
    lifecycle: "ready",
    availability: "available",
    endpoints: [
      {
        number: 1,
        device_type: 0x0302,
        label: "Climate",
        capabilities: [
          {
            id: "0x0402/0x0000",
            type: "float",
            unit: "°C",
            min: null,
            max: null,
            writable: false,
            can_set: false,
            nullable: false,
            label: "Temperature",
            choices: [],
            fidelity: "reported",
            value: 23.0,
            reported_at: T - 90 * 60_000, // stale (> 60m)
            pending: false,
          },
          {
            id: "0x0405/0x0000",
            type: "float",
            unit: "%",
            min: null,
            max: null,
            writable: false,
            can_set: false,
            nullable: false,
            label: "Humidity",
            choices: [],
            fidelity: "reported",
            value: 52,
            reported_at: T - 60_000, // fresh (1m ago)
            pending: false,
          },
        ],
      },
    ],
  };
  assert.equal(deviceClimateStale(mixedClimateDevice, T).stale, true);
  const mixedIssue = evaluateDeviceIssue(mixedClimateDevice, {
    healthOf: () => undefined,
    catalog: undefined,
    catalogError: undefined,
    now: T,
    offsetMinutes: 480,
  });
  assert.ok(mixedIssue && mixedIssue.key === "device:9" && mixedIssue.detail.includes("Climate stale"));
  // The warning of a device that has not reported says so first; its level and key stay the same.
  const unknownIssue = evaluateDeviceIssue({ ...mixedClimateDevice, availability: "unknown" }, {
    healthOf: () => undefined, catalog: undefined, catalogError: undefined, now: T, offsetMinutes: 480,
  });
  assert.deepEqual(unknownIssue, { ...mixedIssue, title: "Study sensor", detail: `Unknown · ${mixedIssue.detail}` });

  // Initial /sources failure and gateway disconnect never get stuck in "checking"
  const failedSources = combineUnifiedIssues(
    undefined,
    { connected: true, devices: [], healthOf: () => undefined, catalog: { can_manage: true, revision: 1, sites: [], rooms: [], placements: [] }, catalogError: undefined, now: T },
    new Error("503"),
  );
  assert.equal(failedSources.failed, true);
  assert.equal(failedSources.checking, false);

  const offlineSummary = combineUnifiedIssues(
    undefined,
    { connected: false, devices: undefined, healthOf: () => undefined, catalog: undefined, catalogError: undefined, now: T },
  );
  assert.equal(offlineSummary.checking, false);
  assert.equal(offlineSummary.count, 1);
  assert.equal(offlineSummary.worst, "crit");
  assert.equal(offlineSummary.items[0].key, "gateway");

  // Reconciling Today attention with newer /sources drops resolved keys and adds new keys
  const reconciled = mergeAttentionItems(
    [
      { key: "balance:cpf", kind: "balance_overdue", level: "warn", holding_id: "cpf", name: "CPF", reason: "overdue", last_entry: "2026-09-12" },
      { key: "review", kind: "review", level: "info", total: 6, uncategorised: 5, duplicates: 1, month: "2026-12" },
    ],
    [],
    false,
    {
      ...server,
      issues: [
        { key: "source:aws", level: "warn", reason: "AWS data is stale" },
        { key: "price:qqq", level: "warn", reason: "QQQ price missing" },
      ],
      to_check: 2,
      worst: "warn",
    },
  );
  assert.deepEqual(reconciled.map((r) => r.key), ["source:aws", "price:qqq", "review"]);

  // Coverage qualification formatter keeps separate intervals and reasons of one source (§2.2)
  const qual = formatCoverageQualifications({
    excludes: [
      { source: "aws", name: "AWS", reason: "incomplete", from: "2026-12-26", to: "2026-12-26" },
      { source: "aws", name: "AWS", reason: "stale", from: "2026-12-27", to: "2026-12-28" },
    ],
    pending: [{ source: "openrouter", name: "OpenRouter", day: "2026-12-28" }],
    provisional: [{ source: "anthropic", name: "Anthropic", day: "2026-12-28", reason: "settling" }],
    estimated: [{ source: "aws", name: "AWS" }],
  });
  assert.equal(qual.excludesText, "Partial · excludes AWS for 26 Dec (incomplete) and 27–28 Dec (stale)");
  assert.equal(qual.pendingText, "OpenRouter 28 Dec pending");
  assert.equal(qual.provisionalText, "Anthropic 28 Dec settling");
  assert.equal(qual.provisionalOnly, false);

  // Manifest query canonicaliser must NOT silently collapse duplicate keys
  assert.equal(
    canonicalQuery("/api/v1/insights/activity", "range=7d&range=30d"),
    "range=30d&range=7d",
  );
});

test("charts/scale: niceTicks, regularTicks, heatmapIntensity and Monday-first grid", () => {
  assert.ok(niceTicks(0, 100).includes(100));
  assert.deepEqual(niceTicks(5, 5), [0, 1.5, 3, 4.5, 6]);
  assert.deepEqual(niceTicks(5, 5, true), [0, 2, 4, 6]);
  assert.deepEqual(regularTicks(7, 40, () => 24), [0, 2, 4, 6]);
  assert.deepEqual(monthTickIndices(["2026-10-31", "2026-11-01", "2026-11-30", "2026-12-01", "2026-12-28"]), [0, 1, 3, 4]);

  assert.equal(heatmapIntensity(null), null);
  assert.equal(heatmapIntensity(0), 0);
  assert.equal(heatmapIntensity(1), 1);
  assert.equal(heatmapIntensity(2), 1);
  assert.equal(heatmapIntensity(3), 2);
  assert.equal(heatmapIntensity(6), 2);
  assert.equal(heatmapIntensity(7), 3);
  assert.equal(heatmapIntensity(11), 3);
  assert.equal(heatmapIntensity(12), 4);

  const grid = buildHeatmapGrid(
    ["2026-12-27", "2026-12-28"],
    [1, 5],
    ["complete", "open"],
  );
  assert.equal(grid.cells[0].row, 6); // Sunday
  assert.equal(grid.cells[1].row, 0); // Monday
  assert.equal(grid.weeks, 2);
});

test("search while amounts are hidden reveals no figure and still finds names", () => {
  for (const text of ["S$2,066.25", "2066.25", "US$14", "€9", "sgd 128", "128", "47.80", "1.2k", "−39.90", "１２８.００", "owes 25"]) {
    assert.equal(looksLikeAmount(text), true, text);
  }
  for (const text of ["7-Eleven", "Grab", "PS.Cafe", "", "dining"]) assert.equal(looksLikeAmount(text), false, text);

  const row = { merchant: "7-Eleven", note: "Split 47.80 with Kai", label: "Dining", amount: "128.00" };
  for (const q of ["128", "128.00", "47.80", "47", "8 with"]) assert.equal(matchesSearch(row, q, true), false, q);
  for (const q of ["7-eleven", "kai", "dining", "", "  "]) assert.equal(matchesSearch(row, q, true), true, q);
  assert.equal(matchesSearch(row, "128", false), true);
  assert.equal(matchesSearch(row, "47.80", false), true);
  // A merchant that carries a figure cannot be used to confirm it either.
  assert.equal(matchesSearch({ ...row, merchant: "Refund 35.20" }, "35.20", true), false);
});

test("coverage: only touching spans with one reason are joined", () => {
  const text = (...spans) =>
    formatCoverageQualifications({
      excludes: spans.map(([from, to, reason = "missing", source = "aws", name = "AWS"]) => ({ source, name, reason, from, to })),
      pending: [], provisional: [], estimated: [],
    }).excludesText;
  assert.equal(text(["2026-12-03", "2026-12-03"], ["2026-12-17", "2026-12-17"]), "Partial · excludes AWS for 3 Dec and 17 Dec");
  assert.equal(text(["2026-12-17", "2026-12-18"], ["2026-12-03", "2026-12-04"], ["2026-12-05", "2026-12-05"]), "Partial · excludes AWS for 3–5 Dec and 17–18 Dec");
  assert.equal(text(["2026-12-03", "2026-12-09"], ["2026-12-05", "2026-12-06"]), "Partial · excludes AWS for 3–9 Dec");
  assert.equal(
    text(["2026-12-03", "2026-12-04"], ["2026-12-05", "2026-12-05", "stale"]),
    "Partial · excludes AWS for 3–4 Dec (missing) and 5 Dec (stale)",
  );
  assert.equal(
    text(["2026-12-03", "2026-12-03"], ["2026-12-04", "2026-12-04", "missing", "openai", "OpenAI"]),
    "Partial · excludes AWS for 3 Dec, OpenAI for 4 Dec",
  );
});

test("attention: an older Today item takes the severity and reason of the newer source status", () => {
  const older = [{ key: "source:aws", kind: "source", level: "warn", source: "aws", name: "AWS", reason: "stale", since: null, views: ["work"] }];
  const sources = {
    as_of: 0, today: {}, errors: {}, review: null, to_check: 1, worst: "crit", sources: [],
    issues: [{ key: "source:aws", level: "crit", reason: "AWS fetch failed" }],
  };
  const [item] = mergeAttentionItems(older, [], false, sources);
  assert.equal(item.level, "crit");
  assert.equal(item.title, "AWS fetch failed");
  assert.ok(!/stale/i.test(`${item.title} ${item.detail}`), JSON.stringify(item));
});

test("source status: the response the server built last decides, whichever arrived first", () => {
  const src = (id, status = "current", extra = {}) => ({ id, name: id.toUpperCase(), kind: "work", flags: [], status, covered_through: null, last_failure_at: null, last_success_at: null, error: null, ...extra });
  const today = (as_of, extra = {}) => ({ as_of, today: { local: "2026-12-28" }, errors: {}, sources: [src("aws")], attention: [], review: { total: 0 }, ...extra });
  const sources = {
    as_of: 100, today: {}, errors: { review: "timeout" }, review: null, to_check: 1, worst: "warn",
    sources: [src("github"), src("aws", "stale")],
    issues: [{ key: "source:aws", level: "warn", reason: "AWS data is stale" }, { key: "price:qqq", level: "warn", reason: "QQQ price missing" }],
  };
  const awsFailed = { key: "source:aws", kind: "source", level: "crit", source: "aws", name: "AWS", reason: "error", from: null, to: null, view: "work" };

  assert.equal(latestSourceStatus(undefined, today(200)), undefined, "Today alone does not know every source");
  assert.equal(latestSourceStatus(sources, undefined), sources);
  assert.equal(latestSourceStatus(sources, today(99, { attention: [awsFailed] })), sources, "an older Today changes nothing");
  assert.equal(latestSourceStatus(sources, today(100)), sources);

  const cleared = latestSourceStatus(sources, today(101));
  assert.deepEqual([cleared.issues, cleared.to_check, cleared.worst, cleared.as_of], [[], 0, "ok", 101]);
  assert.deepEqual([cleared.review, cleared.errors], [{ total: 0 }, {}]);
  assert.deepEqual(cleared.sources.map((s) => `${s.id} ${s.status}`), ["github current", "aws current"], "catalogue order, sources Today does not carry are kept");

  const review = { key: "review", kind: "review", level: "info", total: 2, uncategorised: 2, duplicates: 0, month: "2026-12" };
  const failed = latestSourceStatus(sources, today(101, { sources: [src("aws", "error")], attention: [awsFailed, review] }));
  assert.deepEqual(failed.issues, [{ key: "source:aws", level: "crit", reason: "AWS fetch failed" }]);
  assert.deepEqual([failed.to_check, failed.worst], [1, "crit"]);

  // Today's list itself failed: the statuses it carries still count, and the unknown price issue is not dropped.
  const unread = latestSourceStatus(sources, today(101, {
    attention: null, review: null, errors: { attention: "timeout", review: "timeout" },
    sources: [src("aws", "error"), src("fx", "partial", { flags: ["settling"] }), src("manual:cpf", "stale", { kind: "manual", flags: ["manual", "overdue"] })],
  }));
  assert.deepEqual(unread.issues.map((i) => `${i.key} ${i.level}`), ["source:aws crit", "balance:cpf warn", "price:qqq warn"]);
  assert.deepEqual([unread.worst, unread.review, unread.errors], ["crit", null, { review: "timeout" }]);
});

test("review queue: the latest answer replaces Today's own item, in its place", () => {
  const queue = (total, first_month = "2026-12") => ({ total, uncategorised: total, duplicates: 0, first_month });
  const at = (as_of, review, errors = {}) => ({ as_of, review, errors });
  const unknown = { summary: null, unavailable: true };
  const known = (review) => ({ summary: review, unavailable: false });
  assert.equal(latestReview(undefined, undefined), undefined);
  assert.deepEqual(latestReview(at(1, queue(2)), undefined), known(queue(2)));
  assert.deepEqual(latestReview(undefined, at(1, queue(3))), known(queue(3)));
  assert.deepEqual(latestReview(at(2, queue(2)), at(1, queue(3))), known(queue(2)));
  assert.deepEqual(latestReview(at(1, queue(2)), at(2, queue(3))), known(queue(3)));
  assert.deepEqual(latestReview(at(2, null), at(1, queue(3))), unknown, "a null queue is unknown, with or without an error");
  assert.deepEqual(latestReview(at(1, queue(2)), at(2, null, { review: "timeout" })), unknown);
  assert.deepEqual(latestReview(at(2, queue(0, null)), at(1, null, { review: "timeout" })), known(queue(0, null)));
  assert.deepEqual([latestReview(at(1, null), at(1, queue(0))), latestReview(at(1, queue(0)), at(1, null))], [unknown, unknown], "same moment: unconfirmed");

  const watch = (key) => ({ key, kind: "budget_watch", level: "info", provider: "anthropic", name: "Anthropic", percent: 60, projected_percent: 90, month_end: "2026-12-31" });
  const own = { key: "review", kind: "review", level: "info", total: 4, uncategorised: 3, duplicates: 1, month: "2026-12" };
  const merged = (attention, review) => mergeAttentionItems(attention, [], false, undefined, review).map((i) => `${i.key}: ${i.title}`);
  const W = "Anthropic at 60% of budget";
  assert.deepEqual(merged([watch("a"), own, watch("b")], known(queue(1))), [`a: ${W}`, "review: 1 transaction to review", `b: ${W}`]);
  assert.deepEqual(merged([watch("a")], known(queue(2))), ["review: 2 transactions to review", `a: ${W}`]);
  assert.deepEqual(merged([own, watch("a")], known(queue(0, null))), [`a: ${W}`]);
  assert.deepEqual(merged([own], unknown), [], "an old number is not shown as if it were known");
  assert.deepEqual(merged([own], undefined), ["review: 4 transactions to review"]);
  assert.match(mergeAttentionItems([own], [], false, undefined, known(queue(2, "2026-11")))[0].href, /month=2026-11&focus=review$/);
});

test("conflict reload: rows are found in the review list too, and a resolved pair is gone", () => {
  const tx = { id: "116", duplicate_of: "70", version: 1 };
  const original = { id: "70", duplicate_of: null, version: 3 };
  const other = { id: "71", duplicate_of: null };
  const page = { transactions: [tx, other], review: { items: [{ kind: "duplicate", tx, original }] } };
  assert.equal(findTransaction(page, "70"), original, "the original lies in another month");
  assert.equal(findTransaction(page, "71"), other);
  assert.equal(findTransaction(page, "999"), null);
  assert.deepEqual(findDuplicatePair(page, "116"), { tx, original });
  assert.equal(findDuplicatePair({ transactions: [{ ...tx, duplicate_of: null }], review: { items: [] } }, "116"), null);
  assert.equal(findDuplicatePair({ transactions: [], review: { items: [] } }, "116"), null);
});

test("device issues are the ones the contract counts: offline, host and climate warnings", () => {
  const T = Date.parse("2026-12-28T01:12:00Z");
  const cap = (id, value, extra = {}) => ({ id, label: id, value, min: null, max: null, choices: [], reported_at: T, ...extra });
  const issue = (...capabilities) =>
    evaluateDeviceIssue(
      { id: 9, name: "Unit", availability: "available", endpoints: [{ id: "e", capabilities }] },
      { healthOf: () => undefined, catalog: undefined, catalogError: undefined, now: T, offsetMinutes: 480 },
    );
  assert.equal(issue(cap("x.daikin.battery-percent", 5)), null, "a low battery is shown on the device page, not counted");
  assert.equal(issue(cap("x.vendor.pressure", 900, { min: 0, max: 100 })), null);
  assert.equal(issue(cap("0x0402/0x0000", 45, { min: 0, max: 40 }))?.level, "warn");
});
