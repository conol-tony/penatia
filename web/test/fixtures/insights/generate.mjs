// Deterministic Insights fixture generator implementing CONTRACT.md §§8.1–8.7 and §8.9.
// Runs at pinned clock T = 2026-12-28T01:12:00Z (Mon 28 Dec 2026, 09:12 SGT).
// Every formula and expected number from §8 is computed and strictly asserted.

import assert from "node:assert/strict";
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { createRequire } from "node:module";

const require = createRequire(import.meta.url);
const { canonicalQuery, entryFileName } = require("./manifest.cjs");
const { stateProblems } = require("./coverage-rules.cjs");

const DIR = import.meta.dirname;
const BODIES_DIR = path.join(DIR, "bodies");
const REQUESTS_DIR = path.join(DIR, "requests");

const T_ISO = "2026-12-28T01:12:00Z";
const T_MS = Date.parse(T_ISO);
const TODAY_UTC = "2026-12-28";
const TODAY_LOCAL = "2026-12-28";
const OFFSET_MIN = 480;
const DAY_MS = 86_400_000;

// ---- Helpers ----

function parseIsoDay(iso) {
  const [y, m, d] = iso.split("-").map(Number);
  return { y, m, d };
}

function dayToMs(iso) {
  const { y, m, d } = parseIsoDay(iso);
  return Date.UTC(y, m - 1, d);
}

function msToIso(ms) {
  const dt = new Date(ms);
  return `${String(dt.getUTCFullYear()).padStart(4, "0")}-${String(dt.getUTCMonth() + 1).padStart(2, "0")}-${String(dt.getUTCDate()).padStart(2, "0")}`;
}

function addDays(iso, delta) {
  return msToIso(dayToMs(iso) + delta * DAY_MS);
}

function daysRange(from, to) {
  const out = [];
  let cur = from;
  while (cur <= to) {
    out.push(cur);
    cur = addDays(cur, 1);
  }
  return out;
}

function dayOfYear0(iso) {
  const { y } = parseIsoDay(iso);
  return Math.round((dayToMs(iso) - Date.UTC(y, 0, 1)) / DAY_MS);
}

function isWeekend(iso) {
  const wd = new Date(dayToMs(iso)).getUTCDay();
  return wd === 0 || wd === 6;
}

function isTradingDay(iso) {
  if (isWeekend(iso)) return false;
  return iso !== "2026-01-01" && iso !== "2026-12-25";
}

function centsToStr(c) {
  const n = BigInt(c);
  const neg = n < 0n;
  const abs = neg ? -n : n;
  return `${neg ? "-" : ""}${abs / 100n}.${String(abs % 100n).padStart(2, "0")}`;
}

function divRoundHalfUp(num, den) {
  // Exact BigInt division rounding half away from zero
  const n = BigInt(num);
  const d = BigInt(den);
  const neg = (n < 0n) !== (d < 0n);
  const an = n < 0n ? -n : n;
  const ad = d < 0n ? -d : d;
  const q = (an * 2n + ad) / (ad * 2n);
  return neg ? -q : q;
}

function percentDisplay(spentCents, budgetCents) {
  if (spentCents === null || budgetCents === null || budgetCents <= 0n) return null;
  if (spentCents === budgetCents) return 100;
  const raw = Number(divRoundHalfUp(spentCents * 100n, budgetCents));
  if (spentCents < budgetCents && raw >= 100) return 99;
  if (spentCents > budgetCents && raw <= 100) return 101;
  return raw;
}

function sharesTenths(centsList, totalTenths = 1000) {
  const positive = centsList.map((c) => (c !== null && c > 0n ? c : 0n));
  const sum = positive.reduce((a, b) => a + b, 0n);
  if (sum <= 0n) return centsList.map(() => null);
  const T = BigInt(totalTenths);
  const floors = positive.map((v) => (v * T) / sum);
  const rems = positive.map((v, i) => ({ i, rem: (v * T) % sum }));
  let used = floors.reduce((a, b) => a + b, 0n);
  rems.sort((a, b) => (b.rem > a.rem ? 1 : b.rem < a.rem ? -1 : a.i - b.i));
  for (const r of rems) {
    if (used >= T) break;
    if (positive[r.i] > 0n) {
      floors[r.i] += 1n;
      used += 1n;
    }
  }
  return centsList.map((c, i) => {
    if (c === null || c <= 0n) return null;
    const t = floors[i];
    return `${t / 10n}.${t % 10n}`;
  });
}

function signedPct1(diffCents, baseCents) {
  if (diffCents === null || baseCents === null || baseCents === 0n) return null;
  const tenths = divRoundHalfUp(diffCents * 1000n, baseCents);
  const neg = tenths < 0n;
  const abs = neg ? -tenths : tenths;
  const sign = abs === 0n ? "" : neg ? "-" : "+";
  return `${sign}${abs / 10n}.${abs % 10n}`;
}

function sha256Hex(bufOrStr) {
  return crypto.createHash("sha256").update(bufOrStr).digest("hex");
}

function canonicalJson(val) {
  if (val === null || typeof val !== "object") return JSON.stringify(val);
  if (Array.isArray(val)) return `[${val.map(canonicalJson).join(",")}]`;
  const keys = Object.keys(val).sort((a, b) => Buffer.compare(Buffer.from(a, "utf8"), Buffer.from(b, "utf8")));
  return `{${keys.map((k) => `${JSON.stringify(k)}:${canonicalJson(val[k])}`).join(",")}}`;
}

// ---- 1. CSV Request Fixtures (§8.5) ----

const DIRTY_CSV = [
  "Transaction Date,Reference,Debit Amount,Credit Amount,Transaction Ref1,Transaction Ref2,Transaction Ref3",
  "26 Dec 2026,POS,64.85,,NTUC FairPrice,,",
  "26 Dec 2026,ICT,128.00,,PAYNOW 8841 LIM,,",
  "25 Dec 2026,POS,18.40,,Grab ride,,",
  "25 Dec 2026,POS,186.20,,Burnt Ends,,",
  "24 Dec 2026,POS,19.90,,SQ *KIOSK 0291,,",
  "28 Dec 2026,POS,32.90,,SHOPEE SG,,",
  "27 Dec 2026,POS,14.60,,Grab ride,,",
  "27 Dec 2026,POS,8.40,,Ya Kun Kaya Toast,,",
  ",POS,5.00,,Unknown,,",
  "",
].join("\n");

const CLEAN_CSV = [
  "Transaction Date,Reference,Debit Amount,Credit Amount,Transaction Ref1,Transaction Ref2,Transaction Ref3",
  "26 Dec 2026,POS,64.85,,NTUC FairPrice,,",
  "26 Dec 2026,ICT,128.00,,PAYNOW 8841 LIM,,",
  "25 Dec 2026,POS,18.40,,Grab ride,,",
  "25 Dec 2026,POS,186.20,,Burnt Ends,,",
  "24 Dec 2026,POS,19.90,,SQ *KIOSK 0291,,",
  "28 Dec 2026,POS,32.90,,SHOPEE SG,,",
  "27 Dec 2026,POS,14.60,,Grab ride,,",
  "27 Dec 2026,POS,8.40,,Ya Kun Kaya Toast,,",
  "",
].join("\n");

const UNSUPPORTED_CSV = "Posting Dt,Narrative,Amt,Bal\n2026-12-28,Test,10.00,100.00\n";

assert.equal(Buffer.byteLength(DIRTY_CSV, "utf8"), 432);
assert.equal(sha256Hex(DIRTY_CSV), "1129c192f59e82d8719a5fba0e18886fb53436213c4ae6c1f480a921f5ca7db6");
assert.equal(Buffer.byteLength(CLEAN_CSV, "utf8"), 411);
assert.equal(sha256Hex(CLEAN_CSV), "6a24d7ea15ccb32ecda34552dc320edb3e31259e84a280530f982b8f90363d02");

// ---- 2. Base GitHub Data (§8.3) ----

const REPO_META = [
  { id: "fixture/penatia", name: "penatia", slot: 1, M: 3, W: 4, baseDur: 192, wf: "web" },
  { id: "fixture/conol", name: "conol", slot: 2, M: 4, W: 3, baseDur: 245, wf: "build" },
  { id: "fixture/homelab", name: "homelab", slot: 3, M: 5, W: 2, baseDur: 41, wf: "lint" },
  { id: "fixture/daikin-ir", name: "daikin-ir", slot: 4, M: 6, W: 2, baseDur: 318, wf: "firmware" },
  { id: "fixture/dotfiles", name: "dotfiles", slot: 5, M: 8, W: 1, baseDur: 28, wf: "check" },
  { id: "fixture/scratch", name: "scratch", slot: null, M: 9, W: 1, baseDur: 120, wf: "ci" },
];

const HEATMAP_DAYS = daysRange("2025-12-29", "2026-12-28"); // 365 days
const GH_MISSING_BASE = new Set(["2026-04-09", "2026-04-10", "2026-04-11"]);

function buildGitHubBase() {
  const byDay = new Map();
  const prs = [];
  const runs = [];
  let prNo = 101;
  let runSeq = 0;

  for (const day of HEATMAP_DAYS) {
    if (GH_MISSING_BASE.has(day)) {
      byDay.set(day, { state: "missing", repos: null });
      continue;
    }
    const n = dayOfYear0(day);
    const wknd = isWeekend(day);
    const state = day === TODAY_UTC ? "open" : "complete";
    const repoRows = [];

    for (let i = 0; i < REPO_META.length; i++) {
      const rm = REPO_META[i];
      const k = (n * rm.M + 5 * i) % 7;
      let c = wknd ? (k === 0 ? 1 : 0) : Math.max(0, rm.W - k);
      if (day === "2026-12-15") c = 0;
      else if (day >= "2026-12-16" && day <= "2026-12-27" && i === 0) c = Math.max(1, c);
      else if (day === "2026-12-28") c = [4, 1, 0, 0, 0, 0][i];

      const additions = 37 * c + c * (n % 5);
      const deletions = 11 * c;
      const reviews = c > 0 && (n + i) % 6 === 0 && day !== "2026-12-28" ? 1 : 0;
      repoRows.push({ repo: rm.id, name: rm.name, slot: rm.slot, commits: c, additions, deletions, reviews });

      // Pull requests
      if (c > 0 && day !== "2026-12-28") {
        if ((3 * n + i) % 9 === 0) {
          const opened = addDays(day, -(n % 3));
          const num = prNo++;
          prs.push({
            id: `pr:F${num}`,
            repo: rm.id,
            repo_name: rm.name,
            slot: rm.slot,
            number: num,
            title: `Fixture PR ${num}`,
            state: "merged",
            opened_on: opened,
            merged_on: day,
            closed_on: null,
            reviewed: (n + i) % 3 !== 0,
            url: `https://github.com/${rm.id}/pull/${num}`,
          });
        }
        if ((5 * n + i) % 17 === 0) {
          const closed = day <= "2026-12-19" ? addDays(day, 2) : null;
          const num = prNo++;
          prs.push({
            id: `pr:F${num}`,
            repo: rm.id,
            repo_name: rm.name,
            slot: rm.slot,
            number: num,
            title: `Fixture PR ${num}`,
            state: closed ? "closed" : "open",
            opened_on: day,
            merged_on: null,
            closed_on: closed,
            reviewed: (n + i) % 2 === 0,
            url: `https://github.com/${rm.id}/pull/${num}`,
          });
        }
      }

      // CI runs
      if (c > 0) {
        const count = Math.ceil(c / 2);
        for (let j = 0; j < count; j++) {
          const failed = (n + i + j) % 11 === 0 && day !== "2026-12-28";
          const cancelled = !failed && (n + i + j) % 29 === 0;
          const result = failed ? "failed" : cancelled ? "cancelled" : "passed";
          const dur = rm.baseDur + 6 * ((n + j) % 7);
          const x = (37 * n + 211 * j + 17 * i) % 1440;
          const minute = day === "2026-12-28" ? x % 65 : x;
          const finishedAt = dayToMs(day) + minute * 60_000;
          const runNumber = 41000 + runSeq;
          const runId = 7300000000 + runSeq;
          runSeq++;
          runs.push({
            id: `run:${runId}`,
            run_id_num: runId,
            day,
            repo: rm.id,
            repo_name: rm.name,
            slot: rm.slot,
            workflow: rm.wf,
            run_number: runNumber,
            result,
            timed_out: false,
            duration_s: dur,
            finished_at: finishedAt,
            url: `https://github.com/${rm.id}/actions/runs/${runId}`,
          });
        }
      }
    }
    byDay.set(day, { state, repos: repoRows });
  }

  return { byDay, prs, runs };
}

const GH_BASE = buildGitHubBase();

// Assert §8.3 expected numbers!
{
  let hmTotal = 0;
  let uncovered = 0;
  for (const d of HEATMAP_DAYS) {
    const rec = GH_BASE.byDay.get(d);
    if (rec.state === "missing") uncovered++;
    else hmTotal += rec.repos.reduce((s, r) => s + r.commits, 0);
  }
  assert.equal(hmTotal, 1141, "heatmap total commits must be 1141");
  assert.equal(uncovered, 3, "uncovered days must be 3");
  assert.equal(GH_BASE.prs.length, 121, "PR total must be 121");
  const last7 = daysRange("2026-12-22", "2026-12-28");
  assert.deepEqual(
    last7.map((d) => GH_BASE.byDay.get(d).repos.reduce((s, r) => s + r.commits, 0)),
    [6, 3, 5, 6, 1, 1, 5],
  );
  const last30 = daysRange("2026-11-29", "2026-12-28");
  assert.equal(
    last30.reduce((s, d) => s + GH_BASE.byDay.get(d).repos.reduce((a, r) => a + r.commits, 0), 0),
    94,
  );
}

// ---- 3. Base Work Spend (§8.4) ----

const WORK_DAYS = daysRange("2026-08-31", "2026-12-28"); // 120 days

function hWeekend(x, iso) {
  return isWeekend(iso) ? Math.floor(x / 2) : x;
}

function buildWorkBase() {
  // Map: provider -> day -> { state, parts: [{id, name, cents, usageVal, unit, usageKind}] }
  const data = {
    anthropic: new Map(),
    openai: new Map(),
    openrouter: new Map(),
    aws: new Map(),
    fixed: new Map(),
  };

  for (const day of WORK_DAYS) {
    const n = dayOfYear0(day);
    const { d: dom } = parseIsoDay(day);
    const isToday = day === TODAY_UTC;
    const scaleToday = (weekdayVal) => Math.floor((weekdayVal * 35) / 100);

    // Anthropic
    const aRaw = [
      ["claude-opus", 520 + 35 * ((17 * n) % 9), 2700],
      ["claude-sonnet", 310 + 20 * ((11 * n) % 7), 11000],
      ["claude-haiku", 60 + 5 * ((5 * n) % 4), 56000],
    ];
    data.anthropic.set(day, {
      state: isToday ? "settling" : "complete",
      parts: aRaw.map(([id, wv, mult]) => {
        const cents = isToday ? scaleToday(wv) : hWeekend(wv, day);
        return { id, name: id, cents, usageVal: cents * mult, unit: "tokens", kind: "sum" };
      }),
    });

    // OpenAI
    const oRaw = [
      ["gpt-5", 150 + 10 * ((13 * n) % 8), 2900],
      ["gpt-5-mini", 45 + 4 * ((7 * n) % 5), 25000],
      ["text-embedding-3", 14 + (n % 3), 580000],
    ];
    data.openai.set(day, {
      state: isToday ? "open" : "complete",
      parts: oRaw.map(([id, wv, mult]) => {
        const cents = isToday ? scaleToday(wv) : hWeekend(wv, day);
        return { id, name: id, cents, usageVal: cents * mult, unit: "tokens", kind: "sum" };
      }),
    });

    // OpenRouter (from 2026-11-28 only)
    if (day >= "2026-11-28") {
      if (isToday) {
        data.openrouter.set(day, { state: "pending", parts: null });
      } else {
        const orRaw = [
          ["deepseek-chat", 36 + 3 * ((3 * n) % 5), 40000],
          ["qwen-coder", 26 + 2 * ((7 * n) % 4), 34000],
          ["gemini-flash", 16 + 2 * (n % 3), 73000],
        ];
        data.openrouter.set(day, {
          state: "complete",
          parts: orRaw.map(([id, wv, mult]) => {
            const cents = hWeekend(wv, day);
            return { id, name: id, cents, usageVal: cents * mult, unit: "tokens", kind: "sum" };
          }),
        });
      }
    }

    // AWS (estimated)
    data.aws.set(day, {
      state: isToday ? "open" : "estimated",
      parts: [
        { id: "Lightsail", name: "Lightsail", cents: 53, usageVal: 24, unit: "hours", kind: "sum" },
        { id: "S3", name: "S3", cents: 24 + Math.floor(n / 30), usageVal: 412, unit: "gb", kind: "level" },
        { id: "Route 53", name: "Route 53", cents: 13, usageVal: 3, unit: "zones", kind: "level" },
      ],
    });

    // Fixed bills
    const fixedParts = [];
    if (dom === 1) fixedParts.push({ id: "github", name: "GitHub", cents: 400, charged_on: day });
    if (dom === 5) fixedParts.push({ id: "claude-max", name: "Claude Max", cents: 10000, charged_on: day });
    if (dom === 12) fixedParts.push({ id: "chatgpt-plus", name: "ChatGPT Plus", cents: 2000, charged_on: day });
    data.fixed.set(day, { state: "complete", parts: fixedParts });
  }

  return data;
}

const WORK_BASE = buildWorkBase();

// Assert §8.4 December work totals!
{
  const dec = daysRange("2026-12-01", "2026-12-28");
  const sumProv = (id) =>
    dec.reduce((s, d) => {
      const rec = WORK_BASE[id].get(d);
      if (!rec?.parts) return s;
      return s + rec.parts.reduce((a, p) => a + p.cents, 0);
    }, 0);
  assert.equal(sumProv("anthropic"), 25650);
  assert.equal(sumProv("openai"), 5912);
  assert.equal(sumProv("openrouter"), 2037);
  assert.equal(sumProv("aws"), 2830);
  assert.equal(sumProv("fixed"), 12400);
  assert.equal(25650 + 5912 + 2037 + 2830 + 12400, 48829);
}

// ---- 4. Base Wealth & FX (§8.6) ----

const WEALTH_DAYS = daysRange("2025-12-23", "2026-12-28");
const WEALTH_TRADING_DAYS = WEALTH_DAYS.filter((d) => d <= "2026-12-24" && isTradingDay(d));

function buildFxAndPrices() {
  const fx = new Map(); // day -> rate5 (scaled by 100000 BigInt)
  const dbsPx = new Map(); // day -> cents BigInt
  const qqqPx = new Map(); // day -> cents BigInt
  const ethPx = new Map(); // day -> cents BigInt

  const totalTrading = WEALTH_TRADING_DAYS.length;
  for (let idx = 0; idx < totalTrading; idx++) {
    const day = WEALTH_TRADING_DAYS[idx];
    const k = BigInt(totalTrading - 1 - idx); // k=0 on 2026-12-24
    fx.set(day, 130025n + 10n * k);
    dbsPx.set(day, 6084n - 3n * k);
    if (day < "2026-06-08" || day > "2026-06-19") {
      qqqPx.set(day, 67726n - 25n * k);
    }
  }
  for (const day of WEALTH_DAYS) {
    const d = BigInt(Math.round((dayToMs("2026-12-28") - dayToMs(day)) / DAY_MS));
    ethPx.set(day, 152292n + 250n * d);
  }
  return { fx, dbsPx, qqqPx, ethPx };
}

const MARKET_BASE = buildFxAndPrices();

const HOLDINGS_BASE = [
  {
    id: "sgd", account: "DBS savings", name: "SGD cash", class: "cash", className: "Cash", classSlot: 1,
    ccy: "SGD", liquid: true, kind: "manual", opened_on: "2025-12-23",
    balances: [
      ["2025-12-23", 612000n], ["2026-05-04", 531040n], ["2026-10-01", 390577n], ["2026-12-27", 439814n],
    ],
  },
  {
    id: "usd", account: "Brokerage", name: "USD cash", class: "cash", className: "Cash", classSlot: 1,
    ccy: "USD", liquid: true, kind: "manual", opened_on: "2025-12-23",
    balances: [
      ["2025-12-23", 4680000n], ["2026-03-02", 4895000n], ["2026-08-17", 5041020n], ["2026-12-27", 5133255n],
    ],
  },
  {
    id: "dbs", account: "Brokerage", name: "DBS", class: "equities", className: "Equities", classSlot: 2,
    ccy: "SGD", liquid: true, kind: "market", symbol: "D05.SI", price_configured: "yahoo",
    opened_on: "2025-12-23", qtyNum: 3000n, qtyDen: 10n, qtyStr: "300", costCents: 1236000n,
  },
  {
    id: "qqq", account: "Brokerage", name: "QQQ", class: "equities", className: "Equities", classSlot: 2,
    ccy: "USD", liquid: true, kind: "market", symbol: "QQQ", price_configured: "yahoo",
    opened_on: "2025-12-23", qtyNum: 130n, qtyDen: 10n, qtyStr: "13", costCents: 647530n,
  },
  {
    id: "eth", account: "Crypto wallet", name: "ETH", class: "crypto", className: "Crypto", classSlot: 3,
    ccy: "USD", liquid: true, kind: "market", symbol: "ethereum", price_configured: "coingecko",
    opened_on: "2025-12-23", qtyNum: 133n, qtyDen: 10n, qtyStr: "13.3", costCents: 2410000n,
  },
  {
    id: "cpf", account: "CPF", name: "CPF", class: "cpf", className: "CPF", classSlot: 4,
    ccy: "SGD", liquid: false, kind: "manual", opened_on: "2025-12-23",
    balances: [
      ["2025-12-23", 4430000n], ["2026-03-14", 4650000n], ["2026-06-10", 4880000n], ["2026-09-12", 5100000n],
    ],
  },
  {
    id: "prop", account: "Property", name: "Home equity", class: "property", className: "Property", classSlot: 5,
    ccy: "SGD", liquid: false, kind: "manual", opened_on: "2025-12-23",
    balances: [
      ["2025-12-23", 11600000n], ["2026-12-01", 12000000n],
    ],
  },
];

const SNAPSHOT_HOLES = new Set(["2026-05-29", "2026-05-30", "2026-05-31"]);

function rate5ToStr(r5) {
  return `${r5 / 100000n}.${String(r5 % 100000n).padStart(5, "0")}`;
}

function lookupCarry(map, day, maxCarry = 5) {
  for (let back = 0; back <= maxCarry; back++) {
    const d = addDays(day, -back);
    if (map.has(d)) return { day: d, value: map.get(d) };
  }
  return null;
}

function computeWealthState(opts = {}) {
  const holdings = opts.holdings ?? HOLDINGS_BASE.map((h) => ({ ...h, balances: h.balances ? h.balances.map((b) => [...b]) : undefined }));
  const fxMap = opts.fxMap ?? MARKET_BASE.fx;
  const dbsMap = opts.dbsMap ?? MARKET_BASE.dbsPx;
  const qqqMap = opts.qqqMap ?? MARKET_BASE.qqqPx;
  const ethMap = opts.ethMap ?? MARKET_BASE.ethPx;
  const manualPrices = opts.manualPrices ?? new Map(); // `${symbol}:${ccy}:${day}` -> cents

  const priceLookup = (h, day) => {
    const srcMap = h.symbol === "D05.SI" ? dbsMap : h.symbol === "QQQ" ? qqqMap : ethMap;
    for (let back = 0; back <= 5; back++) {
      const d = addDays(day, -back);
      const mKey = `${h.symbol}:${h.ccy}:${d}`;
      if (manualPrices.has(mKey)) {
        return { day: d, cents: manualPrices.get(mKey), source: "manual" };
      }
      if (h.price_configured !== "manual" && srcMap && srcMap.has(d)) {
        return { day: d, cents: srcMap.get(d), source: h.price_configured };
      }
    }
    return null;
  };

  const evaluateDay = (day, reqCcy, reqScope) => {
    if (SNAPSHOT_HOLES.has(day) && !opts.noHoles) {
      return { missing: true, partial: false, totalCents: null, fx: null, rows: [] };
    }
    const fxHit = lookupCarry(fxMap, day, 5);
    let totalCents = 0n;
    let valuedCount = 0;
    let partial = false;
    const rows = [];

    for (const h of holdings) {
      if (reqScope === "liquid" && !h.liquid) continue;
      if (day < h.opened_on) continue;

      if (h.kind === "manual") {
        let latest = null;
        for (const [bDay, bCents] of h.balances) {
          if (bDay <= day) latest = { day: bDay, cents: bCents };
        }
        if (!latest) {
          partial = true;
          rows.push({ h, state: "no_balance", nativeCents: null, valueCents: null, unitPriceCents: null, priceDay: null, priceSource: null });
          continue;
        }
        let valCents = latest.cents;
        if (h.ccy !== reqCcy) {
          if (!fxHit) {
            partial = true;
            rows.push({ h, state: "fx_missing", nativeCents: latest.cents, valueCents: null, unitPriceCents: null, priceDay: null, priceSource: null });
            continue;
          }
          valCents = reqCcy === "SGD"
            ? divRoundHalfUp(latest.cents * fxHit.value, 100000n)
            : divRoundHalfUp(latest.cents * 100000n, fxHit.value);
        }
        totalCents += valCents;
        valuedCount++;
        rows.push({ h, state: "ok", nativeCents: latest.cents, valueCents: valCents, unitPriceCents: null, priceDay: latest.day, priceSource: "manual" });
      } else {
        const px = priceLookup(h, day);
        if (!px) {
          partial = true;
          rows.push({ h, state: "price_missing", nativeCents: null, valueCents: null, unitPriceCents: null, priceDay: null, priceSource: null });
          continue;
        }
        const nativeCents = divRoundHalfUp(h.qtyNum * px.cents, h.qtyDen);
        let valCents = nativeCents;
        if (h.ccy !== reqCcy) {
          if (!fxHit) {
            partial = true;
            rows.push({ h, state: "fx_missing", nativeCents, valueCents: null, unitPriceCents: px.cents, priceDay: px.day, priceSource: px.source });
            continue;
          }
          valCents = reqCcy === "SGD"
            ? divRoundHalfUp(nativeCents * fxHit.value, 100000n)
            : divRoundHalfUp(nativeCents * 100000n, fxHit.value);
        }
        totalCents += valCents;
        valuedCount++;
        rows.push({ h, state: "ok", nativeCents, valueCents: valCents, unitPriceCents: px.cents, priceDay: px.day, priceSource: px.source });
      }
    }

    return {
      missing: false,
      partial,
      totalCents: valuedCount > 0 ? totalCents : null,
      fx: fxHit,
      rows,
    };
  };

  return { holdings, evaluateDay, fxMap, dbsMap, qqqMap, ethMap, manualPrices };
}

// Assert §8.6 expected Wealth totals!
{
  const ws = computeWealthState();
  const todayAll = ws.evaluateDay(TODAY_LOCAL, "SGD", "all");
  assert.equal(todayAll.totalCents, 29817955n, "Total assets SGD must be 298,179.55");
  const todayLiq = ws.evaluateDay(TODAY_LOCAL, "SGD", "liquid");
  assert.equal(todayLiq.totalCents, 12717955n, "Liquid assets SGD must be 127,179.55");
  assert.equal(todayAll.totalCents - todayLiq.totalCents, 17100000n, "Illiquid must be 171,000.00");

  // Partial QQQ check (§8.7)
  const qqqCut = new Map([...MARKET_BASE.qqqPx.entries()].filter(([d]) => d <= "2026-12-18"));
  const wsPartial = computeWealthState({ qqqMap: qqqCut });
  const partialToday = wsPartial.evaluateDay(TODAY_LOCAL, "SGD", "all");
  assert.equal(partialToday.totalCents, 28673165n, "partial-qqq headline must be 286,731.65");

  // Missing FX check (§8.9)
  const fxCut = new Map([...MARKET_BASE.fx.entries()].filter(([d]) => d < "2026-12-14"));
  const wsNoFx = computeWealthState({ fxMap: fxCut });
  const noFxToday = wsNoFx.evaluateDay(TODAY_LOCAL, "SGD", "all");
  assert.equal(noFxToday.totalCents, 19365014n, "missing-fx headline must be 193,650.14");
}

// ---- 5. Base Personal Ledger (§8.5) ----

const SEEDED_CATEGORIES = [
  "Groceries",
  "Dining",
  "Transport",
  "Utilities",
  "Subscriptions",
  "Health",
  "Shopping",
  "Travel",
];

const SEEDED_RULES = [
  { id: "1", pattern: "NTUC", category: "Groceries", flow: null },
  { id: "2", pattern: "COLD STORAGE", category: "Groceries", flow: null },
  { id: "3", pattern: "SHENG SIONG", category: "Groceries", flow: null },
  { id: "4", pattern: "YA KUN", category: "Dining", flow: null },
  { id: "5", pattern: "DIN TAI FUNG", category: "Dining", flow: null },
  { id: "6", pattern: "HAWKER", category: "Dining", flow: null },
  { id: "7", pattern: "PS.CAFE", category: "Dining", flow: null },
  { id: "8", pattern: "BURNT ENDS", category: "Dining", flow: null },
  { id: "9", pattern: "GRAB", category: "Transport", flow: null },
  { id: "10", pattern: "SIMPLYGO", category: "Transport", flow: null },
  { id: "11", pattern: "SINGTEL", category: "Utilities", flow: null },
  { id: "12", pattern: "SP GROUP", category: "Utilities", flow: null },
  { id: "13", pattern: "NETFLIX", category: "Subscriptions", flow: null },
  { id: "14", pattern: "SPOTIFY", category: "Subscriptions", flow: null },
  { id: "15", pattern: "ICLOUD", category: "Subscriptions", flow: null },
  { id: "16", pattern: "YOUTUBE", category: "Subscriptions", flow: null },
  { id: "17", pattern: "DISNEY", category: "Subscriptions", flow: null },
  { id: "18", pattern: "STRAVA", category: "Subscriptions", flow: null },
  { id: "19", pattern: "SIMPLY FITNESS", category: "Health", flow: null },
  { id: "20", pattern: "GUARDIAN", category: "Health", flow: null },
  { id: "21", pattern: "RAFFLES MEDICAL", category: "Health", flow: null },
  { id: "22", pattern: "MUJI", category: "Shopping", flow: null },
  { id: "23", pattern: "CHALLENGER", category: "Shopping", flow: null },
  { id: "24", pattern: "UNIQLO", category: "Shopping", flow: null },
  { id: "25", pattern: "SCOOT", category: "Travel", flow: null },
  { id: "26", pattern: "SALARY", category: null, flow: "income" },
  { id: "27", pattern: "CARD REPAYMENT", category: null, flow: "transfer" },
  { id: "28", pattern: "ANTHROPIC", category: null, flow: "work" },
];

function matchRule(merchant, rules = SEEDED_RULES) {
  const up = merchant.toUpperCase();
  return rules.find((r) => up.includes(r.pattern.toUpperCase())) ?? null;
}

function ledgerAmt(lo, span, k, dom, month) {
  return lo + 5 * ((37 * dom + 11 * month + 7 * k) % span);
}

function buildBaseLedgerRows() {
  // Ordered strictly per §8.1: Oct, Nov, Dec; inside month by day, then table order, manual row after bank rows of its day.
  const rowsByMonth = { 10: [], 11: [], 12: [] };
  let tableOrder = 0;
  const push = (month, dom, merchant, category, amountCents, opts = {}) => {
    const day = `2026-${String(month).padStart(2, "0")}-${String(dom).padStart(2, "0")}`;
    const flow = opts.flow ?? (amountCents > 0 ? "refund" : "spend");
    const origin = opts.origin ?? "csv";
    let category_source = null;
    if (opts.category_source !== undefined) {
      category_source = opts.category_source;
    } else if (category) {
      if (merchant === "Shopee") category_source = { by: "manual" };
      else {
        const r = matchRule(merchant);
        category_source = r && r.category ? { by: "rule", pattern: r.pattern } : { by: "manual" };
      }
    }
    rowsByMonth[month].push({
      dom,
      isManual: origin === "manual" ? 1 : 0,
      order: tableOrder++,
      account: opts.account ?? "dbs-savings",
      day,
      merchant,
      description: merchant,
      amountCents: BigInt(amountCents),
      ccy: "SGD",
      flow,
      category: flow === "spend" || flow === "refund" ? category : null,
      category_source,
      origin,
      provisional: origin === "manual",
      duplicate_of: null,
      superseded: false,
      note: opts.note ?? "",
      version: 1,
    });
  };

  for (const month of [10, 11, 12]) {
    const full = month < 12;
    const subs = [
      [3, "Netflix", month === 12 ? 2598 : 2298],
      [8, "Spotify", 1198],
      [14, "iCloud+", 1398],
      [19, "YouTube Premium", 1198],
      [22, "Disney+", 1898],
      [30, "Strava", 998],
    ];
    for (const [d, m, a] of subs) {
      if (full || d <= 26) push(month, d, m, "Subscriptions", -a);
    }
    push(month, 11, "Simply Fitness", "Health", -2990);
    push(month, 6, "Singtel", "Utilities", -5780);
    push(month, 24, "Salary", null, 720000, { flow: "income" });

    for (const dom of full ? [2, 5, 9, 13, 17, 22, 27] : [2, 5, 9, 13]) {
      const m = ["NTUC FairPrice", "Cold Storage", "Sheng Siong"][(dom + month) % 3];
      push(month, dom, m, "Groceries", -ledgerAmt(3200, 1280, 1, dom, month));
    }
    for (const dom of full ? [1, 4, 7, 8, 12, 14, 18, 21, 25, 29] : [1, 4, 7, 8, 12, 14]) {
      const m = ["Ya Kun Kaya Toast", "Din Tai Fung", "Hawker centre", "PS.Cafe"][(dom + month) % 4];
      push(month, dom, m, "Dining", -ledgerAmt(700, 1420, 2, dom, month));
    }
    for (const dom of full ? [3, 6, 10, 13, 17, 20, 26] : [3, 6, 10, 13]) {
      const m = ["Grab ride", "SimplyGo"][(dom + month) % 2];
      push(month, dom, m, "Transport", -ledgerAmt(900, 360, 3, dom, month));
    }
    for (const dom of full ? [6, 12, 21] : [6, 12]) {
      const m = ["Shopee", "Muji", "Challenger"][(dom + month) % 3];
      push(month, dom, m, "Shopping", -ledgerAmt(3500, 1700, 4, dom, month));
    }
    if (full) {
      push(month, 19, "SP Group", "Utilities", month === 10 ? -15110 : -14830);
      push(month, 18, "Guardian", "Health", -ledgerAmt(2000, 800, 5, 18, month));
      push(month, 23, "Card repayment", null, -131000, { flow: "transfer" });
    }
  }

  // December extra rows
  const decExtras = [
    [26, "NTUC FairPrice", "Groceries", -6485, {}],
    [26, "PAYNOW 8841 LIM", null, -12800, {}],
    [25, "Burnt Ends", "Dining", -18620, { _tag: "burnt_bank" }],
    [25, "Grab ride", "Transport", -1840, {}],
    [24, "Burnt Ends", "Dining", -18620, { origin: "manual", category_source: { by: "manual" }, note: "Birthday dinner", _tag: "burnt_manual" }],
    [24, "SQ *KIOSK 0291", null, -1990, {}],
    [24, "Uniqlo Orchard", "Shopping", 3990, { flow: "refund", note: "Returned one item" }],
    [23, "Card repayment", null, -142050, { flow: "transfer" }],
    [22, "Uniqlo Orchard", "Shopping", -8970, {}],
    [22, "Cold Storage", "Groceries", -4130, {}],
    [21, "AMZN MKTP SG", null, -6350, {}],
    [20, "Scoot", "Travel", -42800, {}],
    [19, "SP Group", "Utilities", -15680, {}],
    [18, "Raffles Medical", "Health", -8500, {}],
    [17, "HNH TRADING PL", null, -4780, {}],
    [16, "Anthropic", null, -6501, { flow: "work" }],
    [15, "SimplyGo", "Transport", -2215, {}],
    [10, "SQ *KIOSK 0174", null, -1250, {}],
  ];
  for (const [d, m, c, a, opts] of decExtras) {
    const { _tag, ...rest } = opts;
    push(12, d, m, c, a, rest);
    if (_tag) rowsByMonth[12][rowsByMonth[12].length - 1]._tag = _tag;
  }

  let nextId = 1;
  const all = [];
  for (const month of [10, 11, 12]) {
    rowsByMonth[month].sort((a, b) => a.dom - b.dom || a.isManual - b.isManual || a.order - b.order);
    for (const r of rowsByMonth[month]) {
      r.id = String(nextId++);
      all.push(r);
    }
  }

  // Link duplicate Burnt Ends
  const burntBank = all.find((r) => r._tag === "burnt_bank");
  const burntManual = all.find((r) => r._tag === "burnt_manual");
  burntManual.duplicate_of = burntBank.id;

  return all;
}

const LEDGER_BASE = buildBaseLedgerRows();

// Assert §8.5 expected IDs and totals!
{
  assert.equal(LEDGER_BASE.length, 120, "Ledger base must have 120 rows");
  assert.equal(LEDGER_BASE.find((r) => r.id === "93").merchant, "SQ *KIOSK 0174", "id 93 must be 10 Dec SQ *KIOSK 0174");
  assert.equal(LEDGER_BASE.find((r) => r.id === "108").merchant, "AMZN MKTP SG", "id 108 must be 21 Dec AMZN MKTP SG");
  assert.equal(LEDGER_BASE.find((r) => r.id === "114").merchant, "SQ *KIOSK 0291", "id 114 must be 24 Dec SQ *KIOSK 0291");
  assert.equal(LEDGER_BASE.find((r) => r.id === "116").merchant, "Burnt Ends", "id 116 must be manual Burnt Ends");
  assert.equal(LEDGER_BASE.find((r) => r.id === "116").origin, "manual");
  assert.equal(LEDGER_BASE.find((r) => r.id === "117").merchant, "Burnt Ends", "id 117 must be bank Burnt Ends");
  assert.equal(LEDGER_BASE.find((r) => r.id === "117").origin, "csv");
  const spendOf = (m, maxDay = 31) =>
    LEDGER_BASE.filter(
      (r) =>
        r.day.startsWith(`2026-${String(m).padStart(2, "0")}`) &&
        Number(r.day.slice(8)) <= maxDay &&
        !r.superseded &&
        !r.duplicate_of &&
        (r.flow === "spend" || r.flow === "refund"),
    ).reduce((s, r) => s - r.amountCents, 0n);
  assert.equal(spendOf(10), 149953n, "Oct spend 1,499.53");
  assert.equal(spendOf(11), 149413n, "Nov spend 1,494.13");
  assert.equal(spendOf(11, 26), 132840n, "Nov 1-26 spend 1,328.40");
  assert.equal(spendOf(12), 206625n, "Dec spend 2,066.25");
}

// ---- 6. Response Builders ----

function todayClock() {
  return { utc: TODAY_UTC, local: TODAY_LOCAL, utc_offset_minutes: OFFSET_MIN };
}

function makeBaseSources(opts = {}) {
  const mk = (id, name, kind, overrides = {}) => ({
    id,
    name,
    kind,
    status: "current",
    flags: [],
    day_basis: kind === "fx" || kind === "prices" || kind === "ledger" || kind === "manual" ? "local" : "utc",
    covered_through: "2026-12-28",
    data_as_of: null,
    last_attempt_at: null,
    last_success_at: null,
    last_failure_at: null,
    last_incomplete_at: null,
    next_attempt_at: null,
    error: null,
    note: null,
    ...overrides,
  });

  const base = [
    mk("github", "GitHub", "activity", {
      flags: ["open"],
      data_as_of: Date.parse("2026-12-28T01:05:00Z"),
      last_attempt_at: Date.parse("2026-12-28T01:05:00Z"),
      last_success_at: Date.parse("2026-12-28T01:05:00Z"),
      next_attempt_at: Date.parse("2026-12-28T02:05:00Z"),
    }),
    mk("anthropic", "Anthropic", "work", {
      status: "partial",
      flags: ["settling"],
      data_as_of: Date.parse("2026-12-27T21:00:00Z"),
      last_attempt_at: Date.parse("2026-12-28T01:02:00Z"),
      last_success_at: Date.parse("2026-12-28T01:02:00Z"),
      next_attempt_at: Date.parse("2026-12-28T02:02:00Z"),
      note: "Settles in about 4 h, up to 24 h",
    }),
    mk("openai", "OpenAI", "work", {
      flags: ["open"],
      data_as_of: Date.parse("2026-12-28T01:02:00Z"),
      last_attempt_at: Date.parse("2026-12-28T01:02:00Z"),
      last_success_at: Date.parse("2026-12-28T01:02:00Z"),
      next_attempt_at: Date.parse("2026-12-28T02:02:00Z"),
      note: "Daily cost buckets, UTC",
    }),
    mk("openrouter", "OpenRouter", "work", {
      status: "partial",
      flags: ["pending"],
      data_as_of: Date.parse("2026-12-27T23:59:59Z"),
      last_attempt_at: Date.parse("2026-12-28T01:00:00Z"),
      last_success_at: Date.parse("2026-12-28T01:00:00Z"),
      next_attempt_at: Date.parse("2026-12-29T01:00:00Z"),
      note: "Today is pending until the UTC day closes",
    }),
    mk("aws", "AWS", "work", {
      flags: ["estimated", "open"],
      data_as_of: Date.parse("2026-12-28T01:00:00Z"),
      last_attempt_at: Date.parse("2026-12-28T01:00:00Z"),
      last_success_at: Date.parse("2026-12-28T01:00:00Z"),
      next_attempt_at: Date.parse("2026-12-29T01:00:00Z"),
      note: "Estimated until the month is invoiced",
    }),
    mk("fixed", "Fixed bills", "work", {
      flags: ["manual"],
      data_as_of: Date.parse("2026-12-28T00:00:00Z"),
      last_attempt_at: Date.parse("2026-12-28T00:00:00Z"),
      last_success_at: Date.parse("2026-12-28T00:00:00Z"),
      next_attempt_at: Date.parse("2026-12-29T00:00:00Z"),
      note: "Posted on the charge date, from config",
    }),
    mk("fx", "USD / SGD", "fx", {
      flags: ["open"],
      data_as_of: Date.parse("2026-12-24T15:59:59Z"),
      last_attempt_at: Date.parse("2026-12-27T22:30:00Z"),
      last_success_at: Date.parse("2026-12-27T22:30:00Z"),
      next_attempt_at: Date.parse("2026-12-28T22:30:00Z"),
    }),
    mk("yahoo", "Yahoo Finance", "prices", {
      flags: ["open"],
      data_as_of: Date.parse("2026-12-24T15:59:59Z"),
      last_attempt_at: Date.parse("2026-12-27T23:00:00Z"),
      last_success_at: Date.parse("2026-12-27T23:00:00Z"),
      next_attempt_at: Date.parse("2026-12-28T23:00:00Z"),
    }),
    mk("coingecko", "CoinGecko", "prices", {
      flags: ["open"],
      data_as_of: Date.parse("2026-12-27T23:00:00Z"),
      last_attempt_at: Date.parse("2026-12-27T23:00:00Z"),
      last_success_at: Date.parse("2026-12-27T23:00:00Z"),
      next_attempt_at: Date.parse("2026-12-28T23:00:00Z"),
    }),
    mk("manual:sgd", "SGD cash", "manual", { flags: ["manual"], covered_through: "2026-12-27" }),
    mk("manual:usd", "USD cash", "manual", { flags: ["manual"], covered_through: "2026-12-27" }),
    mk("manual:cpf", "CPF", "manual", { status: "stale", flags: ["manual", "overdue"], covered_through: "2026-09-12" }),
    mk("manual:prop", "Home equity", "manual", { flags: ["manual"], covered_through: "2026-12-01" }),
    mk("dbs_csv", "DBS CSV", "ledger", { covered_through: "2026-12-26" }),
  ];

  if (opts.patch) opts.patch(base);
  // A balance or an import has a time too: that of the entry (12:00 local on its day, or now) and of the file.
  for (const src of base.filter((x) => x.kind === "manual" || x.kind === "ledger")) {
    const day = src.covered_through;
    const imported = { "2026-12-26": "2026-12-27T02:00:00Z", "2026-11-30": "2026-12-01T02:00:00Z" }[day];
    const at =
      src.status === "not_configured" || (src.kind === "manual" && !day)
        ? null
        : src.kind === "ledger"
          ? Date.parse(imported ?? T_ISO)
          : Date.parse(day === TODAY_LOCAL ? T_ISO : `${day}T04:00:00Z`);
    Object.assign(src, { last_attempt_at: at, last_success_at: at });
  }
  return base;
}

function buildSourcesResponse(sources, issues, review) {
  const worst = issues.some((i) => i.level === "crit")
    ? "crit"
    : issues.length > 0
      ? "warn"
      : "ok";
  return {
    as_of: T_MS,
    today: todayClock(),
    sources,
    errors: {},
    issues,
    to_check: issues.length,
    worst,
    review,
  };
}

function buildWorkResponse(opts = {}) {
  const rangeToken = opts.range ?? "mtd";
  const includeFixed = opts.fixed !== false;
  const budgets = {
    anthropic: opts.budgets?.anthropic ?? 35000n,
    openai: opts.budgets?.openai ?? 12000n,
    openrouter: opts.budgets?.openrouter ?? 4000n,
    aws: opts.budgets?.aws ?? 2500n,
    fixed: opts.budgets?.fixed ?? 16500n,
  };
  const decDays = daysRange("2026-12-01", "2026-12-28");
  const novDays = daysRange("2026-11-01", "2026-11-28");
  const sources = makeBaseSources(opts.sourcePatch ? { patch: opts.sourcePatch } : {});
  const workSources = sources.filter((s) => s.kind === "work" || s.id === "github" || s.id === "fx");

  const provDefs = [
    { id: "anthropic", name: "Anthropic", slot: 1, part_label: "model", usage_label: "tokens", partOrder: ["claude-opus", "claude-sonnet", "claude-haiku"] },
    { id: "openai", name: "OpenAI", slot: 2, part_label: "model", usage_label: "tokens", partOrder: ["gpt-5", "gpt-5-mini", "text-embedding-3"] },
    { id: "openrouter", name: "OpenRouter", slot: 3, part_label: "model", usage_label: "tokens", partOrder: ["deepseek-chat", "qwen-coder", "gemini-flash"] },
    { id: "aws", name: "AWS", slot: 4, part_label: "service", usage_label: "usage", partOrder: ["Lightsail", "S3", "Route 53"] },
    { id: "fixed", name: "Fixed bills", slot: 5, part_label: "bill", usage_label: "charged", partOrder: ["claude-max", "chatgpt-plus", "github"] },
  ];

  const excludes = [];
  const pending = [];
  const provisional = [];
  const estimated = [{ source: "aws", name: "AWS" }];

  const getDayData = (pid, day) => {
    if (opts.unsetOpenRouter && pid === "openrouter") return null;
    if (opts.awaitingFixed && pid === "fixed") return null;
    if (opts.staleAws && pid === "aws") {
      if (day >= "2026-12-27") return null;
      const base = WORK_BASE.aws.get(day);
      if (day === "2026-12-26") return { state: "incomplete", parts: base.parts };
      return base;
    }
    if (opts.errorOpenai && pid === "openai" && day === "2026-12-28") return null;
    if (opts.gapAnthropic10Dec && pid === "anthropic" && day === "2026-12-10") return null;
    const rec = WORK_BASE[pid].get(day);
    if (!rec) return null;
    if (opts.missingUsageGpt5 && pid === "openai" && day >= "2026-12-01") {
      return {
        ...rec,
        parts: rec.parts.map((p) => (p.id === "gpt-5" ? { ...p, usageVal: null } : p)),
      };
    }
    return rec;
  };

  const providers = [];
  let monthSpent = 0n;
  let monthHasAny = false;
  let monthBudget = 0n;
  let monthProjSum = 0n;
  let anyProj = false;
  let projPartial = false;

  for (const def of provDefs) {
    const src = sources.find((s) => s.id === def.id);
    const bud = budgets[def.id];

    if (src.status === "not_configured") {
      excludes.push({ source: def.id, name: def.name, reason: "not_configured", from: null, to: null });
      providers.push({
        id: def.id, name: def.name, slot: def.slot,
        status: "not_configured", flags: [], note: src.note, error: null,
        last_success_at: null, next_attempt_at: null,
        spent: null, budget: null, percent: null, budget_state: "unknown",
        through: null, settled_days: 0, projection: null,
        part_label: def.part_label, usage_label: def.usage_label,
        parts: [], previous: { from: "2026-11-01", to: "2026-11-28", amount: null }, change_percent: null,
      });
      continue;
    }

    monthBudget += bud;

    if (def.id === "fixed") {
      if (opts.awaitingFixed) {
        excludes.push({ source: "fixed", name: "Fixed bills", reason: "awaiting", from: "2026-12-01", to: "2026-12-28" });
        const fixedNames = { "claude-max": "Claude Max", "chatgpt-plus": "ChatGPT Plus", github: "GitHub" };
        providers.push({
          id: "fixed", name: "Fixed bills", slot: 5,
          status: "partial", flags: ["awaiting", "manual"], note: src.note, error: null,
          last_success_at: null, next_attempt_at: null,
          spent: null, budget: centsToStr(bud), percent: null, budget_state: "unknown",
          through: null, settled_days: 0, projection: "124.00",
          part_label: "bill", usage_label: "charged",
          parts: def.partOrder.map((id) => ({
            id, name: fixedNames[id], spent: null, share: null, usage: null,
            charged_on: null, due: null, previous: null, change_percent: null,
          })),
          previous: { from: "2026-11-01", to: "2026-11-28", amount: null }, change_percent: null,
        });
        monthProjSum += 12400n;
        continue;
      }

      const billParts = [
        { id: "claude-max", name: "Claude Max", cents: 10000n, charged_on: "2026-12-05", prev: 10000n },
        { id: "chatgpt-plus", name: "ChatGPT Plus", cents: 2000n, charged_on: "2026-12-12", prev: 2000n },
        { id: "github", name: "GitHub", cents: 400n, charged_on: "2026-12-01", prev: 400n },
      ];
      const shares = sharesTenths(billParts.map((b) => b.cents));
      const fixedSpent = 12400n;
      monthSpent += fixedSpent;
      monthHasAny = true;
      monthProjSum += fixedSpent;
      const pct = percentDisplay(fixedSpent, bud);
      providers.push({
        id: "fixed", name: "Fixed bills", slot: 5,
        status: src.status, flags: src.flags, note: src.note, error: src.error,
        last_success_at: src.last_success_at, next_attempt_at: src.next_attempt_at,
        spent: centsToStr(fixedSpent), budget: centsToStr(bud), percent: pct,
        budget_state: fixedSpent > bud ? "over" : fixedSpent === bud ? "at" : pct >= 80 ? "near" : "on_track",
        through: "2026-12-28", settled_days: 28, projection: centsToStr(fixedSpent),
        part_label: "bill", usage_label: "charged",
        parts: billParts.map((b, i) => ({
          id: b.id, name: b.name, spent: centsToStr(b.cents), share: shares[i],
          usage: null, charged_on: b.charged_on, due: null,
          previous: centsToStr(b.prev), change_percent: 0,
        })),
        previous: { from: "2026-11-01", to: "2026-11-28", amount: "124.00" },
        change_percent: 0,
      });
      continue;
    }

    // Usage provider
    let pSpent = 0n;
    let pHasAny = false;
    let settledSum = 0n;
    let settledDays = 0;
    let pHasGap = false;
    const partCur = new Map(def.partOrder.map((id) => [id, { cents: 0n, usageSum: 0n, usageLevel: null, unit: null, kind: null, hasUsage: false }]));

    for (const day of decDays) {
      const rec = getDayData(def.id, day);
      if (!rec) {
        pHasGap = true;
        continue;
      }
      if (rec.state === "pending") {
        pending.push({ source: def.id, name: def.name, day });
        continue;
      }
      if (rec.state === "incomplete") {
        pHasGap = true;
      }
      if (rec.state === "open" || rec.state === "settling") {
        provisional.push({ source: def.id, name: def.name, day, reason: rec.state });
      }
      if (rec.parts) {
        for (const pt of rec.parts) {
          const acc = partCur.get(pt.id);
          acc.cents += BigInt(pt.cents);
          pSpent += BigInt(pt.cents);
          pHasAny = true;
          if (pt.usageVal !== null && pt.usageVal !== undefined) {
            acc.hasUsage = true;
            acc.unit = pt.unit;
            acc.kind = pt.kind;
            if (pt.kind === "level") acc.usageLevel = BigInt(pt.usageVal);
            else acc.usageSum += BigInt(pt.usageVal);
          }
        }
        if (rec.state === "complete" || rec.state === "estimated") {
          settledDays++;
          for (const pt of rec.parts) settledSum += BigInt(pt.cents);
        }
      }
    }

    if (opts.staleAws && def.id === "aws") {
      excludes.push({ source: "aws", name: "AWS", reason: "incomplete", from: "2026-12-26", to: "2026-12-26" });
      excludes.push({ source: "aws", name: "AWS", reason: "stale", from: "2026-12-27", to: "2026-12-28" });
    }
    if (opts.errorOpenai && def.id === "openai") {
      excludes.push({ source: "openai", name: "OpenAI", reason: "error", from: "2026-12-28", to: "2026-12-28" });
    }
    if (opts.gapAnthropic10Dec && def.id === "anthropic") {
      excludes.push({ source: "anthropic", name: "Anthropic", reason: "missing", from: "2026-12-10", to: "2026-12-10" });
    }

    // Previous 1–28 Nov
    let prevGap = pHasGap;
    let prevSum = 0n;
    const partPrev = new Map(def.partOrder.map((id) => [id, 0n]));
    for (const day of novDays) {
      const rec = getDayData(def.id, day);
      if (!rec || !rec.parts) {
        prevGap = true;
        break;
      }
      for (const pt of rec.parts) {
        partPrev.set(pt.id, partPrev.get(pt.id) + BigInt(pt.cents));
        prevSum += BigInt(pt.cents);
      }
    }

    if (pHasAny) {
      monthSpent += pSpent;
      monthHasAny = true;
    }

    const proj = settledDays > 0 ? divRoundHalfUp(settledSum * 31n, BigInt(settledDays)) : null;
    if (proj !== null) {
      monthProjSum += proj;
      anyProj = true;
    } else {
      projPartial = true;
    }

    const pct = pHasAny ? percentDisplay(pSpent, bud) : null;
    const bState = !pHasAny
      ? "unknown"
      : pSpent > bud
        ? "over"
        : pSpent === bud
          ? "at"
          : pHasGap || src.status === "stale" || src.status === "error"
            ? "incomplete"
            : pct >= 80
              ? "near"
              : "on_track";

    const partCentsArr = def.partOrder.map((id) => partCur.get(id).cents);
    const shares = sharesTenths(partCentsArr);
    const partsOut = def.partOrder.map((id, i) => {
      const pc = partCur.get(id);
      const prevC = prevGap ? null : partPrev.get(id);
      const chg = prevC !== null && prevC > 0n ? Number(divRoundHalfUp((pc.cents - prevC) * 100n, prevC)) : null;
      return {
        id,
        name: id,
        spent: centsToStr(pc.cents),
        share: shares[i],
        usage: pc.hasUsage
          ? {
              value: String(pc.kind === "level" ? pc.usageLevel : pc.usageSum),
              unit: pc.unit,
              kind: pc.kind,
            }
          : null,
        charged_on: null,
        due: null,
        previous: prevC !== null ? centsToStr(prevC) : null,
        change_percent: chg,
      };
    });

    const provChg =
      !prevGap && prevSum > 0n ? Number(divRoundHalfUp((pSpent - prevSum) * 100n, prevSum)) : null;

    providers.push({
      id: def.id,
      name: def.name,
      slot: def.slot,
      status: src.status,
      flags: src.flags,
      note: src.note,
      error: src.error,
      last_success_at: src.last_success_at,
      next_attempt_at: src.next_attempt_at,
      spent: pHasAny ? centsToStr(pSpent) : null,
      budget: centsToStr(bud),
      percent: pct,
      budget_state: bState,
      through: src.covered_through,
      settled_days: settledDays,
      projection: proj !== null ? centsToStr(proj) : null,
      part_label: def.part_label,
      usage_label: def.usage_label,
      parts: partsOut,
      previous: { from: "2026-11-01", to: "2026-11-28", amount: prevGap ? null : centsToStr(prevSum) },
      change_percent: provChg,
    });
  }

  const coverage = {
    partial: excludes.length > 0 || pending.length > 0 || provisional.length > 0,
    excludes,
    pending,
    provisional,
    estimated,
  };

  // Cost per merged PR
  let costPerPr;
  if (opts.noGithub) {
    costPerPr = { amount: null, merged_prs: null, reason: "no_github" };
  } else if (!monthHasAny || excludes.length > 0 || opts.ghIncomplete) {
    costPerPr = { amount: null, merged_prs: null, reason: "incomplete" };
  } else if (opts.noPrs) {
    costPerPr = { amount: null, merged_prs: 0, reason: "no_merges" };
  } else {
    const mergedCount = 7n;
    costPerPr = {
      amount: centsToStr(divRoundHalfUp(monthSpent, mergedCount)),
      merged_prs: 7,
      reason: "ok",
    };
  }

  const fxBlock = opts.noFx || !monthHasAny
    ? null
    : {
        pair: "USD/SGD",
        rate: "1.30025",
        day: "2026-12-24",
        converted: centsToStr(divRoundHalfUp(monthSpent * 130025n, 100000n)),
        indicative: true,
      };

  // Daily chart range
  const dailyFrom =
    rangeToken === "7d"
      ? "2026-12-22"
      : rangeToken === "30d"
        ? "2026-11-29"
        : rangeToken === "90d"
          ? "2026-09-30"
          : "2026-12-01";
  const dailyDays = daysRange(dailyFrom, "2026-12-28");
  const activeDefs = provDefs.filter(
    (d) => (includeFixed || d.id !== "fixed") && !(opts.unsetOpenRouter && d.id === "openrouter"),
  );
  let dailyTotal = 0n;
  let dailyAny = false;
  const dailySeries = activeDefs.map((def) => {
    const values = [];
    const states = [];
    for (const day of dailyDays) {
      const rec = getDayData(def.id, day);
      if (!rec) {
        values.push(null);
        states.push("missing");
      } else if (rec.state === "pending" || !rec.parts) {
        values.push(null);
        states.push(rec.state);
      } else {
        const sum = rec.parts.reduce((a, p) => a + BigInt(p.cents), 0n);
        values.push(centsToStr(sum));
        states.push(rec.state);
        dailyTotal += sum;
        dailyAny = true;
      }
    }
    return { provider: def.id, name: def.name, slot: def.slot, values, states };
  });

  return {
    as_of: T_MS,
    today: todayClock(),
    sources: workSources,
    errors: {},
    month: {
      id: "2026-12",
      ccy: "USD",
      from: "2026-12-01",
      through: "2026-12-28",
      days_in_month: 31,
      spent: monthHasAny ? centsToStr(monthSpent) : null,
      budget: monthBudget > 0n ? centsToStr(monthBudget) : null,
      percent: monthHasAny ? percentDisplay(monthSpent, monthBudget) : null,
      left: monthHasAny && monthBudget > 0n ? centsToStr(monthBudget - monthSpent) : null,
      projection: anyProj
        ? {
            amount: centsToStr(monthProjSum),
            percent: monthBudget > 0n ? percentDisplay(monthProjSum, monthBudget) : null,
            partial: projPartial || excludes.length > 0,
          }
        : null,
      previous: { from: "2026-11-01", to: "2026-11-28", amount: null },
      cost_per_merged_pr: costPerPr,
      fx: fxBlock,
      coverage,
    },
    providers,
    daily: {
      range: { token: rangeToken, from: dailyFrom, to: "2026-12-28" },
      include_fixed: includeFixed,
      days: dailyDays,
      total: dailyAny ? centsToStr(dailyTotal) : null,
      coverage,
      series: dailySeries,
    },
  };
}

// Verify base Work response exact §8.4 figures!
{
  const w = buildWorkResponse();
  assert.equal(w.month.spent, "488.29");
  assert.equal(w.month.budget, "700.00");
  assert.equal(w.month.percent, 70);
  assert.equal(w.month.left, "211.71");
  assert.equal(w.month.projection.amount, "535.15");
  assert.equal(w.month.projection.percent, 76);
  assert.equal(w.month.cost_per_merged_pr.amount, "69.76");
  assert.equal(w.month.fx.converted, "634.90");
  const aw = buildWorkResponse({ awaitingFixed: true });
  assert.equal(aw.month.spent, "364.29");
  assert.equal(aw.providers.find((p) => p.id === "fixed").spent, null);
  const st = buildWorkResponse({
    staleAws: true,
    sourcePatch: (list) => {
      const aws = list.find((s) => s.id === "aws");
      aws.status = "stale";
      aws.flags = ["estimated"];
      aws.covered_through = "2026-12-26";
    },
  });
  assert.equal(st.providers.find((p) => p.id === "aws").spent, "26.26");
  assert.equal(st.month.spent, "486.25");
}

function buildActivityResponse(opts = {}) {
  const rangeToken = opts.range ?? "30d";
  const repoFilter = opts.repo || null;
  const sources = makeBaseSources(opts.sourcePatch ? { patch: opts.sourcePatch } : {});
  const ghSources = sources.filter((s) => s.id === "github");

  if (opts.noGithub) {
    return {
      as_of: T_MS,
      today: todayClock(),
      sources: ghSources,
      errors: {},
      state: "not_configured",
      range: null,
      repos: [],
      repo: null,
      summary: null,
      heatmap: null,
      daily: null,
      repositories: null,
      pull_requests: null,
      reviews_by_repo: null,
      ci: null,
      latest_runs: null,
    };
  }

  const from =
    rangeToken === "7d"
      ? "2026-12-22"
      : rangeToken === "mtd"
        ? "2026-12-01"
        : rangeToken === "90d"
          ? "2026-09-30"
          : "2026-11-29";
  const to = "2026-12-28";
  const days = daysRange(from, to);
  const prevTo = addDays(from, -1);
  const prevFrom = addDays(prevTo, -(days.length - 1));
  const prevDays = daysRange(prevFrom, prevTo);

  const reposList = [
    ...REPO_META.filter((r) => r.slot !== null).map((r) => ({ id: r.id, name: r.name, slot: r.slot })),
    { id: "other", name: "Other", slot: null },
  ];

  if (opts.awaitingGithub || opts.firstFailure) {
    return {
      as_of: T_MS,
      today: todayClock(),
      sources: ghSources,
      errors: {},
      state: "ok",
      range: { token: rangeToken, days: days.length, from, to, previous_from: prevFrom, previous_to: prevTo },
      repos: reposList,
      repo: repoFilter,
      summary: {
        commits: { value: null, previous: null },
        prs_merged: { value: null, previous: null },
        reviews: { value: null, previous: null },
        ci_pass_rate: { value: null, previous: null },
        streak: { current: null, current_unconfirmed: false, longest: null, longest_or_more: false },
      },
      heatmap: {
        from: HEATMAP_DAYS[0],
        to: TODAY_UTC,
        total: null,
        uncovered_days: HEATMAP_DAYS.length,
        commits: HEATMAP_DAYS.map(() => null),
        states: HEATMAP_DAYS.map(() => "missing"),
      },
      daily: {
        days,
        states: days.map(() => "missing"),
        series: reposList.map((r) => ({ repo: r.id, name: r.name, slot: r.slot, commits: days.map(() => null) })),
      },
      repositories: reposList.map((r) => ({
        repo: r.id, name: r.name, slot: r.slot,
        commits: null, additions: null, deletions: null, prs_merged: null, reviews: null,
        ci_pass_rate: null, median_run_s: null, last_commit: null,
      })),
      pull_requests: {
        state: "incomplete", opened: null, reviewed: null, merged: null,
        merged_without_review: null, closed_unmerged: null, still_open: null,
        merged_in_range: null, merged_opened_earlier: null,
      },
      reviews_by_repo: reposList.map((r) => ({ repo: r.id, name: r.name, slot: r.slot, reviews: null })),
      ci: {
        state: "no_coverage", passed: null, failed: null, pass_rate: null, days,
        pass_rate_daily: days.map(() => null), passed_daily: days.map(() => null), failed_daily: days.map(() => null),
      },
      latest_runs: [],
    };
  }

  // Apply PR / CI / partial overlays
  const prsAll = opts.noPrs
    ? GH_BASE.prs.filter((p) => p.opened_on < "2026-11-29" && (!p.merged_on || p.merged_on < "2026-11-29"))
    : opts.prEarlier
      ? [
          ...GH_BASE.prs,
          {
            id: "pr:F9001", repo: "fixture/penatia", repo_name: "penatia", slot: 1, number: 9001,
            title: "Fixture PR 9001", state: "merged", opened_on: "2026-12-21", merged_on: "2026-12-22",
            closed_on: null, reviewed: true, url: "https://github.com/fixture/penatia/pull/9001",
          },
        ]
      : GH_BASE.prs;

  const runsAll = opts.ciMixed
    ? [
        ...GH_BASE.runs,
        {
          id: "run:7399000001", run_id_num: 7399000001, day: "2026-12-27",
          repo: "fixture/penatia", repo_name: "penatia", slot: 1, workflow: "web",
          run_number: 49001, result: "failed", timed_out: true, duration_s: 3600,
          finished_at: Date.parse("2026-12-27T21:00:00Z"),
          url: "https://github.com/fixture/penatia/actions/runs/7399000001",
        },
      ]
    : GH_BASE.runs;

  const matchRepo = (id, slot) => {
    if (!repoFilter) return true;
    if (repoFilter === "other") return slot === null;
    return id === repoFilter;
  };

  const dayRecord = (d) => {
    const base = GH_BASE.byDay.get(d);
    if (!base || base.state === "missing") return { state: "missing", repos: null };
    if (opts.newRepo) {
      return { state: "incomplete", repos: base.repos };
    }
    if (opts.partialSearch && d === "2026-12-27") {
      return { state: "incomplete", repos: base.repos.filter((r) => r.repo === "fixture/penatia") };
    }
    return base;
  };

  const isCoveredDay = (d) => {
    const r = dayRecord(d);
    return r.state === "complete" || r.state === "estimated" || r.state === "open";
  };

  const spanCovered = (span) => span.every(isCoveredDay);
  const curCovered = spanCovered(days);
  const prevCovered = spanCovered(prevDays);

  const commitsOnDay = (d) => {
    const r = dayRecord(d);
    if (!r.repos) return null;
    return r.repos.filter((x) => matchRepo(x.repo, x.slot)).reduce((s, x) => s + x.commits, 0);
  };
  const reviewsOnDay = (d) => {
    const r = dayRecord(d);
    if (!r.repos) return null;
    return r.repos.filter((x) => matchRepo(x.repo, x.slot)).reduce((s, x) => s + x.reviews, 0);
  };

  const sumCommits = (span) => (spanCovered(span) ? span.reduce((s, d) => s + commitsOnDay(d), 0) : null);
  const sumReviews = (span) => (spanCovered(span) ? span.reduce((s, d) => s + reviewsOnDay(d), 0) : null);
  const mergedCount = (span) => {
    if (!spanCovered(span)) return null;
    const f = span[0];
    const t = span[span.length - 1];
    return prsAll.filter((p) => matchRepo(p.repo, p.slot) && p.merged_on && p.merged_on >= f && p.merged_on <= t).length;
  };
  const ciRate = (span) => {
    if (!spanCovered(span)) return null;
    const f = span[0];
    const t = span[span.length - 1];
    const relevant = runsAll.filter((r) => matchRepo(r.repo, r.slot) && r.day >= f && r.day <= t);
    const p = relevant.filter((r) => r.result === "passed").length;
    const fail = relevant.filter((r) => r.result === "failed").length;
    return p + fail > 0 ? percentDisplay(BigInt(p), BigInt(p + fail)) : null;
  };

  // Streak
  let curStreak = 0;
  let curUnconfirmed = false;
  if (opts.newRepo) {
    curStreak = null;
    curUnconfirmed = true;
  } else {
    let idx = HEATMAP_DAYS.length - 1;
    const todayRec = dayRecord(HEATMAP_DAYS[idx]);
    if (todayRec.state === "open" && commitsOnDay(HEATMAP_DAYS[idx]) === 0) idx--;
    while (idx >= 0) {
      const d = HEATMAP_DAYS[idx];
      if (!isCoveredDay(d)) {
        curUnconfirmed = true;
        break;
      }
      const c = commitsOnDay(d);
      if (c > 0) {
        curStreak++;
        idx--;
      } else {
        break;
      }
    }
  }
  const longestStreak = (treatUncoveredAsActive) => {
    let best = 0;
    let run = 0;
    for (const d of HEATMAP_DAYS) {
      if (!isCoveredDay(d)) {
        run = treatUncoveredAsActive ? run + 1 : 0;
      } else {
        run = commitsOnDay(d) > 0 ? run + 1 : 0;
      }
      if (run > best) best = run;
    }
    return best;
  };
  const longestVal = opts.newRepo ? null : longestStreak(false);
  const longestMore = opts.newRepo ? true : longestStreak(true) > longestVal;

  // Heatmap
  let hmTotal = 0;
  let hmAny = false;
  let hmUncovered = 0;
  const hmCommits = [];
  const hmStates = [];
  for (const d of HEATMAP_DAYS) {
    const r = dayRecord(d);
    hmStates.push(r.state);
    if (!isCoveredDay(d)) hmUncovered++;
    const c = commitsOnDay(d);
    hmCommits.push(c);
    if (c !== null) {
      hmTotal += c;
      hmAny = true;
    }
  }

  // Daily series
  const activeRepoDefs = reposList.filter((r) => !repoFilter || r.id === repoFilter);
  const dailySeries = activeRepoDefs.map((r) => ({
    repo: r.id,
    name: r.name,
    slot: r.slot,
    commits: days.map((d) => {
      const rec = dayRecord(d);
      if (!rec.repos) return null;
      const matches = rec.repos.filter((x) => (r.id === "other" ? x.slot === null : x.repo === r.id));
      if (matches.length === 0 && rec.state === "incomplete") return null;
      return matches.reduce((s, x) => s + x.commits, 0);
    }),
  }));

  // Repositories table
  const repositories = activeRepoDefs.map((r) => {
    const repoMatch = (id, slot) => (r.id === "other" ? slot === null : id === r.id);
    const repoRuns = runsAll.filter((x) => repoMatch(x.repo, x.slot) && x.day >= from && x.day <= to && x.result !== "cancelled");
    const durs = repoRuns.map((x) => x.duration_s).sort((a, b) => a - b);
    const med = durs.length > 0 ? Math.round((durs[Math.floor(durs.length / 2)] + durs[Math.floor((durs.length - 1) / 2)]) / 2) : null;
    const p = repoRuns.filter((x) => x.result === "passed").length;
    const f = repoRuns.filter((x) => x.result === "failed").length;
    let lastCommit = null;
    for (let i = HEATMAP_DAYS.length - 1; i >= 0; i--) {
      const rec = dayRecord(HEATMAP_DAYS[i]);
      if (rec.repos && rec.repos.some((x) => repoMatch(x.repo, x.slot) && x.commits > 0)) {
        lastCommit = HEATMAP_DAYS[i];
        break;
      }
    }
    return {
      repo: r.id,
      name: r.name,
      slot: r.slot,
      commits: curCovered
        ? days.reduce((s, d) => s + dayRecord(d).repos.filter((x) => repoMatch(x.repo, x.slot)).reduce((a, b) => a + b.commits, 0), 0)
        : null,
      additions: curCovered
        ? days.reduce((s, d) => s + dayRecord(d).repos.filter((x) => repoMatch(x.repo, x.slot)).reduce((a, b) => a + b.additions, 0), 0)
        : null,
      deletions: curCovered
        ? days.reduce((s, d) => s + dayRecord(d).repos.filter((x) => repoMatch(x.repo, x.slot)).reduce((a, b) => a + b.deletions, 0), 0)
        : null,
      prs_merged: curCovered
        ? prsAll.filter((x) => repoMatch(x.repo, x.slot) && x.merged_on && x.merged_on >= from && x.merged_on <= to).length
        : null,
      reviews: curCovered
        ? days.reduce((s, d) => s + dayRecord(d).repos.filter((x) => repoMatch(x.repo, x.slot)).reduce((a, b) => a + b.reviews, 0), 0)
        : null,
      ci_pass_rate: curCovered && p + f > 0 ? percentDisplay(BigInt(p), BigInt(p + f)) : null,
      median_run_s: curCovered ? med : null,
      last_commit: lastCommit,
    };
  });

  // PR funnel
  const openedPrs = prsAll.filter((p) => matchRepo(p.repo, p.slot) && p.opened_on >= from && p.opened_on <= to);
  const mergedInRangePrs = prsAll.filter((p) => matchRepo(p.repo, p.slot) && p.merged_on && p.merged_on >= from && p.merged_on <= to);
  const pull_requests = curCovered
    ? {
        state: "ok",
        opened: openedPrs.length,
        reviewed: openedPrs.filter((p) => p.reviewed).length,
        merged: openedPrs.filter((p) => p.state === "merged").length,
        merged_without_review: openedPrs.filter((p) => p.state === "merged" && !p.reviewed).length,
        closed_unmerged: openedPrs.filter((p) => p.state === "closed").length,
        still_open: openedPrs.filter((p) => p.state === "open").length,
        merged_in_range: mergedInRangePrs.length,
        merged_opened_earlier: mergedInRangePrs.filter((p) => p.opened_on < from).length,
      }
    : {
        state: "incomplete",
        opened: null, reviewed: null, merged: null, merged_without_review: null,
        closed_unmerged: null, still_open: null, merged_in_range: null, merged_opened_earlier: null,
      };

  // CI block
  const coveredCount = days.filter(isCoveredDay).length;
  const passedDaily = days.map((d) =>
    isCoveredDay(d) ? runsAll.filter((r) => matchRepo(r.repo, r.slot) && r.day === d && r.result === "passed").length : null,
  );
  const failedDaily = days.map((d) =>
    isCoveredDay(d) ? runsAll.filter((r) => matchRepo(r.repo, r.slot) && r.day === d && r.result === "failed").length : null,
  );
  const passRateDaily = days.map((d, i) => {
    const p = passedDaily[i];
    const f = failedDaily[i];
    if (p === null || f === null || p + f === 0) return null;
    return percentDisplay(BigInt(p), BigInt(p + f));
  });
  const totalP = curCovered ? passedDaily.reduce((a, b) => a + b, 0) : null;
  const totalF = curCovered ? failedDaily.reduce((a, b) => a + b, 0) : null;
  const ciState =
    coveredCount === 0
      ? "no_coverage"
      : coveredCount < days.length
        ? "partial_coverage"
        : totalP + totalF === 0
          ? "no_runs"
          : "ok";

  const latestRuns = runsAll
    .filter((r) => matchRepo(r.repo, r.slot) && r.day >= from && r.day <= to)
    .sort((a, b) => b.finished_at - a.finished_at || b.run_id_num - a.run_id_num)
    .slice(0, 8)
    .map(({ run_id_num: _rn, day: _d, slot: _s, ...wire }) => wire);

  return {
    as_of: T_MS,
    today: todayClock(),
    sources: ghSources,
    errors: {},
    state: "ok",
    range: { token: rangeToken, days: days.length, from, to, previous_from: prevFrom, previous_to: prevTo },
    repos: reposList,
    repo: repoFilter,
    summary: {
      commits: { value: sumCommits(days), previous: sumCommits(prevDays) },
      prs_merged: { value: mergedCount(days), previous: mergedCount(prevDays) },
      reviews: { value: sumReviews(days), previous: sumReviews(prevDays) },
      ci_pass_rate: { value: ciRate(days), previous: ciRate(prevDays) },
      streak: {
        current: curStreak,
        current_unconfirmed: curUnconfirmed,
        longest: longestVal,
        longest_or_more: longestMore,
      },
    },
    heatmap: {
      from: HEATMAP_DAYS[0],
      to: TODAY_UTC,
      total: hmAny ? hmTotal : null,
      uncovered_days: hmUncovered,
      commits: hmCommits,
      states: hmStates,
    },
    daily: {
      days,
      states: days.map((d) => dayRecord(d).state),
      series: dailySeries,
    },
    repositories,
    pull_requests,
    reviews_by_repo: repositories.map((r) => ({ repo: r.repo, name: r.name, slot: r.slot, reviews: r.reviews })),
    ci: {
      state: ciState,
      passed: totalP,
      failed: totalF,
      pass_rate: ciState === "ok" ? percentDisplay(BigInt(totalP), BigInt(totalP + totalF)) : null,
      days,
      pass_rate_daily: passRateDaily,
      passed_daily: passedDaily,
      failed_daily: failedDaily,
    },
    latest_runs: latestRuns,
  };
}

function buildActivityDayResponse(day, repoFilter = null, opts = {}) {
  const sources = makeBaseSources(opts.sourcePatch ? { patch: opts.sourcePatch } : {});
  const ghSources = sources.filter((s) => s.id === "github");
  const base = GH_BASE.byDay.get(day);
  const missing = !base || base.state === "missing" || opts.awaitingGithub || opts.firstFailure;
  if (missing) {
    return {
      as_of: T_MS,
      today: todayClock(),
      sources: ghSources,
      errors: {},
      day,
      repo: repoFilter,
      state: "missing",
      commits: null,
      reviews: null,
      ci_passed: null,
      ci_failed: null,
      by_repo: [],
      pull_requests: [],
      runs: [],
      lists_complete: false,
    };
  }
  const matchRepo = (id, slot) => (!repoFilter ? true : repoFilter === "other" ? slot === null : id === repoFilter);
  const isPartial27 = opts.partialSearch && day === "2026-12-27";
  const repos = (isPartial27 ? base.repos.filter((r) => r.repo === "fixture/penatia") : base.repos).filter((r) =>
    matchRepo(r.repo, r.slot),
  );
  const runs = GH_BASE.runs
    .filter((r) => r.day === day && matchRepo(r.repo, r.slot))
    .sort((a, b) => b.finished_at - a.finished_at || b.run_id_num - a.run_id_num)
    .map(({ run_id_num: _rn, day: _d, slot: _s, ...wire }) => wire);
  const prs = GH_BASE.prs
    .filter((p) => matchRepo(p.repo, p.slot) && (p.opened_on === day || p.merged_on === day || p.closed_on === day))
    .map(({ slot: _s, ...wire }) => wire);
  return {
    as_of: T_MS,
    today: todayClock(),
    sources: ghSources,
    errors: {},
    day,
    repo: repoFilter,
    state: isPartial27 || opts.newRepo ? "incomplete" : base.state,
    commits: repos.reduce((s, r) => s + r.commits, 0),
    reviews: repos.reduce((s, r) => s + r.reviews, 0),
    ci_passed: runs.filter((r) => r.result === "passed").length,
    ci_failed: runs.filter((r) => r.result === "failed").length,
    by_repo: repos.filter((r) => r.commits > 0).map((r) => ({ repo: r.repo, name: r.name, slot: r.slot, commits: r.commits })),
    pull_requests: prs,
    runs,
    lists_complete: !isPartial27 && !opts.newRepo,
  };
}

function buildActivityRepoResponse(repo, rangeToken = "30d") {
  const from = rangeToken === "7d" ? "2026-12-22" : rangeToken === "mtd" ? "2026-12-01" : rangeToken === "90d" ? "2026-09-30" : "2026-11-29";
  const to = "2026-12-28";
  const matchRepo = (id, slot) => (repo === "other" ? slot === null : id === repo);
  const prs = GH_BASE.prs
    .filter((p) => matchRepo(p.repo, p.slot) && ((p.opened_on >= from && p.opened_on <= to) || (p.merged_on && p.merged_on >= from && p.merged_on <= to) || (p.closed_on && p.closed_on >= from && p.closed_on <= to)))
    .reverse()
    .map(({ slot: _s, ...wire }) => wire);
  const failedRuns = GH_BASE.runs
    .filter((r) => matchRepo(r.repo, r.slot) && r.day >= from && r.day <= to && r.result === "failed")
    .sort((a, b) => b.finished_at - a.finished_at || b.run_id_num - a.run_id_num)
    .map(({ run_id_num: _rn, day: _d, slot: _s, ...wire }) => wire);
  return {
    as_of: T_MS,
    today: todayClock(),
    sources: makeBaseSources().filter((s) => s.id === "github"),
    errors: {},
    repo,
    range: { from, to },
    pull_requests: prs,
    failed_runs: failedRuns,
    lists_complete: true,
  };
}

function toWireTx(r) {
  return {
    id: r.id,
    version: r.version,
    account: r.account,
    day: r.day,
    merchant: r.merchant,
    description: r.description,
    amount: centsToStr(r.amountCents),
    ccy: r.ccy,
    flow: r.flow,
    category: r.category,
    category_source: r.category_source,
    origin: r.origin,
    provisional: r.provisional,
    duplicate_of: r.duplicate_of,
    counted: !r.superseded && !r.duplicate_of && ["spend", "refund", "income"].includes(r.flow), // §2.3; income is no spending
    note: r.note,
  };
}

function buildPersonalResponse(opts = {}) {
  const month = opts.month ?? "2026-12";
  const rows = (opts.rows ?? LEDGER_BASE).filter((r) => !r.superseded);
  const sources = makeBaseSources(opts.sourcePatch ? { patch: opts.sourcePatch } : {});
  const ledgerSources = sources.filter((s) => s.kind === "ledger");
  const budgetCents = 340000n;

  const months = opts.months ?? ["2026-12", "2026-11", "2026-10"];
  const monthRows = rows
    .filter((r) => r.day.startsWith(month))
    .sort((a, b) => b.day.localeCompare(a.day) || Number(b.id) - Number(a.id));

  const coverage = opts.coverage ?? (() => {
    if (opts.emptyLedger) {
      return { ranges: [], through: null, last_row: null, accounts: [] };
    }
    const through = month === "2026-12" ? (opts.decThrough ?? "2026-12-26") : month === "2026-11" ? "2026-11-30" : "2026-10-31";
    const bankDays = monthRows.filter((r) => r.origin === "csv").map((r) => r.day).sort();
    return {
      ranges: through ? [{ from: `${month}-01`, to: through }] : [],
      through,
      last_row: bankDays.length > 0 ? bankDays[bankDays.length - 1] : null,
      accounts: [{ account: "dbs-savings", through, rows_only: false }],
    };
  })();

  const state = opts.state ?? (coverage.through !== null ? "covered" : coverage.ranges.length > 0 || monthRows.some((r) => r.origin === "csv") ? "partial" : monthRows.length > 0 ? "manual_only" : "empty");

  const countedSpendRows = monthRows.filter((r) => !r.duplicate_of && (r.flow === "spend" || r.flow === "refund"));
  const spentCents = state === "empty" ? null : countedSpendRows.reduce((s, r) => s - r.amountCents, 0n);

  const prevMonthStr = month === "2026-12" ? "2026-11" : month === "2026-11" ? "2026-10" : null;
  const canCompare =
    opts.canCompare !== undefined
      ? opts.canCompare
      : state === "covered" && prevMonthStr !== null && !opts.emptyLedger && coverage.accounts.every((a) => !a.rows_only);

  let compared = null;
  let laterCents = 0n;
  const limitDay = coverage.through ? Number(coverage.through.slice(8)) : 0;

  if (coverage.through) {
    laterCents = countedSpendRows
      .filter((r) => r.day > coverage.through)
      .reduce((s, r) => s - r.amountCents, 0n);
  }

  const prevRows = prevMonthStr
    ? rows.filter((r) => r.day.startsWith(prevMonthStr) && !r.duplicate_of && (r.flow === "spend" || r.flow === "refund"))
    : [];

  if (canCompare && coverage.through) {
    const curMatched = countedSpendRows
      .filter((r) => r.day <= coverage.through)
      .reduce((s, r) => s - r.amountCents, 0n);
    const prevMatched = prevRows
      .filter((r) => Number(r.day.slice(8)) <= limitDay)
      .reduce((s, r) => s - r.amountCents, 0n);
    compared = {
      days: limitDay,
      current: centsToStr(curMatched),
      previous: centsToStr(prevMatched),
      previous_month: prevMonthStr,
    };
  }

  const incomeRows = monthRows.filter((r) => r.flow === "income");
  const incomeRecCents = incomeRows.length > 0 ? incomeRows.reduce((s, r) => s + r.amountCents, 0n) : null;
  const monthEndDay = month === "2026-12" ? TODAY_LOCAL : month === "2026-11" ? "2026-11-30" : "2026-10-31";
  const incomeVerified = state === "covered" && coverage.through !== null && coverage.through >= monthEndDay;

  // Review items
  const allReview = rows.filter((r) => r.duplicate_of !== null || ((r.flow === "spend" || r.flow === "refund") && !r.duplicate_of && r.category === null));
  const inMonthReview = allReview.filter((r) => r.day.startsWith(month));
  const otherMonthReview = allReview.find((r) => !r.day.startsWith(month));
  const reviewItems = inMonthReview
    .sort((a, b) => (b.duplicate_of ? 1 : 0) - (a.duplicate_of ? 1 : 0) || b.day.localeCompare(a.day) || Number(b.id) - Number(a.id))
    .map((r) => {
      if (r.duplicate_of) {
        const orig = rows.find((x) => x.id === r.duplicate_of);
        return { kind: "duplicate", tx: toWireTx(r), original: toWireTx(orig) };
      }
      return { kind: "uncategorised", tx: toWireTx(r) };
    });

  // Categories
  const catNames = [...SEEDED_CATEGORIES, "Uncategorised"];
  const categories = catNames
    .map((name) => {
      const catRows = countedSpendRows.filter((r) => (r.category ?? "Uncategorised") === name);
      const spent = catRows.reduce((s, r) => s - r.amountCents, 0n);
      const matched = canCompare && coverage.through
        ? catRows.filter((r) => r.day <= coverage.through).reduce((s, r) => s - r.amountCents, 0n)
        : null;
      const prev = canCompare
        ? prevRows
            .filter((r) => (r.category ?? "Uncategorised") === name && Number(r.day.slice(8)) <= limitDay)
            .reduce((s, r) => s - r.amountCents, 0n)
        : null;
      if (spent === 0n && (prev === null || prev === 0n) && catRows.length === 0) return null;
      return {
        name,
        spent: centsToStr(spent),
        previous: prev !== null ? centsToStr(prev) : null,
        matched: matched !== null ? centsToStr(matched) : null,
        refund: spent < 0n,
      };
    })
    .filter(Boolean)
    .sort((a, b) => {
      const diff = BigInt(Math.round(Number(b.spent) * 100)) - BigInt(Math.round(Number(a.spent) * 100));
      if (diff !== 0n) return diff > 0n ? 1 : -1;
      return a.name.localeCompare(b.name);
    });

  // Subscriptions
  const subDecision = opts.subDecision ?? null; // { key: "SIMPLY FITNESS", decision: "confirmed" | "dismissed" }
  const subscriptions = opts.emptyLedger
    ? { state: "need_history", monthly_total: null, items: [], candidate: null, decided: null }
    : (() => {
        const baseItems = [
          { merchant: "Disney+", merchant_key: "DISNEY+", amount: "18.98", delta: "0.00", last_charged: month === "2026-12" ? "2026-12-22" : `${month}-22`, next_expected: "2027-01-22" },
          { merchant: "iCloud+", merchant_key: "ICLOUD+", amount: "13.98", delta: "0.00", last_charged: month === "2026-12" ? "2026-12-14" : `${month}-14`, next_expected: "2027-01-14" },
          { merchant: "Netflix", merchant_key: "NETFLIX", amount: month === "2026-12" ? "25.98" : "22.98", delta: month === "2026-12" ? "3.00" : "0.00", last_charged: `${month}-03`, next_expected: "2027-01-03" },
          { merchant: "Spotify", merchant_key: "SPOTIFY", amount: "11.98", delta: "0.00", last_charged: `${month}-08`, next_expected: "2027-01-08" },
          { merchant: "Strava", merchant_key: "STRAVA", amount: "9.98", delta: "0.00", last_charged: month === "2026-12" ? "2026-11-30" : `${month}-30`, next_expected: "2026-12-30" },
          { merchant: "YouTube Premium", merchant_key: "YOUTUBE PREMIUM", amount: "11.98", delta: "0.00", last_charged: `${month}-19`, next_expected: "2027-01-19" },
        ];
        if (subDecision?.decision === "confirmed" && subDecision.key === "SIMPLY FITNESS") {
          baseItems.push({
            merchant: "Simply Fitness",
            merchant_key: "SIMPLY FITNESS",
            amount: "29.90",
            delta: "0.00",
            last_charged: `${month}-11`,
            next_expected: "2027-01-11",
          });
        }
        baseItems.sort((a, b) => a.merchant_key.localeCompare(b.merchant_key));
        const total = baseItems.reduce((s, it) => s + BigInt(Math.round(Number(it.amount) * 100)), 0n);
        const candidate =
          subDecision?.key === "SIMPLY FITNESS"
            ? { merchant: "Singtel", merchant_key: "SINGTEL", amount: "57.80", charges: ["2026-10-06", "2026-11-06", "2026-12-06"] }
            : { merchant: "Simply Fitness", merchant_key: "SIMPLY FITNESS", amount: "29.90", charges: ["2026-10-11", "2026-11-11", "2026-12-11"] };
        const decided = subDecision
          ? { merchant: "Simply Fitness", merchant_key: subDecision.key, decision: subDecision.decision }
          : null;
        return {
          state: "ok",
          monthly_total: centsToStr(total),
          items: baseItems,
          candidate,
          decided,
        };
      })();

  const recentMerchants = [...new Set(rows.filter((r) => r.flow === "spend").map((r) => r.merchant))].slice(0, 14);
  const accounts = [...new Set(coverage.accounts.map((a) => a.account).concat(rows.map((r) => r.account), opts.knownAccounts ?? []))].sort();

  return {
    as_of: T_MS,
    today: todayClock(),
    sources: ledgerSources,
    errors: {},
    months,
    month,
    ccy: "SGD",
    state,
    coverage,
    summary: {
      spent: spentCents !== null ? centsToStr(spentCents) : null,
      budget: centsToStr(budgetCents),
      percent: spentCents !== null ? percentDisplay(spentCents, budgetCents) : null,
      compared,
      later: coverage.through === null ? null : centsToStr(laterCents), // nothing is "after" a prefix that does not exist
      income: incomeVerified && incomeRecCents !== null ? centsToStr(incomeRecCents) : null,
      after_spending:
        incomeVerified && incomeRecCents !== null && spentCents !== null
          ? centsToStr(incomeRecCents - spentCents)
          : null,
      income_recorded: incomeRecCents !== null ? centsToStr(incomeRecCents) : null,
    },
    review: {
      total_all_months: allReview.length,
      in_month: inMonthReview.length,
      next_month: otherMonthReview ? otherMonthReview.day.slice(0, 7) : null,
      items: reviewItems,
    },
    categories,
    subscriptions,
    category_options: SEEDED_CATEGORIES,
    merchants_recent: recentMerchants,
    accounts,
    transactions: monthRows.map(toWireTx),
  };
}

function buildWealthResponse(opts = {}) {
  const rangeToken = opts.range ?? "12m";
  const ccy = opts.ccy ?? "SGD";
  const scope = opts.scope ?? "all";
  const sources = makeBaseSources(opts.sourcePatch ? { patch: opts.sourcePatch } : {});
  const wealthSources = sources.filter((s) => s.kind === "fx" || s.kind === "prices" || s.kind === "manual");

  if (opts.notConfigured) {
    return {
      as_of: T_MS,
      today: todayClock(),
      sources: wealthSources,
      errors: {},
      state: "not_configured",
      ccy,
      scope,
      total: null,
      partial: false,
      excludes: [],
      other_ccy: null,
      fx: null,
      excluded_illiquid: null,
      changes: null,
      allocation: [],
      series: { range: { token: rangeToken, from: TODAY_LOCAL, to: TODAY_LOCAL }, days: [], values: [], states: [], fx: [], fx_day: [], manual_updates: [] },
      accounts: [],
      manual_holdings: [],
      attributions: [],
    };
  }

  const ws = computeWealthState(opts);
  const todayEval = ws.evaluateDay(TODAY_LOCAL, ccy, scope);
  const otherCcy = ccy === "SGD" ? "USD" : "SGD";
  const otherEval = ws.evaluateDay(TODAY_LOCAL, otherCcy, scope);
  const allEval = ws.evaluateDay(TODAY_LOCAL, ccy, "all");

  const excludes = todayEval.rows
    .filter((r) => r.state !== "ok")
    .map((r) => ({ holding_id: r.h.id, name: r.h.name, reason: r.state }));

  const excludedIlliquid =
    scope === "liquid" && allEval.totalCents !== null && todayEval.totalCents !== null
      ? centsToStr(allEval.totalCents - todayEval.totalCents)
      : null;

  // Changes (walk back up to 5 days for yesterday, prev month end, prev year end)
  const calcChange = (targetDay) => {
    if (todayEval.partial || todayEval.totalCents === null) {
      return { since: null, amount: null, percent: null };
    }
    for (let back = 0; back <= 5; back++) {
      const d = addDays(targetDay, -back);
      const ev = ws.evaluateDay(d, ccy, scope);
      if (!ev.missing && !ev.partial && ev.totalCents !== null) {
        const diff = todayEval.totalCents - ev.totalCents;
        return {
          since: d,
          amount: centsToStr(diff),
          percent: signedPct1(diff, ev.totalCents),
        };
      }
    }
    return { since: null, amount: null, percent: null };
  };

  const changes = todayEval.partial
    ? null
    : {
        day: calcChange("2026-12-27"),
        month: calcChange("2026-11-30"),
        year: calcChange("2025-12-31"),
      };

  // Allocation by class (largest remainder on classes, then holdings within class)
  const classGroups = new Map();
  for (const r of todayEval.rows) {
    if (r.valueCents === null || r.valueCents <= 0n) continue;
    let g = classGroups.get(r.h.class);
    if (!g) {
      g = { class: r.h.class, name: r.h.className, slot: r.h.classSlot, totalCents: 0n, rows: [] };
      classGroups.set(r.h.class, g);
    }
    g.totalCents += r.valueCents;
    g.rows.push(r);
  }
  const orderedClasses = [...classGroups.values()].sort((a, b) =>
    b.totalCents > a.totalCents ? 1 : b.totalCents < a.totalCents ? -1 : a.name.localeCompare(b.name),
  );
  const classShares = sharesTenths(orderedClasses.map((g) => g.totalCents));
  const holdingShareMap = new Map();
  orderedClasses.forEach((g, idx) => {
    const tenths = Math.round(Number(classShares[idx]) * 10);
    const hShares = sharesTenths(g.rows.map((r) => r.valueCents), tenths);
    g.rows.forEach((r, j) => holdingShareMap.set(r.h.id, hShares[j]));
  });

  const allocation = orderedClasses.map((g, idx) => ({
    class: g.class,
    name: g.name,
    slot: g.slot,
    value: centsToStr(g.totalCents),
    share: classShares[idx],
    holdings: g.rows.map((r) => ({
      holding_id: r.h.id,
      name: r.h.name,
      account: r.h.account,
      value: r.valueCents !== null ? centsToStr(r.valueCents) : null,
    })),
  }));

  // Series
  const seriesFrom =
    rangeToken === "7d"
      ? "2026-12-22"
      : rangeToken === "30d"
        ? "2026-11-29"
        : rangeToken === "90d"
          ? "2026-09-30"
          : "2025-12-29";
  const seriesDays = daysRange(seriesFrom, TODAY_LOCAL);
  const seriesValues = [];
  const seriesStates = [];
  const seriesFx = [];
  const seriesFxDay = [];
  const manualUpdatesMap = new Map();

  for (const h of ws.holdings) {
    if (scope === "liquid" && !h.liquid) continue;
    if (h.kind === "manual") {
      for (const [bDay] of h.balances) {
        if (bDay >= seriesFrom && bDay <= TODAY_LOCAL) {
          const list = manualUpdatesMap.get(bDay) ?? [];
          list.push(h.name);
          manualUpdatesMap.set(bDay, list);
        }
      }
    }
  }

  for (const day of seriesDays) {
    const ev = ws.evaluateDay(day, ccy, scope);
    seriesFx.push(ev.fx ? rate5ToStr(ev.fx.value) : null);
    seriesFxDay.push(ev.fx ? ev.fx.day : null);
    if (ev.missing) {
      seriesValues.push(null);
      seriesStates.push("missing");
    } else if (ev.partial) {
      seriesValues.push(null);
      seriesStates.push("partial");
    } else {
      seriesValues.push(ev.totalCents !== null ? centsToStr(ev.totalCents) : null);
      seriesStates.push(day === TODAY_LOCAL ? "live" : "ok");
    }
  }

  // Accounts + holdings
  const accountsMap = new Map();
  for (const r of todayEval.rows) {
    const h = r.h;
    let history = [];
    let lastGood = null;
    if (h.kind === "manual") {
      history = [...h.balances].reverse().map(([d, c]) => ({ day: d, value: centsToStr(c) }));
    } else {
      const srcMap = h.symbol === "D05.SI" ? ws.dbsMap : h.symbol === "QQQ" ? ws.qqqMap : ws.ethMap;
      const entries = [];
      for (const [d, c] of srcMap.entries()) entries.push({ day: d, value: centsToStr(c) });
      for (const [k, c] of ws.manualPrices.entries()) {
        if (k.startsWith(`${h.symbol}:${h.ccy}:`)) {
          const d = k.split(":")[2];
          const existing = entries.find((e) => e.day === d);
          if (existing) existing.value = centsToStr(c);
          else entries.push({ day: d, value: centsToStr(c) });
        }
      }
      entries.sort((a, b) => b.day.localeCompare(a.day));
      history = entries.slice(0, 5);
      if (r.state === "price_missing" && entries.length > 0) {
        lastGood = { day: entries[0].day, unit_price: entries[0].value };
      }
    }

    const overdueDays =
      h.kind === "manual" && !h.liquid && h.balances.length > 0
        ? Math.round((dayToMs(TODAY_LOCAL) - dayToMs(h.balances[h.balances.length - 1][0])) / DAY_MS)
        : 0;
    const pl =
      h.costCents !== undefined && h.costCents !== null && r.nativeCents !== null
        ? {
            amount: centsToStr(r.nativeCents - h.costCents),
            percent: signedPct1(r.nativeCents - h.costCents, h.costCents),
          }
        : null;

    const wireHolding = {
      id: h.id,
      name: h.name,
      class: h.class,
      ccy: h.ccy,
      liquid: h.liquid,
      kind: h.kind,
      opened_on: h.opened_on,
      value: r.valueCents !== null ? centsToStr(r.valueCents) : null,
      native_value: r.nativeCents !== null ? centsToStr(r.nativeCents) : null,
      share: holdingShareMap.get(h.id) ?? null,
      state: r.state,
      quantity: h.kind === "market" ? h.qtyStr : null,
      unit_price: r.unitPriceCents !== null ? centsToStr(r.unitPriceCents) : null,
      price_day: h.kind === "market" ? r.priceDay : null,
      price_source: h.kind === "market" ? r.priceSource : null,
      price_configured: h.kind === "market" ? h.price_configured : null,
      cost: h.costCents !== undefined && h.costCents !== null ? centsToStr(h.costCents) : null,
      pl,
      overdue: overdueDays > 90 ? { days: overdueDays } : null,
      history,
      last_good: lastGood,
    };

    let acct = accountsMap.get(h.account);
    if (!acct) {
      acct = { name: h.account, valueCents: 0n, hasVal: false, partial: false, holdings: [] };
      accountsMap.set(h.account, acct);
    }
    if (r.valueCents !== null) {
      acct.valueCents += r.valueCents;
      acct.hasVal = true;
    } else {
      acct.partial = true;
    }
    acct.holdings.push(wireHolding);
  }

  const manualHoldings = ws.holdings
    .filter((h) => h.kind === "manual")
    .map((h) => {
      const last = h.balances.length > 0 ? h.balances[h.balances.length - 1] : null;
      return {
        holding_id: h.id,
        name: h.name,
        ccy: h.ccy,
        min_day: h.opened_on,
        latest: last ? { day: last[0], amount: centsToStr(last[1]) } : null,
      };
    });

  return {
    as_of: T_MS,
    today: todayClock(),
    sources: wealthSources,
    errors: {},
    state: "ok",
    ccy,
    scope,
    total: todayEval.totalCents !== null ? centsToStr(todayEval.totalCents) : null,
    partial: todayEval.partial,
    excludes,
    other_ccy:
      todayEval.partial || otherEval.partial
        ? null
        : { ccy: otherCcy, total: otherEval.totalCents !== null ? centsToStr(otherEval.totalCents) : null },
    fx: todayEval.fx ? { pair: "USD/SGD", rate: rate5ToStr(todayEval.fx.value), day: todayEval.fx.day } : null,
    excluded_illiquid: excludedIlliquid,
    changes,
    allocation,
    series: {
      range: { token: rangeToken, from: seriesFrom, to: TODAY_LOCAL },
      days: seriesDays,
      values: seriesValues,
      states: seriesStates,
      fx: seriesFx,
      fx_day: seriesFxDay,
      manual_updates: [...manualUpdatesMap.entries()]
        .sort(([a], [b]) => a.localeCompare(b))
        .map(([day, list]) => ({ day, holdings: list })),
    },
    accounts: [...accountsMap.values()].map((a) => ({
      name: a.name,
      value: a.hasVal ? centsToStr(a.valueCents) : null,
      partial: a.partial,
      holdings: a.holdings,
    })),
    manual_holdings: manualHoldings,
    attributions: ws.holdings.some((h) => h.kind === "market")
      ? ["Crypto prices by CoinGecko", "Equity closes by Yahoo Finance"]
      : [],
  };
}

function buildTodayResponse(opts = {}) {
  const sources = makeBaseSources(opts.sourcePatch ? { patch: opts.sourcePatch } : {});
  const work = buildWorkResponse(opts.workOpts ?? {});
  const personal = buildPersonalResponse({ month: "2026-12", ...(opts.personalOpts ?? {}) });
  const personalNov = buildPersonalResponse({ month: "2026-11", ...(opts.personalOpts ?? {}) });
  const wealth = buildWealthResponse({ range: "30d", ccy: "SGD", scope: "all", ...(opts.wealthOpts ?? {}) });
  const act7 = buildActivityResponse({ range: "7d", ...(opts.activityOpts ?? {}) });

  // Today assets block equals Wealth headline (All, SGD), with a 31-day trend (2026-11-28 .. 2026-12-28 per §2.3)
  const todayTrendDays = daysRange("2026-11-28", TODAY_LOCAL);
  assert.equal(todayTrendDays.length, 31, "Today assets trend must span 31 days (§2.3)");
  const wsToday = wealth.state === "not_configured" ? null : computeWealthState(opts.wealthOpts ?? {});
  const todayTrendValues = wsToday
    ? todayTrendDays.map((day) => {
        const ev = wsToday.evaluateDay(day, "SGD", "all");
        if (ev.missing || ev.partial) return null;
        return ev.totalCents !== null ? centsToStr(ev.totalCents) : null;
      })
    : [];

  const assets = opts.errors?.assets || wealth.state === "not_configured"
    ? null
    : {
        ccy: "SGD",
        total: wealth.total,
        partial: wealth.partial,
        excludes: wealth.excludes,
        change_day: wealth.changes?.day.since ? { since: wealth.changes.day.since, amount: wealth.changes.day.amount } : null,
        change_month: wealth.changes?.month.since ? { since: wealth.changes.month.since, amount: wealth.changes.month.amount } : null,
        trend: { from: todayTrendDays[0], values: todayTrendValues },
      };

  // Cumulative work trend for December
  const decDays = daysRange("2026-12-01", "2026-12-28");
  let workAcc = 0n;
  const workTrendVals = decDays.map((_d, k) => {
    let dayHas = false;
    for (const s of work.daily.series) {
      const v = s.values[k];
      if (v !== null) {
        workAcc += BigInt(Math.round(Number(v) * 100));
        dayHas = true;
      }
    }
    return dayHas ? centsToStr(workAcc) : null;
  });

  // Personal daily spend bars
  const pDays = daysRange("2026-12-01", "2026-12-28");
  const personalDailyVals = pDays.map((d) => {
    const dayRows = personal.transactions.filter((t) => t.day === d && t.counted && t.flow !== "income");
    // §2.3: bank rows prove nothing about their day. Outside the verified ranges only a manual row makes a day known.
    const verified = personal.coverage.ranges.some((r) => r.from <= d && d <= r.to);
    if (!verified && !personal.transactions.some((t) => t.day === d && t.origin === "manual")) return null;
    return centsToStr(dayRows.reduce((a, t) => a - BigInt(Math.round(Number(t.amount) * 100)), 0n));
  });

  // Pace
  const buildPersonalPace = () => {
    if (!personal.summary.compared) return null;
    const limit = personal.summary.compared.days;
    const cumMonth = (resp, maxD) => {
      let acc = 0n;
      return Array.from({ length: 31 }, (_, k) => {
        if (k + 1 > maxD) return null;
        const dStr = `${resp.month}-${String(k + 1).padStart(2, "0")}`;
        for (const t of resp.transactions) {
          if (t.day === dStr && t.counted && t.flow !== "income") acc -= BigInt(Math.round(Number(t.amount) * 100));
        }
        return centsToStr(acc);
      });
    };
    const curCum = cumMonth(personal, limit);
    const prevCum = cumMonth(personalNov, 30);
    const curLim = BigInt(Math.round(Number(curCum[limit - 1]) * 100));
    const prevLim = BigInt(Math.round(Number(prevCum[limit - 1]) * 100));
    return {
      ccy: "SGD",
      basis: "local",
      limit,
      current: { month: "2026-12", cumulative: curCum },
      previous: { month: "2026-11", cumulative: prevCum },
      delta: centsToStr(curLim - prevLim),
      coverage: { partial: false, excludes: [], pending: [], provisional: [], estimated: [] },
      later_excluded: Number(personal.summary.later ?? 0) !== 0,
    };
  };

  const buildWorkPace = () => {
    if (work.month.spent === null) return null;
    // §2.3: null from the first unknown day on. A day is unknown when the month's coverage excludes it for any provider.
    const firstUnknown = work.month.coverage.excludes
      .filter((ex) => ex.from !== null)
      .map((ex) => Number(ex.from.slice(8)))
      .reduce((a, b) => Math.min(a, b), 32);
    const curCum = Array.from({ length: 31 }, (_, k) =>
      k + 1 < firstUnknown && k < workTrendVals.length ? workTrendVals[k] : null);
    const prevCum = Array.from({ length: 31 }, () => null);
    return {
      ccy: "USD",
      basis: "utc",
      limit: 28,
      current: { month: "2026-12", cumulative: curCum },
      previous: { month: "2026-11", cumulative: prevCum },
      delta: null,
      coverage: work.month.coverage,
      later_excluded: false,
    };
  };

  // Shipped
  const shipped = opts.errors?.shipped
    ? null
    : act7.state === "not_configured"
      ? { state: "not_configured", through: null, yesterday: null, last7: null, daily: [] }
      : {
          state: "ok",
          through: sources.find((s) => s.id === "github")?.data_as_of ?? null,
          yesterday:
            opts.activityOpts?.awaitingGithub || opts.activityOpts?.firstFailure || opts.activityOpts?.newRepo || opts.activityOpts?.partialSearch
              ? null
              : {
                  commits: 1,
                  prs_merged: opts.activityOpts?.noPrs ? 0 : 1,
                  reviews: 1,
                  ci_pass_rate: opts.activityOpts?.ciMixed ? 50 : 100,
                  failed_runs: opts.activityOpts?.ciMixed ? 1 : 0,
                },
          last7:
            opts.activityOpts?.awaitingGithub || opts.activityOpts?.firstFailure || opts.activityOpts?.newRepo || opts.activityOpts?.partialSearch
              ? null
              : {
                  commits: act7.summary.commits.value,
                  prs_merged: act7.summary.prs_merged.value,
                  reviews: act7.summary.reviews.value,
                  ci_pass_rate: act7.summary.ci_pass_rate.value,
                  failed_runs: act7.ci.failed ?? 0,
                },
          daily: act7.daily.days.map((d, k) => ({
            day: d,
            commits: act7.daily.states[k] === "missing"
              ? null
              : act7.daily.series.reduce((s, r) => s + (r.commits[k] ?? 0), 0),
            state: act7.daily.states[k],
          })),
        };

  // The summary spans every month; the items above it are December's. All duplicate pairs of §8.5 lie in December.
  const reviewDuplicates = personal.review.items.filter((i) => i.kind === "duplicate").length;
  const reviewSummary = {
    total: personal.review.total_all_months,
    uncategorised: personal.review.total_all_months - reviewDuplicates,
    duplicates: reviewDuplicates,
    first_month: personal.review.total_all_months > 0 ? personal.review.next_month ?? "2026-12" : null,
  };

  // Attention items — derived with deduplicated server issue keys matching /sources
  const attention = opts.attention ?? (() => {
    const list = [];
    const seenKeys = new Set();
    const pushItem = (item) => {
      if (seenKeys.has(item.key)) return;
      seenKeys.add(item.key);
      list.push(item);
    };

    // Merge multiple coverage excludes for the same work source into one source:<id> item
    const workExBySource = new Map();
    for (const ex of work.month.coverage.excludes) {
      // An isolated missing day is named in the coverage; by itself it is not a source issue (§2.3).
      if (ex.reason === "missing") continue;
      const prev = workExBySource.get(ex.source);
      if (!prev) {
        workExBySource.set(ex.source, { ...ex });
      } else {
        prev.from = prev.from && ex.from ? (ex.from < prev.from ? ex.from : prev.from) : prev.from ?? ex.from;
        prev.to = prev.to && ex.to ? (ex.to > prev.to ? ex.to : prev.to) : prev.to ?? ex.to;
        if (ex.reason === "error" || ex.reason === "stale") prev.reason = ex.reason;
      }
    }
    for (const ex of workExBySource.values()) {
      const s = sources.find((x) => x.id === ex.source);
      pushItem({
        key: `source:${ex.source}`,
        kind: "source",
        level: s?.status === "error" ? "crit" : "warn",
        source: ex.source,
        name: ex.name,
        reason: ex.reason,
        from: ex.from,
        to: ex.to,
        view: "work",
      });
    }

    // Any other problem sources from /sources (activity, work not already covered, wealth, ledger)
    for (const s of sources) {
      if (s.kind === "manual") continue; // manual holdings emit balance:<id> below
      const isBad =
        s.status === "error" ||
        s.status === "stale" ||
        s.status === "not_configured" ||
        (s.status === "partial" && (s.flags.includes("awaiting") || s.flags.includes("incomplete")));
      if (!isBad) continue;
      const key = s.kind === "ledger" ? `import:${s.id}` : `source:${s.id}`;
      if (seenKeys.has(key)) continue;
      const reason =
        s.status === "error"
          ? "error"
          : s.status === "stale"
            ? "stale"
            : s.status === "not_configured"
              ? "not_configured"
              : s.flags.includes("awaiting")
                ? "awaiting"
                : "incomplete";
      const view =
        s.kind === "activity"
          ? "activity"
          : s.kind === "work"
            ? "work"
            : s.kind === "ledger"
              ? "personal"
              : "wealth";
      pushItem({
        key,
        kind: "source",
        level: s.status === "error" ? "crit" : "warn",
        source: s.id,
        name: s.name,
        reason,
        from: null,
        to: null,
        view,
      });
    }

    // Partial bank coverage without a bad source status (e.g. rows-only-alias)
    if (personal.state === "partial" && !seenKeys.has("import:dbs_csv")) {
      pushItem({
        key: "import:dbs_csv",
        kind: "source",
        level: "warn",
        source: "dbs_csv",
        name: "Bank coverage",
        reason: "incomplete",
        from: null,
        to: null,
        view: "personal",
      });
    }

    for (const p of work.providers) {
      if (p.budget_state === "over" || p.budget_state === "at") {
        pushItem({
          key: `budget:${p.id}`,
          kind: "budget",
          level: "crit",
          state: p.budget_state,
          provider: p.id,
          name: p.name,
          spent: p.spent,
          budget: p.budget,
          ccy: "USD",
          through: p.through,
          estimated: p.flags.includes("estimated"),
        });
      }
    }
    for (const ex of wealth.excludes) {
      if (ex.reason === "price_missing") {
        pushItem({ key: `price:${ex.holding_id}`, kind: "price_missing", level: "warn", holding_id: ex.holding_id, name: ex.name });
      }
    }
    for (const a of wealth.accounts) {
      for (const h of a.holdings) {
        if (h.state === "no_balance") {
          pushItem({ key: `balance:${h.id}`, kind: "balance_overdue", level: "warn", holding_id: h.id, name: h.name, reason: "no_balance", last_entry: null });
        } else if (h.overdue) {
          pushItem({ key: `balance:${h.id}`, kind: "balance_overdue", level: "warn", holding_id: h.id, name: h.name, reason: "overdue", last_entry: h.history[0]?.day ?? null });
        }
      }
    }
    if (personal.review.total_all_months > 0) {
      pushItem({
        key: "review",
        kind: "review",
        level: "info",
        total: reviewSummary.total,
        uncategorised: reviewSummary.uncategorised,
        duplicates: reviewSummary.duplicates,
        month: reviewSummary.first_month,
      });
    }
    const anth = work.providers.find((p) => p.id === "anthropic");
    if (anth && anth.budget_state !== "over" && anth.budget_state !== "at" && anth.projection && anth.budget) {
      const projPct = percentDisplay(BigInt(Math.round(Number(anth.projection) * 100)), BigInt(Math.round(Number(anth.budget) * 100)));
      if (projPct >= 80) {
        pushItem({
          key: "budget:anthropic",
          kind: "budget_watch",
          level: "info",
          provider: "anthropic",
          name: "Anthropic",
          percent: anth.percent,
          projected_percent: projPct,
          month_end: "2026-12-31",
        });
      }
    }
    if (act7.state === "not_configured") {
      pushItem({ key: "activity", kind: "activity_unavailable", level: "info" });
    }
    const rank = { crit: 0, warn: 1, info: 2 };
    list.sort((a, b) => rank[a.level] - rank[b.level]);
    return list;
  })();

  return {
    as_of: T_MS,
    today: todayClock(),
    sources,
    errors: opts.errors ?? {},
    assets,
    work: opts.errors?.work
      ? null
      : {
          ccy: "USD",
          month: "2026-12",
          spent: work.month.spent,
          budget: work.month.budget,
          percent: work.month.percent,
          coverage: work.month.coverage,
          trend: { from: "2026-12-01", values: workTrendVals },
        },
    personal: opts.errors?.personal
      ? null
      : {
          ccy: "SGD",
          month: "2026-12",
          state: personal.state,
          spent: personal.summary.spent,
          budget: personal.summary.budget,
          percent: personal.summary.percent,
          through: personal.coverage.through,
          compared: personal.summary.compared
            ? {
                days: personal.summary.compared.days,
                current: personal.summary.compared.current,
                previous: personal.summary.compared.previous,
              }
            : null,
          later: personal.summary.later,
          daily: { from: "2026-12-01", values: personalDailyVals },
        },
    pace: opts.errors?.pace ? null : { personal: buildPersonalPace(), work: buildWorkPace() },
    attention: opts.errors?.attention ? null : attention,
    shipped,
    review: opts.errors?.review ? null : reviewSummary,
  };
}

// ---- 7. Emit Manifest and Bodies ----

fs.rmSync(BODIES_DIR, { recursive: true, force: true });
fs.rmSync(REQUESTS_DIR, { recursive: true, force: true });
fs.mkdirSync(BODIES_DIR, { recursive: true });
fs.mkdirSync(REQUESTS_DIR, { recursive: true });

fs.writeFileSync(path.join(REQUESTS_DIR, "dbs-savings-dec.csv"), DIRTY_CSV, "utf8");
fs.writeFileSync(path.join(REQUESTS_DIR, "dbs-savings-dec-clean.csv"), CLEAN_CSV, "utf8");
fs.writeFileSync(path.join(REQUESTS_DIR, "unsupported-format.csv"), UNSUPPORTED_CSV, "utf8");

const entries = [];
const seenFiles = new Set();

function record({
  overlay,
  role = "owner",
  method = "GET",
  path: reqPath,
  query = "",
  step = "",
  request = { content_type: null, body: null, body_file: null },
  status = 200,
  body,
}) {
  const canonQ = canonicalQuery(reqPath, query, { materialiseDefaults: method === "GET" });
  const entry = {
    overlay,
    role,
    method,
    path: reqPath,
    query: canonQ,
    step,
    request,
    status,
    file: entryFileName({ overlay, role, method, path: reqPath, query: canonQ, step }),
  };
  if (seenFiles.has(entry.file)) {
    throw new Error(`Duplicate fixture entry: ${overlay} ${method} ${reqPath}?${canonQ} step=${step}`);
  }
  seenFiles.add(entry.file);
  entries.push(entry);
  fs.writeFileSync(path.join(BODIES_DIR, entry.file), `${JSON.stringify(body, null, 2)}\n`, "utf8");
  return entry;
}

// Check value assertion from CONTRACT.md §8.1!
const checkFile = entryFileName({
  overlay: "base",
  role: "owner",
  method: "GET",
  path: "/api/v1/insights/spending/work",
  query: "fixed=1&range=mtd",
  step: "",
});
assert.equal(
  checkFile,
  "07e65c0b20112cf3953818f11c3fd72486918b1a00f1c10155da66490139f23f.json",
  "CONTRACT §8.1 check value must match exactly",
);

const BASE_REVIEW = { total: 6, uncategorised: 5, duplicates: 1, first_month: "2026-12" };
const BASE_ISSUES = [{ key: "balance:cpf", level: "warn", reason: "CPF balance overdue" }];

// ---- BASE standalone GETs ----
function assertSnapshotConsistency(name, sourcesResp, todayResp) {
  const isServerKey = (k) =>
    k.startsWith("source:") || k.startsWith("import:") || k.startsWith("price:") || k.startsWith("balance:");
  const srcKeys = sourcesResp.issues.map((i) => i.key);
  assert.equal(new Set(srcKeys).size, srcKeys.length, `${name}: duplicate keys in Sources.issues: ${srcKeys.join(",")}`);
  assert.equal(sourcesResp.to_check, sourcesResp.issues.length, `${name}: Sources.to_check mismatch`);

  if (todayResp.attention) {
    const attKeys = todayResp.attention.map((a) => a.key);
    assert.equal(new Set(attKeys).size, attKeys.length, `${name}: duplicate keys in Today.attention: ${attKeys.join(",")}`);
    const attServerKeys = attKeys.filter(isServerKey).sort();
    const srcServerKeys = srcKeys.filter(isServerKey).sort();
    assert.deepEqual(
      attServerKeys,
      srcServerKeys,
      `${name}: Today.attention server keys (${attServerKeys.join(",")}) must match Sources.issues (${srcServerKeys.join(",")})`,
    );
  }
  if (todayResp.assets) {
    assert.equal(todayResp.assets.trend.values.length, 31, `${name}: Today assets.trend must have 31 points (§2.3)`);
    assert.equal(todayResp.assets.trend.from, "2026-11-28", `${name}: Today assets.trend must start on 2026-11-28`);
  }
}

/** Every state follows the coverage rules of §§2.2-2.3, or it is not written. */
function assertCoverage(name, sources, today, personalOpts = {}) {
  const personal = buildPersonalResponse({ month: "2026-12", ...personalOpts });
  assert.deepEqual(stateProblems({ sources, today, personal }), [], `${name}: contradicts the coverage rules`);
}

const baseSourcesResp = buildSourcesResponse(makeBaseSources(), BASE_ISSUES, BASE_REVIEW);
const baseTodayResp = buildTodayResponse();
assertSnapshotConsistency("base", baseSourcesResp, baseTodayResp);
assertCoverage("base", baseSourcesResp, baseTodayResp);
record({ overlay: "base", path: "/api/v1/insights/sources", body: baseSourcesResp });
record({ overlay: "base", path: "/api/v1/insights/today", body: baseTodayResp });

for (const range of ["30d", "7d", "mtd", "90d"]) {
  record({ overlay: "base", path: "/api/v1/insights/activity", query: `range=${range}`, body: buildActivityResponse({ range }) });
}
record({ overlay: "base", path: "/api/v1/insights/activity", query: "range=30d&repo=fixture/penatia", body: buildActivityResponse({ range: "30d", repo: "fixture/penatia" }) });
record({ overlay: "base", path: "/api/v1/insights/activity", query: "range=30d&repo=other", body: buildActivityResponse({ range: "30d", repo: "other" }) });

for (const d of ["2026-12-28", "2026-12-27", "2026-12-24", "2026-12-15", "2026-04-10"]) {
  record({ overlay: "base", path: "/api/v1/insights/activity/day", query: `day=${d}`, body: buildActivityDayResponse(d) });
}
record({ overlay: "base", path: "/api/v1/insights/activity/repo", query: "repo=fixture/penatia&range=30d", body: buildActivityRepoResponse("fixture/penatia", "30d") });

for (const range of ["mtd", "7d", "30d", "90d"]) {
  record({ overlay: "base", path: "/api/v1/insights/spending/work", query: `range=${range}&fixed=1`, body: buildWorkResponse({ range, fixed: true }) });
}
record({ overlay: "base", path: "/api/v1/insights/spending/work", query: "range=mtd&fixed=0", body: buildWorkResponse({ range: "mtd", fixed: false }) });

for (const m of ["2026-12", "2026-11", "2026-10"]) {
  record({ overlay: "base", path: "/api/v1/insights/spending/personal", query: `month=${m}`, body: buildPersonalResponse({ month: m }) });
}

for (const range of ["12m", "90d", "30d", "7d"]) {
  record({ overlay: "base", path: "/api/v1/insights/wealth", query: `range=${range}&ccy=SGD&scope=all`, body: buildWealthResponse({ range, ccy: "SGD", scope: "all" }) });
}
record({ overlay: "base", path: "/api/v1/insights/wealth", query: "range=12m&ccy=USD&scope=all", body: buildWealthResponse({ range: "12m", ccy: "USD", scope: "all" }) });
record({ overlay: "base", path: "/api/v1/insights/wealth", query: "range=12m&ccy=SGD&scope=liquid", body: buildWealthResponse({ range: "12m", ccy: "SGD", scope: "liquid" }) });

// ---- OVERLAYS (§8.7 & §8.9) ----

function recordOverlay(name, { sourcePatch, issues, review, workOpts, activityOpts, personalOpts, wealthOpts, todayErrors, extra }) {
  const srcs = makeBaseSources(sourcePatch ? { patch: sourcePatch } : {});
  const sourcesResp = buildSourcesResponse(srcs, issues, review ?? BASE_REVIEW);
  const todayResp = buildTodayResponse({ sourcePatch, workOpts: { sourcePatch, ...workOpts }, activityOpts: { sourcePatch, ...activityOpts }, personalOpts: { sourcePatch, ...personalOpts }, wealthOpts: { sourcePatch, ...wealthOpts }, errors: todayErrors });
  assertSnapshotConsistency(name, sourcesResp, todayResp);
  assertCoverage(name, sourcesResp, todayResp, { sourcePatch, ...personalOpts });
  record({ overlay: name, path: "/api/v1/insights/sources", body: sourcesResp });
  record({ overlay: name, path: "/api/v1/insights/today", body: todayResp });
  if (workOpts || extra?.includes("work")) {
    record({ overlay: name, path: "/api/v1/insights/spending/work", query: "range=mtd&fixed=1", body: buildWorkResponse({ sourcePatch, ...workOpts }) });
  }
  if (activityOpts || extra?.includes("activity")) {
    record({ overlay: name, path: "/api/v1/insights/activity", query: "range=30d", body: buildActivityResponse({ sourcePatch, range: "30d", ...activityOpts }) });
    record({ overlay: name, path: "/api/v1/insights/activity", query: "range=7d", body: buildActivityResponse({ sourcePatch, range: "7d", ...activityOpts }) });
  }
  if (personalOpts || extra?.includes("personal")) {
    record({ overlay: name, path: "/api/v1/insights/spending/personal", query: "month=2026-12", body: buildPersonalResponse({ sourcePatch, month: "2026-12", ...personalOpts }) });
  }
  if (wealthOpts || extra?.includes("wealth")) {
    record({ overlay: name, path: "/api/v1/insights/wealth", query: "range=12m&ccy=SGD&scope=all", body: buildWealthResponse({ sourcePatch, range: "12m", ccy: "SGD", scope: "all", ...wealthOpts }) });
  }
}

// stale-aws
recordOverlay("stale-aws", {
  sourcePatch: (list) => {
    const aws = list.find((s) => s.id === "aws");
    aws.status = "stale";
    aws.flags = ["estimated"];
    aws.covered_through = "2026-12-26";
    aws.last_attempt_at = Date.parse("2026-12-26T00:12:00Z");
    aws.last_success_at = Date.parse("2026-12-26T00:12:00Z");
  },
  issues: [{ key: "source:aws", level: "warn", reason: "AWS data is stale" }, ...BASE_ISSUES],
  workOpts: { staleAws: true },
});

// error-openai
recordOverlay("error-openai", {
  sourcePatch: (list) => {
    const oa = list.find((s) => s.id === "openai");
    oa.status = "error";
    oa.flags = [];
    oa.covered_through = "2026-12-27";
    oa.last_success_at = Date.parse("2026-12-28T00:02:00Z");
    oa.last_failure_at = Date.parse("2026-12-28T01:02:00Z");
    oa.error = { kind: "auth", http_status: 401, message: "Unauthorized" };
  },
  issues: [{ key: "source:openai", level: "crit", reason: "OpenAI fetch failed" }, ...BASE_ISSUES],
  workOpts: { errorOpenai: true },
});

// unset-openrouter
recordOverlay("unset-openrouter", {
  sourcePatch: (list) => {
    const or = list.find((s) => s.id === "openrouter");
    or.status = "not_configured";
    or.flags = [];
    or.covered_through = null;
    or.last_attempt_at = null;
    or.last_success_at = null;
  },
  issues: [{ key: "source:openrouter", level: "warn", reason: "OpenRouter not configured" }, ...BASE_ISSUES],
  workOpts: { unsetOpenRouter: true },
});

// awaiting-fixed
recordOverlay("awaiting-fixed", {
  sourcePatch: (list) => {
    const fx = list.find((s) => s.id === "fixed");
    fx.status = "partial";
    fx.flags = ["awaiting", "manual"];
    fx.covered_through = null;
    fx.data_as_of = null;
    fx.last_attempt_at = null;
    fx.last_success_at = null;
    fx.next_attempt_at = null;
  },
  issues: [{ key: "source:fixed", level: "warn", reason: "Fixed bills waiting for first run" }, ...BASE_ISSUES],
  workOpts: { awaitingFixed: true },
});

// partial-qqq
const QQQ_CUT = new Map([...MARKET_BASE.qqqPx.entries()].filter(([d]) => d <= "2026-12-18"));
recordOverlay("partial-qqq", {
  issues: [{ key: "price:qqq", level: "warn", reason: "QQQ price missing" }, ...BASE_ISSUES],
  wealthOpts: { qqqMap: QQQ_CUT },
});

// no-github
recordOverlay("no-github", {
  sourcePatch: (list) => {
    const gh = list.find((s) => s.id === "github");
    gh.status = "not_configured";
    gh.flags = [];
    gh.covered_through = null;
    gh.data_as_of = null;
    gh.last_attempt_at = null;
    gh.last_success_at = null;
  },
  issues: [{ key: "source:github", level: "warn", reason: "GitHub not configured" }, ...BASE_ISSUES],
  activityOpts: { noGithub: true },
  workOpts: { noGithub: true },
});

// no-prs
recordOverlay("no-prs", {
  issues: BASE_ISSUES,
  activityOpts: { noPrs: true },
  workOpts: { noPrs: true },
});

// pr-earlier
recordOverlay("pr-earlier", {
  issues: BASE_ISSUES,
  activityOpts: { prEarlier: true },
});

// ci-mixed
recordOverlay("ci-mixed", {
  issues: BASE_ISSUES,
  activityOpts: { ciMixed: true },
});

// no-csv
recordOverlay("no-csv", {
  sourcePatch: (list) => {
    const csv = list.find((s) => s.id === "dbs_csv");
    csv.status = "not_configured";
    csv.covered_through = null;
  },
  issues: [...BASE_ISSUES, { key: "import:dbs_csv", level: "warn", reason: "No bank import" }],
  review: { total: 0, uncategorised: 0, duplicates: 0, first_month: null },
  personalOpts: { emptyLedger: true, rows: [], months: ["2026-12"] },
});

// empty-db
recordOverlay("empty-db", {
  sourcePatch: (list) => {
    list.splice(9, 4); // remove manual:* holdings
    for (const s of list) {
      s.status = "not_configured";
      s.flags = [];
      s.covered_through = null;
      s.data_as_of = null;
      s.last_attempt_at = null;
      s.last_success_at = null;
      s.next_attempt_at = null;
    }
  },
  issues: [
    "github", "anthropic", "openai", "openrouter", "aws", "fixed", "fx", "yahoo", "coingecko",
  ].map((id) => ({ key: `source:${id}`, level: "warn", reason: `${id} not configured` })).concat([
    { key: "import:dbs_csv", level: "warn", reason: "No bank import" },
  ]),
  review: { total: 0, uncategorised: 0, duplicates: 0, first_month: null },
  activityOpts: { noGithub: true },
  workOpts: { noGithub: true, unsetOpenRouter: true },
  personalOpts: { emptyLedger: true, rows: [], months: ["2026-12"] },
  wealthOpts: { notConfigured: true },
});

// awaiting-github
recordOverlay("awaiting-github", {
  sourcePatch: (list) => {
    const gh = list.find((s) => s.id === "github");
    gh.status = "partial";
    gh.flags = ["awaiting"];
    gh.covered_through = null;
    gh.data_as_of = null;
    gh.last_attempt_at = null;
    gh.last_success_at = null;
  },
  issues: [{ key: "source:github", level: "warn", reason: "GitHub waiting for first run" }, ...BASE_ISSUES],
  activityOpts: { awaitingGithub: true },
});

// first-failure
recordOverlay("first-failure", {
  sourcePatch: (list) => {
    const gh = list.find((s) => s.id === "github");
    gh.status = "error";
    gh.flags = [];
    gh.covered_through = null;
    gh.data_as_of = null;
    gh.last_attempt_at = Date.parse("2026-12-28T01:05:00Z");
    gh.last_success_at = null;
    gh.last_failure_at = Date.parse("2026-12-28T01:05:00Z");
    gh.error = { kind: "network", http_status: null, message: "connection refused" };
  },
  issues: [{ key: "source:github", level: "crit", reason: "GitHub fetch failed" }, ...BASE_ISSUES],
  activityOpts: { firstFailure: true },
});

// new-repo
recordOverlay("new-repo", {
  sourcePatch: (list) => {
    const gh = list.find((s) => s.id === "github");
    gh.status = "partial";
    gh.flags = ["incomplete"];
  },
  issues: [{ key: "source:github", level: "warn", reason: "GitHub partly fetched" }, ...BASE_ISSUES],
  activityOpts: { newRepo: true },
  workOpts: { ghIncomplete: true },
});

// partial-search
recordOverlay("partial-search", {
  sourcePatch: (list) => {
    const gh = list.find((s) => s.id === "github");
    gh.status = "partial";
    gh.flags = ["incomplete"];
    gh.last_incomplete_at = Date.parse("2026-12-28T01:05:00Z");
    gh.last_success_at = Date.parse("2026-12-28T00:55:00Z");
    gh.data_as_of = Date.parse("2026-12-28T00:55:00Z");
  },
  issues: [{ key: "source:github", level: "warn", reason: "GitHub partly fetched" }, ...BASE_ISSUES],
  activityOpts: { partialSearch: true },
  workOpts: { ghIncomplete: true },
});
record({
  overlay: "partial-search",
  path: "/api/v1/insights/activity/day",
  query: "day=2026-12-27",
  body: buildActivityDayResponse("2026-12-27", null, { partialSearch: true }),
});

// missing-usage
recordOverlay("missing-usage", {
  issues: BASE_ISSUES,
  workOpts: { missingUsageGpt5: true },
});

// gap-day
recordOverlay("gap-day", {
  // The source itself is only settling, which §2.3 does not count as an issue; the gap is named in the coverage.
  issues: BASE_ISSUES,
  workOpts: { gapAnthropic10Dec: true },
});

// clear (§8.7: no issues, no attention items, "Nothing needs you")
const CLEAR_LEDGER = LEDGER_BASE.filter((r) => !r.duplicate_of).map((r) => ({
  ...r,
  category: r.category ?? (r.flow === "spend" ? "Shopping" : null),
  category_source: r.category_source ?? (r.flow === "spend" ? { by: "manual" } : null),
}));
const CLEAR_HOLDINGS = HOLDINGS_BASE.map((h) =>
  h.id === "cpf" ? { ...h, balances: [...h.balances, ["2026-12-28", 5200000n]] } : h,
);
recordOverlay("clear", {
  sourcePatch: (list) => {
    const cpf = list.find((s) => s.id === "manual:cpf");
    cpf.status = "current";
    cpf.flags = ["manual"];
    cpf.covered_through = "2026-12-28";
  },
  issues: [],
  review: { total: 0, uncategorised: 0, duplicates: 0, first_month: null },
  workOpts: { budgets: { aws: 4000n, anthropic: 50000n } },
  personalOpts: { rows: CLEAR_LEDGER },
  wealthOpts: { holdings: CLEAR_HOLDINGS },
});

// Supplementary §8.9 overlays
// block-error-shipped
recordOverlay("block-error-shipped", {
  issues: BASE_ISSUES,
  todayErrors: { shipped: "unavailable" },
});

// combined-insights (stale-aws + partial-qqq)
recordOverlay("combined-insights", {
  sourcePatch: (list) => {
    const aws = list.find((s) => s.id === "aws");
    aws.status = "stale";
    aws.flags = ["estimated"];
    aws.covered_through = "2026-12-26";
    aws.last_attempt_at = Date.parse("2026-12-26T00:12:00Z");
    aws.last_success_at = Date.parse("2026-12-26T00:12:00Z");
  },
  issues: [
    { key: "source:aws", level: "warn", reason: "AWS data is stale" },
    { key: "price:qqq", level: "warn", reason: "QQQ price missing" },
    ...BASE_ISSUES,
  ],
  workOpts: { staleAws: true },
  wealthOpts: { qqqMap: QQQ_CUT },
});

// missing-fx (§8.9)
const FX_CUT = new Map([...MARKET_BASE.fx.entries()].filter(([d]) => d < "2026-12-14"));
recordOverlay("missing-fx", {
  issues: BASE_ISSUES,
  workOpts: { noFx: true },
  wealthOpts: { fxMap: FX_CUT },
});

// The bank source as §2.2 derives it when the verified periods form no prefix of the current month.
const bankPartial = (coveredThrough) => (list) =>
  Object.assign(list.find((s) => s.id === "dbs_csv"), { status: "partial", flags: ["incomplete"], covered_through: coveredThrough });
const PARTIAL_BANK_ISSUES = [...BASE_ISSUES, { key: "import:dbs_csv", level: "warn", reason: "Bank coverage incomplete" }];

// empty-month (§8.9: Nov certified empty 0.00, Oct empty null). The November period still makes the account contribute to December.
// Only November has a verified period, so October is not in `months` (§2.3); it can still be opened by its address.
const EMPTY_MONTHS = ["2026-12", "2026-11"];
recordOverlay("empty-month", {
  sourcePatch: bankPartial("2026-11-30"),
  issues: PARTIAL_BANK_ISSUES,
  review: { total: 0, uncategorised: 0, duplicates: 0, first_month: null },
  personalOpts: {
    rows: [],
    months: EMPTY_MONTHS,
    state: "empty",
    coverage: { ranges: [], through: null, last_row: null, accounts: [{ account: "dbs-savings", through: null, rows_only: false }] },
    emptyLedger: true,
  },
});
record({
  overlay: "empty-month",
  path: "/api/v1/insights/spending/personal",
  query: "month=2026-11",
  body: buildPersonalResponse({
    month: "2026-11",
    sourcePatch: bankPartial("2026-11-30"),
    rows: [],
    months: EMPTY_MONTHS,
    state: "covered",
    canCompare: false,
    coverage: {
      ranges: [{ from: "2026-11-01", to: "2026-11-30" }],
      through: "2026-11-30",
      last_row: null,
      accounts: [{ account: "dbs-savings", through: "2026-11-30", rows_only: false }],
    },
    emptyLedger: true,
  }),
});
record({
  overlay: "empty-month",
  path: "/api/v1/insights/spending/personal",
  query: "month=2026-10",
  body: buildPersonalResponse({
    month: "2026-10",
    sourcePatch: bankPartial("2026-11-30"),
    rows: [],
    months: EMPTY_MONTHS,
    state: "empty",
    canCompare: false,
    coverage: { ranges: [], through: null, last_row: null, accounts: [] },
    knownAccounts: ["dbs-savings"],
    emptyLedger: true,
  }),
});

// rows-only-alias (§8.9: second account alias has CSV rows without period coverage, so no day is verified for every
// account and the comparison is null)
const ROWS_ONLY_LEDGER = [
  ...LEDGER_BASE,
  {
    id: "901", version: 1, account: "ocbc-card", day: "2026-12-23",
    merchant: "Cold Storage", description: "Cold Storage", amountCents: -4250n,
    ccy: "SGD", flow: "spend", category: "Groceries", category_source: { by: "rule", pattern: "COLD STORAGE" },
    origin: "csv", provisional: false, duplicate_of: null, superseded: false, note: "",
  },
  {
    id: "902", version: 1, account: "ocbc-card", day: "2026-12-20",
    merchant: "Grab ride", description: "Grab ride", amountCents: -1620n,
    ccy: "SGD", flow: "spend", category: "Transport", category_source: { by: "rule", pattern: "GRAB" },
    origin: "csv", provisional: false, duplicate_of: null, superseded: false, note: "",
  },
  {
    id: "903", version: 1, account: "ocbc-card", day: "2026-12-18",
    merchant: "Ya Kun Kaya Toast", description: "Ya Kun Kaya Toast", amountCents: -1260n,
    ccy: "SGD", flow: "spend", category: "Dining", category_source: { by: "rule", pattern: "YA KUN" },
    origin: "csv", provisional: false, duplicate_of: null, superseded: false, note: "",
  },
];
recordOverlay("rows-only-alias", {
  sourcePatch: bankPartial("2026-12-26"),
  issues: PARTIAL_BANK_ISSUES,
  personalOpts: {
    rows: ROWS_ONLY_LEDGER,
    canCompare: false,
    state: "partial",
    coverage: {
      ranges: [],
      through: null,
      last_row: "2026-12-26",
      accounts: [
        { account: "dbs-savings", through: "2026-12-26", rows_only: false },
        { account: "ocbc-card", through: null, rows_only: true },
      ],
    },
  },
});

// zero-wealth (§8.9)
const ZERO_HOLDINGS = HOLDINGS_BASE.filter((h) => h.kind === "manual").map((h) => ({
  ...h,
  balances: [["2026-12-28", 0n]],
}));
recordOverlay("zero-wealth", {
  sourcePatch: (list) => {
    const cpf = list.find((s) => s.id === "manual:cpf");
    if (cpf) {
      cpf.status = "current";
      cpf.flags = ["manual"];
      cpf.covered_through = "2026-12-28";
    }
  },
  issues: [],
  wealthOpts: { holdings: ZERO_HOLDINGS },
});

// no-balance-holding (§8.6 & §8.9)
const NO_BAL_HOLDINGS = [
  ...HOLDINGS_BASE,
  {
    id: "new", account: "New account", name: "New cash", class: "cash", className: "Cash", classSlot: 1,
    ccy: "SGD", liquid: true, kind: "manual", opened_on: "2026-12-01", balances: [],
  },
];
recordOverlay("no-balance-holding", {
  issues: [...BASE_ISSUES, { key: "balance:new", level: "warn", reason: "New cash has no balance entered yet" }],
  wealthOpts: { holdings: NO_BAL_HOLDINGS },
});

/**
 * Everything the web app reads again after a write, built from one ledger and one set of holdings, so that the report,
 * the review badge, the source list and Today always describe the same moment. Step: `browser-state-<name>`.
 */
function recordState(name, { overlay = "base", rows, personal = {}, wealth, months = ["2026-12"], sourcePatch, issues = BASE_ISSUES }) {
  const step = `browser-state-${name}`;
  const personalOpts = { sourcePatch, ...(rows ? { rows } : {}), ...personal };
  const wealthOpts = { sourcePatch, ...wealth };
  const today = buildTodayResponse({ sourcePatch, workOpts: { sourcePatch }, activityOpts: { sourcePatch }, personalOpts, wealthOpts });
  const sources = buildSourcesResponse(makeBaseSources(sourcePatch ? { patch: sourcePatch } : {}), issues, today.review);
  assertSnapshotConsistency(step, sources, today);
  assertCoverage(step, sources, today, personalOpts);
  record({ overlay, path: "/api/v1/insights/sources", step, body: sources });
  record({ overlay, path: "/api/v1/insights/today", step, body: today });
  for (const month of months) {
    record({ overlay, path: "/api/v1/insights/spending/personal", query: `month=${month}`, step, body: buildPersonalResponse({ month, ...personalOpts }) });
  }
  if (wealth) {
    record({ overlay, path: "/api/v1/insights/wealth", query: "range=12m&ccy=SGD&scope=all", step, body: buildWealthResponse({ range: "12m", ccy: "SGD", scope: "all", ...wealthOpts }) });
  }
}

const cpfUpdated = (day) => (list) => {
  const cpf = list.find((s) => s.id === "manual:cpf");
  Object.assign(cpf, { status: "current", flags: ["manual"], covered_through: day });
};
const bankThrough = (day) => (list) => {
  list.find((s) => s.id === "dbs_csv").covered_through = day;
};

// ---- 8. SHARED WRITE SCRIPTS (§8.5 — 9 scripts, 30 operations, 18 shared GETs) ----

const P_BASE = buildPersonalResponse({ month: "2026-12" });
const W_BASE = buildWealthResponse({ range: "12m", ccy: "SGD", scope: "all" });
const W_PARTIAL = buildWealthResponse({ range: "12m", ccy: "SGD", scope: "all", qqqMap: QQQ_CUT });

// Script 1: a09-success
{
  const addBody = {
    client_id: "00000000-0000-4000-8000-000000000009",
    merchant: "Toast Box",
    amount: "6.40",
    day: "2026-12-28",
    flow: "spend",
    category: null,
    note: "",
    account: "dbs-savings",
  };
  const newRow = {
    id: "1001", version: 1, account: "dbs-savings", day: "2026-12-28",
    merchant: "Toast Box", description: "Toast Box", amountCents: -640n,
    ccy: "SGD", flow: "spend", category: null, category_source: null,
    origin: "manual", provisional: true, duplicate_of: null, superseded: false, note: "",
  };
  const pAfter = buildPersonalResponse({ month: "2026-12", rows: [...LEDGER_BASE, newRow] });
  assert.equal(pAfter.summary.spent, "2072.65");
  assert.equal(pAfter.summary.later, "6.40");
  assert.equal(pAfter.review.total_all_months, 7);

  record({ overlay: "base", method: "GET", path: "/api/v1/insights/spending/personal", query: "month=2026-12", step: "a09-success/001", body: P_BASE });
  record({ overlay: "base", method: "POST", path: "/api/v1/insights/ledger/transactions", step: "a09-success/002", status: 201, request: { content_type: "application/json", body: addBody, body_file: null }, body: { tx: toWireTx(newRow), possible_duplicate: false, review_total: 7 } });
  record({ overlay: "base", method: "GET", path: "/api/v1/insights/spending/personal", query: "month=2026-12", step: "a09-success/003", body: pAfter });
  recordState("a09", { rows: [...LEDGER_BASE, newRow] });
}

// Script 2: retry-add
{
  const addBody = {
    client_id: "00000000-0000-4000-8000-000000000019",
    merchant: "Toast Box",
    amount: "6.40",
    day: "2026-12-28",
    flow: "spend",
    category: null,
    note: "",
    account: "dbs-savings",
  };
  const rowV1 = {
    id: "1001", version: 1, account: "dbs-savings", day: "2026-12-28",
    merchant: "Toast Box", description: "Toast Box", amountCents: -640n,
    ccy: "SGD", flow: "spend", category: null, category_source: null,
    origin: "manual", provisional: true, duplicate_of: null, superseded: false, note: "",
  };
  const rowV2 = { ...rowV1, version: 2, note: "Breakfast" };
  const pAfter = buildPersonalResponse({ month: "2026-12", rows: [...LEDGER_BASE, rowV2] });

  record({ overlay: "base", method: "POST", path: "/api/v1/insights/ledger/transactions", step: "retry-add/001", status: 201, request: { content_type: "application/json", body: addBody, body_file: null }, body: { tx: toWireTx(rowV1), possible_duplicate: false, review_total: 7 } });
  record({ overlay: "base", method: "PATCH", path: "/api/v1/insights/ledger/transactions/1001", step: "retry-add/002", status: 200, request: { content_type: "application/json", body: { expected_version: 1, note: "Breakfast" }, body_file: null }, body: { tx: toWireTx(rowV2), possible_duplicate: false, review_total: 7 } });
  record({ overlay: "base", method: "POST", path: "/api/v1/insights/ledger/transactions", step: "retry-add/003", status: 200, request: { content_type: "application/json", body: addBody, body_file: null }, body: { tx: toWireTx(rowV2), possible_duplicate: false, review_total: 7 } });
  record({ overlay: "base", method: "GET", path: "/api/v1/insights/spending/personal", query: "month=2026-12", step: "retry-add/004", body: pAfter });
}

// Script 3: a10-success
{
  const updated = LEDGER_BASE.map((r) => (r.id === "108" ? { ...r, version: 2, note: "Gift" } : r));
  const row108 = updated.find((r) => r.id === "108");
  record({ overlay: "base", method: "GET", path: "/api/v1/insights/spending/personal", query: "month=2026-12", step: "a10-success/001", body: P_BASE });
  record({ overlay: "base", method: "PATCH", path: "/api/v1/insights/ledger/transactions/108", step: "a10-success/002", status: 200, request: { content_type: "application/json", body: { expected_version: 1, note: "Gift" }, body_file: null }, body: { tx: toWireTx(row108), possible_duplicate: false, review_total: 6 } });
  record({ overlay: "base", method: "GET", path: "/api/v1/insights/spending/personal", query: "month=2026-12", step: "a10-success/003", body: buildPersonalResponse({ month: "2026-12", rows: updated }) });
}

// Script 4: a11-success (check preview digest!)
{
  const previewDigest = sha256Hex(canonicalJson(["SQ *KIOSK", "Dining", null, [["114", 1]]]));
  assert.equal(previewDigest, "b6007eb82d0cacd878b74ecd76f3ff6ddeadbe40467c2ec7d1e78f2e63b04d24");
  const row114 = LEDGER_BASE.find((r) => r.id === "114");
  const updated = LEDGER_BASE.map((r) => {
    if (r.id === "93") return { ...r, version: 2, category: "Dining", category_source: { by: "manual" } };
    if (r.id === "114") return { ...r, version: 2, category: "Dining", category_source: { by: "rule", pattern: "SQ *KIOSK" } };
    return r;
  });
  const pAfter = buildPersonalResponse({ month: "2026-12", rows: updated });
  assert.equal(pAfter.categories.find((c) => c.name === "Dining").spent, "389.50");
  assert.equal(pAfter.categories.find((c) => c.name === "Uncategorised").spent, "239.30");
  assert.equal(pAfter.review.total_all_months, 4);

  record({ overlay: "base", method: "GET", path: "/api/v1/insights/spending/personal", query: "month=2026-12", step: "a11-success/001", body: P_BASE });
  record({ overlay: "base", method: "GET", path: "/api/v1/insights/ledger/rules/preview", query: "category=Dining&transaction_id=93", step: "a11-success/002", body: { pattern: "SQ *KIOSK", matches: [toWireTx(row114)], preview: previewDigest } });
  record({ overlay: "base", method: "POST", path: "/api/v1/insights/ledger/transactions/93/category", step: "a11-success/003", status: 200, request: { content_type: "application/json", body: { category: "Dining", rule: true, expected_version: 1, preview: previewDigest }, body_file: null }, body: { tx: toWireTx(updated.find((r) => r.id === "93")), rule_applied_to: 1, review_total: 4 } });
  record({ overlay: "base", method: "GET", path: "/api/v1/insights/spending/personal", query: "month=2026-12", step: "a11-success/004", body: pAfter });
  recordState("a11", { rows: updated });
}

// Script 5: a12-success
{
  const updated = LEDGER_BASE.map((r) => {
    if (r.id === "116") return { ...r, version: 2, superseded: true };
    if (r.id === "117") return { ...r, version: 2, note: "Birthday dinner" };
    return r;
  });
  const pAfter = buildPersonalResponse({ month: "2026-12", rows: updated });
  assert.equal(pAfter.review.total_all_months, 5);
  assert.equal(pAfter.summary.spent, "2066.25");

  record({ overlay: "base", method: "GET", path: "/api/v1/insights/spending/personal", query: "month=2026-12", step: "a12-success/001", body: P_BASE });
  record({ overlay: "base", method: "POST", path: "/api/v1/insights/ledger/transactions/116/duplicate", step: "a12-success/002", status: 200, request: { content_type: "application/json", body: { resolution: "same", expected_version: 1, original_expected_version: 1 }, body_file: null }, body: { kept: [toWireTx(updated.find((r) => r.id === "117"))], review_total: 5 } });
  record({ overlay: "base", method: "GET", path: "/api/v1/insights/spending/personal", query: "month=2026-12", step: "a12-success/003", body: pAfter });
  recordState("a12", { rows: updated });
}

// Script 6: a13-success
{
  const pAfter = buildPersonalResponse({ month: "2026-12", subDecision: { key: "SIMPLY FITNESS", decision: "confirmed" } });
  assert.equal(pAfter.subscriptions.monthly_total, "122.78");
  assert.equal(pAfter.subscriptions.candidate.merchant_key, "SINGTEL");

  record({ overlay: "base", method: "GET", path: "/api/v1/insights/spending/personal", query: "month=2026-12", step: "a13-success/001", body: P_BASE });
  record({ overlay: "base", method: "PUT", path: "/api/v1/insights/ledger/subscriptions/SIMPLY%20FITNESS", query: "month=2026-12", step: "a13-success/002", status: 200, request: { content_type: "application/json", body: { decision: "confirmed" }, body_file: null }, body: { subscriptions: pAfter.subscriptions, review_total: 6 } });
  record({ overlay: "base", method: "GET", path: "/api/v1/insights/spending/personal", query: "month=2026-12", step: "a13-success/003", body: pAfter });
  recordState("a13", { personal: { subDecision: { key: "SIMPLY FITNESS", decision: "confirmed" } } });
}

// Rows 27–28 Dec that both DBS files add to the base ledger.
const NEW_CSV_ROWS = [
  { id: "1001", version: 1, account: "dbs-savings", day: "2026-12-28", merchant: "SHOPEE SG", description: "SHOPEE SG", amountCents: -3290n, ccy: "SGD", flow: "spend", category: null, category_source: null, origin: "csv", provisional: false, duplicate_of: null, superseded: false, note: "" },
  { id: "1002", version: 1, account: "dbs-savings", day: "2026-12-27", merchant: "Grab ride", description: "Grab ride", amountCents: -1460n, ccy: "SGD", flow: "spend", category: "Transport", category_source: { by: "rule", pattern: "GRAB" }, origin: "csv", provisional: false, duplicate_of: null, superseded: false, note: "" },
  { id: "1003", version: 1, account: "dbs-savings", day: "2026-12-27", merchant: "Ya Kun Kaya Toast", description: "Ya Kun Kaya Toast", amountCents: -840n, ccy: "SGD", flow: "spend", category: "Dining", category_source: { by: "rule", pattern: "YA KUN" }, origin: "csv", provisional: false, duplicate_of: null, superseded: false, note: "" },
];

// Script 7: a15-success (clean CSV import)
{
  const cleanSha = sha256Hex(CLEAN_CSV);
  const cleanPreviewDigest = "7d8017c6c92a667aba1109f984efddffd547416c842851ee57d09d8a31f2ec7a";
  const pAfter = buildPersonalResponse({ month: "2026-12", rows: [...LEDGER_BASE, ...NEW_CSV_ROWS], decThrough: "2026-12-28" });
  assert.equal(pAfter.summary.spent, "2122.15");
  assert.equal(pAfter.summary.income, "7200.00");
  assert.equal(pAfter.summary.after_spending, "5077.85");
  assert.equal(pAfter.review.total_all_months, 7);

  const previewBody = {
    file_name: "dbs-savings-dec-clean.csv",
    account: "dbs-savings",
    sha256: cleanSha,
    parser: "dbs-v1",
    preview: cleanPreviewDigest,
    rows: 8,
    new: 3,
    duplicate: 5,
    rejected: 0,
    period: { from: "2026-12-24", to: "2026-12-28" },
    period_certified: true,
    warning: null,
    coverage_after: [{ month: "2026-12", through: "2026-12-28" }],
    rows_from: "2026-12-24",
    rows_to: "2026-12-28",
    items: [
      { line: 2, result: "duplicate", day: "2026-12-26", merchant: "NTUC FairPrice", amount: "-64.85", flow: "spend", category: "Groceries", rule: { id: "1", pattern: "NTUC" }, manual_match: null, reason: null },
      { line: 3, result: "duplicate", day: "2026-12-26", merchant: "PAYNOW 8841 LIM", amount: "-128.00", flow: "spend", category: null, rule: null, manual_match: null, reason: null },
      { line: 4, result: "duplicate", day: "2026-12-25", merchant: "Grab ride", amount: "-18.40", flow: "spend", category: "Transport", rule: { id: "9", pattern: "GRAB" }, manual_match: null, reason: null },
      { line: 5, result: "duplicate", day: "2026-12-25", merchant: "Burnt Ends", amount: "-186.20", flow: "spend", category: "Dining", rule: { id: "8", pattern: "BURNT ENDS" }, manual_match: null, reason: null },
      { line: 6, result: "duplicate", day: "2026-12-24", merchant: "SQ *KIOSK 0291", amount: "-19.90", flow: "spend", category: null, rule: null, manual_match: null, reason: null },
      { line: 7, result: "new", day: "2026-12-28", merchant: "SHOPEE SG", amount: "-32.90", flow: "spend", category: null, rule: null, manual_match: null, reason: null },
      { line: 8, result: "new", day: "2026-12-27", merchant: "Grab ride", amount: "-14.60", flow: "spend", category: "Transport", rule: { id: "9", pattern: "GRAB" }, manual_match: null, reason: null },
      { line: 9, result: "new", day: "2026-12-27", merchant: "Ya Kun Kaya Toast", amount: "-8.40", flow: "spend", category: "Dining", rule: { id: "4", pattern: "YA KUN" }, manual_match: null, reason: null },
    ],
  };

  record({ overlay: "base", method: "GET", path: "/api/v1/insights/spending/personal", query: "month=2026-12", step: "a15-success/001", body: P_BASE });
  record({ overlay: "base", method: "POST", path: "/api/v1/insights/ledger/imports/preview", query: "account=dbs-savings&name=dbs-savings-dec-clean.csv&period_from=2026-12-24&period_to=2026-12-28", step: "a15-success/002", status: 200, request: { content_type: "text/csv", body: null, body_file: "requests/dbs-savings-dec-clean.csv" }, body: previewBody });
  record({ overlay: "base", method: "POST", path: "/api/v1/insights/ledger/imports", query: `account=dbs-savings&name=dbs-savings-dec-clean.csv&period_from=2026-12-24&period_to=2026-12-28&preview=${cleanPreviewDigest}&sha256=${cleanSha}`, step: "a15-success/003", status: 201, request: { content_type: "text/csv", body: null, body_file: "requests/dbs-savings-dec-clean.csv" }, body: { batch_id: 4, rows_new: 3, rows_duplicate: 5, rows_rejected: 0, period_certified: true, warning: null, coverage: pAfter.coverage, review_total: 7 } });
  record({ overlay: "base", method: "GET", path: "/api/v1/insights/spending/personal", query: "month=2026-12", step: "a15-success/004", body: pAfter });
  recordState("a15", { rows: [...LEDGER_BASE, ...NEW_CSV_ROWS], personal: { decThrough: "2026-12-28" }, sourcePatch: bankThrough("2026-12-28") });
}

// Script 8: a17-success (manual balance CPF 52000.00)
{
  const wAfter = buildWealthResponse({ range: "12m", ccy: "SGD", scope: "all", holdings: CLEAR_HOLDINGS });
  assert.equal(wAfter.total, "299179.55");
  const cpfHolding = wAfter.accounts.flatMap((a) => a.holdings).find((h) => h.id === "cpf");
  assert.equal(cpfHolding.overdue, null);

  record({ overlay: "base", method: "GET", path: "/api/v1/insights/wealth", query: "ccy=SGD&range=12m&scope=all", step: "a17-success/001", body: W_BASE });
  record({ overlay: "base", method: "POST", path: "/api/v1/insights/wealth/balances", step: "a17-success/002", status: 200, request: { content_type: "application/json", body: { holding_id: "cpf", amount: "52000.00", day: "2026-12-28" }, body_file: null }, body: { holding: cpfHolding } });
  record({ overlay: "base", method: "GET", path: "/api/v1/insights/wealth", query: "ccy=SGD&range=12m&scope=all", step: "a17-success/003", body: wAfter });
  recordState("a17", { wealth: { holdings: CLEAR_HOLDINGS }, sourcePatch: cpfUpdated("2026-12-28"), issues: [] });
}

// Script 9: a18-success (overlay partial-qqq, manual price QQQ 677.26 on 2026-12-28)
{
  const manualPrices = new Map([["QQQ:USD:2026-12-28", 67726n]]);
  const wAfter = buildWealthResponse({ range: "12m", ccy: "SGD", scope: "all", qqqMap: QQQ_CUT, manualPrices });
  assert.equal(wAfter.total, "298179.55");
  assert.equal(wAfter.partial, false);
  const qqqHolding = wAfter.accounts.flatMap((a) => a.holdings).find((h) => h.id === "qqq");
  assert.equal(qqqHolding.price_source, "manual");

  record({ overlay: "partial-qqq", method: "GET", path: "/api/v1/insights/wealth", query: "ccy=SGD&range=12m&scope=all", step: "a18-success/001", body: W_PARTIAL });
  record({ overlay: "partial-qqq", method: "POST", path: "/api/v1/insights/wealth/prices", step: "a18-success/002", status: 200, request: { content_type: "application/json", body: { holding_id: "qqq", price: "677.26", day: "2026-12-28" }, body_file: null }, body: { holding: qqqHolding } });
  record({ overlay: "partial-qqq", method: "GET", path: "/api/v1/insights/wealth", query: "ccy=SGD&range=12m&scope=all", step: "a18-success/003", body: wAfter });
  recordState("a18", { overlay: "partial-qqq", wealth: { qqqMap: QQQ_CUT, manualPrices } });
}

// ---- 9. Browser-only error, conflict & dirty-import scripts (distinct slugs) ----
{
  // Conflict on PATCH
  record({
    overlay: "base", method: "PATCH", path: "/api/v1/insights/ledger/transactions/108", step: "browser-conflict/001", status: 409,
    request: { content_type: "application/json", body: { expected_version: 1, note: "Draft note" }, body_file: null },
    body: { error: "Transaction was modified elsewhere", code: "conflict" },
  });
  // Invalid transition on bank debit row
  record({
    overlay: "base", method: "PATCH", path: "/api/v1/insights/ledger/transactions/108", step: "browser-invalid-transition/001", status: 422,
    request: { content_type: "application/json", body: { expected_version: 1, flow: "income" }, body_file: null },
    body: { error: "A debit bank row cannot be changed to income.", code: "invalid_transition" },
  });
  // Rule exists (category conflict)
  record({
    overlay: "base", method: "POST", path: "/api/v1/insights/ledger/transactions/93/category", step: "browser-rule-exists-cat/001", status: 409,
    request: { content_type: "application/json", body: { category: "Shopping", rule: true, expected_version: 1, preview: "b6007eb82d0cacd878b74ecd76f3ff6ddeadbe40467c2ec7d1e78f2e63b04d24" }, body_file: null },
    body: { error: "A contains rule for this pattern already exists.", code: "rule_exists", category: "Transport", flow: null },
  });
  // Rule exists (flow conflict)
  record({
    overlay: "base", method: "POST", path: "/api/v1/insights/ledger/transactions/93/category", step: "browser-rule-exists-flow/001", status: 409,
    request: { content_type: "application/json", body: { category: "Dining", rule: true, expected_version: 1, preview: "b6007eb82d0cacd878b74ecd76f3ff6ddeadbe40467c2ec7d1e78f2e63b04d24" }, body_file: null },
    body: { error: "A contains flow rule for this pattern already exists.", code: "rule_exists", category: null, flow: "transfer" },
  });
  // Preview changed
  record({
    overlay: "base", method: "POST", path: "/api/v1/insights/ledger/transactions/93/category", step: "browser-preview-changed/001", status: 409,
    request: { content_type: "application/json", body: { category: "Dining", rule: true, expected_version: 1, preview: "b6007eb82d0cacd878b74ecd76f3ff6ddeadbe40467c2ec7d1e78f2e63b04d24" }, body_file: null },
    body: { error: "Matching transactions changed since preview.", code: "preview_changed" },
  });
  // Dirty CSV import with rejected row
  const dirtySha = sha256Hex(DIRTY_CSV);
  const dirtyPrev = sha256Hex(`dirty:${dirtySha}`);
  record({
    overlay: "base", method: "POST", path: "/api/v1/insights/ledger/imports/preview",
    query: "account=dbs-savings&name=dbs-savings-dec.csv&period_from=2026-12-24&period_to=2026-12-28",
    step: "browser-dirty-import/001", status: 200,
    request: { content_type: "text/csv", body: null, body_file: "requests/dbs-savings-dec.csv" },
    body: {
      file_name: "dbs-savings-dec.csv", account: "dbs-savings", sha256: dirtySha, parser: "dbs-v1", preview: dirtyPrev,
      rows: 9, new: 3, duplicate: 5, rejected: 1, period: { from: "2026-12-24", to: "2026-12-28" },
      period_certified: false, warning: "rejected_rows",
      coverage_after: [{ month: "2026-12", through: "2026-12-26" }],
      rows_from: "2026-12-24", rows_to: "2026-12-28",
      items: [
        { line: 7, result: "new", day: "2026-12-28", merchant: "SHOPEE SG", amount: "-32.90", flow: "spend", category: null, rule: null, manual_match: null, reason: null },
        { line: 8, result: "new", day: "2026-12-27", merchant: "Grab ride", amount: "-14.60", flow: "spend", category: "Transport", rule: { id: "9", pattern: "GRAB" }, manual_match: null, reason: null },
        { line: 9, result: "new", day: "2026-12-27", merchant: "Ya Kun Kaya Toast", amount: "-8.40", flow: "spend", category: "Dining", rule: { id: "4", pattern: "YA KUN" }, manual_match: null, reason: null },
        { line: 10, result: "rejected", day: null, merchant: null, amount: null, flow: null, category: null, rule: null, manual_match: null, reason: "missing date" },
      ],
    },
  });
  record({
    overlay: "base", method: "POST", path: "/api/v1/insights/ledger/imports",
    query: `account=dbs-savings&name=dbs-savings-dec.csv&period_from=2026-12-24&period_to=2026-12-28&preview=${dirtyPrev}&sha256=${dirtySha}`,
    step: "browser-dirty-import/002", status: 201,
    request: { content_type: "text/csv", body: null, body_file: "requests/dbs-savings-dec.csv" },
    body: {
      batch_id: 4, rows_new: 3, rows_duplicate: 5, rows_rejected: 1,
      period_certified: false, warning: "rejected_rows", coverage: P_BASE.coverage, review_total: 7,
    },
  });
  // §8.5: the rejected row certifies nothing. Rows are stored, coverage stays 1–26 Dec, income stays unverified.
  const dirtyAfter = buildPersonalResponse({ month: "2026-12", rows: [...LEDGER_BASE, ...NEW_CSV_ROWS] });
  assert.equal(dirtyAfter.summary.spent, "2122.15");
  assert.equal(dirtyAfter.summary.later, "55.90");
  assert.equal(dirtyAfter.summary.income, null);
  assert.equal(dirtyAfter.summary.after_spending, null);
  assert.equal(dirtyAfter.summary.income_recorded, "7200.00");
  assert.equal(dirtyAfter.coverage.through, "2026-12-26");
  assert.deepEqual([dirtyAfter.summary.compared.current, dirtyAfter.summary.compared.previous], ["2066.25", "1328.40"]);
  record({ overlay: "base", method: "GET", path: "/api/v1/insights/spending/personal", query: "month=2026-12", step: "browser-dirty-import/003", body: dirtyAfter });
  recordState("dirty", { rows: [...LEDGER_BASE, ...NEW_CSV_ROWS] });

  // §8.9: the same two files into an empty ledger (overlay no-csv).
  const FILE_ROWS = [
    ["2026-12-26", "NTUC FairPrice", 6485n], ["2026-12-26", "PAYNOW 8841 LIM", 12800n], ["2026-12-25", "Grab ride", 1840n],
    ["2026-12-25", "Burnt Ends", 18620n], ["2026-12-24", "SQ *KIOSK 0291", 1990n], ["2026-12-28", "SHOPEE SG", 3290n],
    ["2026-12-27", "Grab ride", 1460n], ["2026-12-27", "Ya Kun Kaya Toast", 840n],
  ].map(([day, merchant, cents], k) => {
    const rule = matchRule(merchant);
    return {
      id: String(k + 1), version: 1, account: "dbs-savings", day, merchant, description: merchant, amountCents: -cents,
      ccy: "SGD", flow: "spend", category: rule?.category ?? null,
      category_source: rule ? { by: "rule", pattern: rule.pattern } : null, rule_id: rule?.id ?? null,
      origin: "csv", provisional: false, duplicate_of: null, superseded: false, note: "",
    };
  });
  for (const [slug, name, csv, file, rejected] of [
    ["browser-empty-clean", "dbs-savings-dec-clean.csv", CLEAN_CSV, "requests/dbs-savings-dec-clean.csv", 0],
    ["browser-empty-dirty", "dbs-savings-dec.csv", DIRTY_CSV, "requests/dbs-savings-dec.csv", 1],
  ]) {
    const certified = rejected === 0;
    const sha256 = sha256Hex(csv);
    const preview = sha256Hex(`${slug}:${sha256}`);
    const query = `account=dbs-savings&name=${name}&period_from=2026-12-24&period_to=2026-12-28`;
    const coverage = {
      ranges: certified ? [{ from: "2026-12-24", to: "2026-12-28" }] : [],
      through: null,
      last_row: "2026-12-28",
      accounts: [{ account: "dbs-savings", through: null, rows_only: !certified }],
    };
    // A certified late period leaves the month without a prefix, but the source is still covered through its last day (§2.2).
    const ledgerPatch = bankPartial(certified ? "2026-12-28" : null);
    const after = buildPersonalResponse({
      month: "2026-12", sourcePatch: ledgerPatch, rows: FILE_ROWS, months: ["2026-12"], state: "partial", canCompare: false, emptyLedger: true, coverage,
    });
    assert.equal(after.transactions.length, 8);
    assert.equal(after.summary.spent, "473.25");
    assert.equal(after.summary.compared, null);
    assert.equal(after.summary.income, null);
    record({
      overlay: "no-csv", method: "POST", path: "/api/v1/insights/ledger/imports/preview", query, step: `${slug}/001`, status: 200,
      request: { content_type: "text/csv", body: null, body_file: file },
      body: {
        file_name: name, account: "dbs-savings", sha256, parser: "dbs-v1", preview,
        rows: 8 + rejected, new: 8, duplicate: 0, rejected, period: { from: "2026-12-24", to: "2026-12-28" },
        period_certified: certified, warning: certified ? null : "rejected_rows",
        coverage_after: [{ month: "2026-12", through: null }], rows_from: "2026-12-24", rows_to: "2026-12-28",
        items: [
          ...FILE_ROWS.map((r, k) => ({
            line: k + 2, result: "new", day: r.day, merchant: r.merchant, amount: centsToStr(r.amountCents), flow: "spend",
            category: r.category, rule: r.rule_id ? { id: r.rule_id, pattern: r.category_source.pattern } : null,
            manual_match: null, reason: null,
          })),
          ...(certified ? [] : [{ line: 10, result: "rejected", day: null, merchant: null, amount: null, flow: null, category: null, rule: null, manual_match: null, reason: "missing date" }]),
        ],
      },
    });
    record({
      overlay: "no-csv", method: "POST", path: "/api/v1/insights/ledger/imports", query: `${query}&preview=${preview}&sha256=${sha256}`, step: `${slug}/002`, status: 201,
      request: { content_type: "text/csv", body: null, body_file: file },
      body: {
        batch_id: 1, rows_new: 8, rows_duplicate: 0, rows_rejected: rejected, period_certified: certified,
        warning: certified ? null : "rejected_rows", coverage, review_total: 3,
      },
    });
    record({ overlay: "no-csv", method: "GET", path: "/api/v1/insights/spending/personal", query: "month=2026-12", step: `${slug}/003`, body: after });
    recordState(slug.replace("browser-", ""), {
      overlay: "no-csv",
      rows: FILE_ROWS,
      personal: { months: ["2026-12"], state: "partial", canCompare: false, emptyLedger: true, coverage },
      sourcePatch: ledgerPatch,
      issues: PARTIAL_BANK_ISSUES,
    });
  }

  // Unsupported CSV layout
  record({
    overlay: "base", method: "POST", path: "/api/v1/insights/ledger/imports/preview",
    query: "account=dbs-savings&name=unsupported-format.csv",
    step: "browser-unsupported-csv/001", status: 422,
    request: { content_type: "text/csv", body: null, body_file: "requests/unsupported-format.csv" },
    body: {
      error: "CSV header layout not recognised.",
      code: "unknown_layout",
      columns_found: ["Posting Dt", "Narrative", "Amt", "Bal"],
      columns_required: ["Transaction Date", "Reference", "Debit Amount", "Credit Amount"],
    },
  });
}

// ---- 10. Browser-only writes: each response holds the changed rows, each state continues from the one before ----
{
  const LEDGER_PATH = "/api/v1/insights/ledger";
  const json = (body) => ({ content_type: "application/json", body, body_file: null });
  const row = (rows, id) => toWireTx(rows.find((r) => r.id === id));
  const spentOf = (rows, name) => buildPersonalResponse({ rows }).categories.find((c) => c.name === name)?.spent;
  const reviewOf = (rows) => buildPersonalResponse({ rows }).review.total_all_months;

  // The category alone after rule_exists (row 93), then "Keep both" on the ledger that this left behind.
  const noRule = LEDGER_BASE.map((r) => (r.id === "93" ? { ...r, version: 2, category: "Dining", category_source: { by: "manual" } } : r));
  assert.deepEqual([spentOf(noRule, "Dining"), spentOf(noRule, "Uncategorised"), reviewOf(noRule)], ["369.60", "259.20", 5]);
  record({ overlay: "base", method: "POST", path: `${LEDGER_PATH}/transactions/93/category`, step: "browser-no-rule/001", request: json({ category: "Dining", rule: false, expected_version: 1 }), body: { tx: row(noRule, "93"), rule_applied_to: 0, review_total: 5 } });
  recordState("no-rule", { rows: noRule });

  // `both` clears duplicate_of on the manual row; the bank row itself does not change (§2.3).
  const keptBoth = noRule.map((r) => (r.id === "116" ? { ...r, version: 2, duplicate_of: null } : r));
  assert.equal(buildPersonalResponse({ rows: keptBoth }).summary.spent, "2252.45");
  assert.deepEqual([spentOf(keptBoth, "Dining"), reviewOf(keptBoth)], ["555.80", 4]);
  record({ overlay: "base", method: "POST", path: `${LEDGER_PATH}/transactions/116/duplicate`, step: "browser-keep-both/001", request: json({ resolution: "both", expected_version: 1, original_expected_version: 1 }), body: { kept: [row(keptBoth, "116"), row(keptBoth, "117")], review_total: 4 } });
  recordState("keep-both", { rows: keptBoth });

  // Row 108 is categorised elsewhere, then gets a note here.
  const elsewhere = LEDGER_BASE.map((r) => (r.id === "108" ? { ...r, version: 2, category: "Dining", category_source: { by: "manual" } } : r));
  recordState("elsewhere", { rows: elsewhere });
  const noted = elsewhere.map((r) => (r.id === "108" ? { ...r, version: 3, note: "Gift" } : r));
  assert.deepEqual([spentOf(noted, "Dining"), reviewOf(noted)], ["420.60", 5]);
  record({ overlay: "base", method: "PATCH", path: `${LEDGER_PATH}/transactions/108`, step: "browser-noted/001", request: json({ expected_version: 2, note: "Gift" }), body: { tx: row(noted, "108"), possible_duplicate: false, review_total: 5 } });
  recordState("noted", { rows: noted });

  // A dismissed suggestion, and its undo, which is base again.
  const dismissed = { subDecision: { key: "SIMPLY FITNESS", decision: "dismissed" } };
  const subscription = (n, decision, opts) =>
    record({ overlay: "base", method: "PUT", path: `${LEDGER_PATH}/subscriptions/SIMPLY%20FITNESS`, query: "month=2026-12", step: `browser-dismiss/00${n}`, request: json({ decision }), body: { subscriptions: buildPersonalResponse(opts).subscriptions, review_total: 6 } });
  subscription(1, "dismissed", dismissed);
  recordState("dismissed", { personal: dismissed });
  subscription(2, "undo", {});
  recordState("undone", {});

  // A SHOPEE rule added between preview and confirm.
  const cleanSha = sha256Hex(CLEAN_CSV);
  const driftRows = [
    ...LEDGER_BASE,
    ...NEW_CSV_ROWS.map((r) => (r.merchant === "SHOPEE SG" ? { ...r, category: "Shopping", category_source: { by: "rule", pattern: "SHOPEE" } } : r)),
  ];
  const query = "account=dbs-savings&name=dbs-savings-dec-clean.csv&period_from=2026-12-24&period_to=2026-12-28";
  const before = JSON.parse(fs.readFileSync(path.join(BODIES_DIR, entryFileName({ overlay: "base", role: "owner", method: "POST", path: `${LEDGER_PATH}/imports/preview`, query: canonicalQuery(`${LEDGER_PATH}/imports/preview`, query, { materialiseDefaults: false }), step: "a15-success/002" })), "utf8"));
  const preview = sha256Hex(`drift:${cleanSha}`);
  const csv = { content_type: "text/csv", body: null, body_file: "requests/dbs-savings-dec-clean.csv" };
  const drifted = { personal: { decThrough: "2026-12-28" }, rows: driftRows };
  const driftAfter = buildPersonalResponse({ rows: driftRows, ...drifted.personal });
  assert.deepEqual([driftAfter.review.total_all_months, spentOf(driftRows, "Shopping"), driftAfter.summary.after_spending], [6, "202.00", "5077.85"]);
  record({ overlay: "base", method: "POST", path: `${LEDGER_PATH}/imports/preview`, query, step: "browser-drift/001", request: csv, body: { ...before, preview, items: before.items.map((i) => (i.merchant === "SHOPEE SG" ? { ...i, category: "Shopping", rule: { id: "29", pattern: "SHOPEE" } } : i)) } });
  record({ overlay: "base", method: "POST", path: `${LEDGER_PATH}/imports`, query: `${query}&preview=${preview}&sha256=${cleanSha}`, step: "browser-drift/002", status: 201, request: csv, body: { batch_id: 4, rows_new: 3, rows_duplicate: 5, rows_rejected: 0, period_certified: true, warning: null, coverage: driftAfter.coverage, review_total: 6 } });
  recordState("drift", { ...drifted, sourcePatch: bankThrough("2026-12-28") });

  // A purchase of the month before: November changes, and so do December's comparison and the review badge.
  const novRow = {
    id: "1001", version: 1, account: "dbs-savings", day: "2026-11-15", merchant: "Toast Box", description: "Toast Box", amountCents: -640n,
    ccy: "SGD", flow: "spend", category: null, category_source: null, origin: "manual", provisional: true, duplicate_of: null, superseded: false, note: "",
  };
  const backdated = [...LEDGER_BASE, novRow];
  assert.deepEqual([buildPersonalResponse({ rows: backdated }).summary.compared.previous, reviewOf(backdated)], ["1334.80", 7]);
  record({ overlay: "base", method: "POST", path: `${LEDGER_PATH}/transactions`, step: "browser-backdated/001", status: 201, request: json({ client_id: "00000000-0000-4000-8000-000000000029", merchant: "Toast Box", amount: "6.40", day: "2026-11-15", flow: "spend", category: null, note: "", account: "dbs-savings" }), body: { tx: toWireTx(novRow), possible_duplicate: false, review_total: 7 } });
  recordState("backdated", { rows: backdated, months: ["2026-12", "2026-11"] });

  // Manual balances. Home equity first; CPF then continues from it. CPF alone, entered for 30 November.
  const balance = (list, id, day, cents) => list.map((h) => (h.id === id ? { ...h, balances: [...h.balances, [day, cents]] } : h));
  const holdingOf = (holdings, id) => buildWealthResponse({ range: "12m", holdings }).accounts.flatMap((a) => a.holdings).find((h) => h.id === id);
  const equityRow = (list) => { list.find((s) => s.id === "manual:prop").covered_through = "2026-12-28"; };
  const equity = balance(HOLDINGS_BASE, "prop", "2026-12-28", 12100000n);
  const both = balance(equity, "cpf", "2026-12-28", 5200000n);
  const cpfNov = balance(HOLDINGS_BASE, "cpf", "2026-11-30", 5150000n);
  const write = (step, body, holdings) =>
    record({ overlay: "base", method: "POST", path: "/api/v1/insights/wealth/balances", step, request: json(body), body: { holding: holdingOf(holdings, body.holding_id) } });
  assert.deepEqual([equity, both, cpfNov].map((holdings) => buildWealthResponse({ range: "12m", holdings }).total), ["299179.55", "300179.55", "298679.55"]);
  write("browser-equity/001", { holding_id: "prop", amount: "121000.00", day: "2026-12-28" }, equity);
  recordState("equity", { wealth: { holdings: equity }, sourcePatch: equityRow });
  write("browser-equity/002", { holding_id: "cpf", amount: "52000.00", day: "2026-12-28" }, both);
  recordState("equity-cpf", { wealth: { holdings: both }, sourcePatch: (list) => { equityRow(list); cpfUpdated("2026-12-28")(list); }, issues: [] });
  write("browser-cpf-nov/001", { holding_id: "cpf", amount: "51500.00", day: "2026-11-30" }, cpfNov);
  recordState("cpf-nov", { rows: backdated, wealth: { holdings: cpfNov }, sourcePatch: cpfUpdated("2026-11-30"), issues: [] });
}

// Pace, checked against pinned daily figures rather than against the trend it was built from (§2.3).
{
  const paceOf = (workOpts) => buildTodayResponse({ workOpts }).pace.work.current.cumulative;
  for (const [name, workOpts, lastKnownDay, lastKnown] of [
    ["base", {}, 28, "488.29"],
    ["gap-day", { gapAnthropic10Dec: true }, 9, "229.09"],
    ["stale-aws", { staleAws: true }, 25, "467.19"],
    ["error-openai", { errorOpenai: true }, 27, "482.10"],
  ]) {
    const cumulative = paceOf(workOpts);
    assert.equal(cumulative.length, 31, `${name}: pace has 31 entries`);
    assert.equal(cumulative[lastKnownDay - 1], lastKnown, `${name}: pace through ${lastKnownDay} Dec`);
    assert.ok(cumulative.slice(0, lastKnownDay).every((v) => v !== null), `${name}: known days have values`);
    assert.ok(cumulative.slice(lastKnownDay).every((v) => v === null), `${name}: pace must be null from the first unknown day`);
  }
}

// Assert extra contract-specific overlay properties
{
  const pr7 = buildActivityResponse({ range: "7d", prEarlier: true });
  assert.ok(pr7.pull_requests.merged_opened_earlier >= 1, "pr-earlier 7d must have merged_opened_earlier >= 1");
  const roa = buildPersonalResponse({
    month: "2026-12",
    rows: ROWS_ONLY_LEDGER,
    canCompare: false,
    state: "partial",
    coverage: {
      ranges: [],
      through: null,
      last_row: "2026-12-26",
      accounts: [
        { account: "dbs-savings", through: "2026-12-26", rows_only: false },
        { account: "ocbc-card", through: null, rows_only: true },
      ],
    },
  });
  // §8.9: base plus exactly three bank rows. 2,066.25 + 42.50 + 16.20 + 12.60.
  assert.equal(P_BASE.transactions.length, 42, "base December has 42 rows (§8.5)");
  assert.equal(roa.transactions.length, 45, "rows-only-alias must be base plus three rows");
  assert.equal(roa.transactions.filter((t) => t.account === "ocbc-card").length, 3);
  assert.equal(roa.summary.spent, "2137.55");
  assert.equal(roa.summary.percent, 63);
  assert.equal(roa.summary.income, null, "an unverified account keeps income unverified");
  assert.equal(roa.summary.compared, null, "rows-only-alias must disable month comparison");
}

// The join of §8.1: where the gateway's own HTTP tests record the answer to the same request, that answer replaces the
// one made here. The other entries (writes, errors, browser-only states) stay.
const GOLDEN_DIR = path.join(DIR, "../../../../crates/penatia-app-http/tests/golden/insights");
let joined = 0;
{
  const key = (e) => JSON.stringify([e.overlay, e.role, e.method, e.path, e.query, e.step]);
  const mine = new Map(entries.map((e) => [key(e), e]));
  for (const golden of JSON.parse(fs.readFileSync(path.join(GOLDEN_DIR, "manifest.json"), "utf8")).entries) {
    const entry = mine.get(key(golden));
    if (!entry) {
      assert.equal(golden.step, "", `the shared script step ${golden.step} has no entry here`);
      continue;
    }
    assert.deepEqual([golden.method, golden.status, entry.status, entry.file], ["GET", 200, 200, golden.file], key(golden));
    const body = JSON.parse(fs.readFileSync(path.join(GOLDEN_DIR, "bodies", golden.file), "utf8"));
    fs.writeFileSync(path.join(BODIES_DIR, entry.file), `${JSON.stringify(body, null, 2)}\n`, "utf8");
    joined += 1;
  }
}

// Sort manifest entries strictly by overlay, role, path, query, method, step (§8.1)
entries.sort((a, b) =>
  a.overlay.localeCompare(b.overlay) ||
  a.role.localeCompare(b.role) ||
  a.path.localeCompare(b.path) ||
  a.query.localeCompare(b.query) ||
  a.method.localeCompare(b.method) ||
  a.step.localeCompare(b.step),
);

fs.writeFileSync(
  path.join(DIR, "manifest.json"),
  `${JSON.stringify({ version: 1, entries }, null, 2)}\n`,
  "utf8",
);

console.log(`Generated ${entries.length} Insights fixture entries into ${DIR}, ${joined} of them recorded by the gateway`);
