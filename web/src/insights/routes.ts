// Hash routes for the private Insights module (CONTRACT.md §5.1)
// and canonical GitHub event link validation (CONTRACT.md §3.3).

import { isValidDay, isValidMonth } from "./dates.ts";
import type { Day, Month } from "./types.ts";

export const INSIGHTS_BASE = "#/insights";
export const SPENDING_SEGMENT_KEY = "penatia.insights.spending.segment";

export type ActivityRange = "7d" | "mtd" | "30d" | "90d";
export type WorkRange = "mtd" | "7d" | "30d" | "90d";
export type WealthRange = "7d" | "30d" | "90d" | "12m";
export type WealthCcy = "SGD" | "USD";
export type WealthScope = "all" | "liquid";
export type SpendingSegment = "work" | "personal";

export type InsightsRoute =
  | { view: "today" }
  | {
      view: "activity";
      range: ActivityRange;
      repo: string;
      day: Day | null;
      focus: "events" | null;
    }
  | {
      view: "work";
      range: WorkRange;
      provider: string;
      fixed: boolean;
    }
  | {
      view: "personal";
      month: Month | null;
      category: string;
      all: boolean;
      focus: "review" | null;
    }
  | {
      view: "wealth";
      range: WealthRange;
      ccy: WealthCcy;
      scope: WealthScope;
      holding: string;
    };

export interface ParsedInsightsRoute {
  route: InsightsRoute;
  normalizedHash: string;
  changed: boolean;
}

const ACTIVITY_RANGES: readonly ActivityRange[] = ["7d", "mtd", "30d", "90d"];
const WORK_RANGES: readonly WorkRange[] = ["mtd", "7d", "30d", "90d"];
const WEALTH_RANGES: readonly WealthRange[] = ["7d", "30d", "90d", "12m"];
const CONTROL_RE = /[\u0000-\u001f\u007f]/;

function cleanParam(value: string | null, maxLen = 120): string {
  if (!value) return "";
  const trimmed = value.trim();
  if (!trimmed || trimmed.length > maxLen || CONTROL_RE.test(trimmed)) return "";
  return trimmed;
}

export function claimsInsightsHash(hash: string): boolean {
  const path = (hash.split("?")[0] ?? "").replace(/\/+$/, "");
  return path === INSIGHTS_BASE || path.startsWith(`${INSIGHTS_BASE}/`);
}

export function readSpendingSegment(storage?: Pick<Storage, "getItem"> | null): SpendingSegment {
  try {
    const store = storage === undefined ? globalThis.sessionStorage : storage;
    const raw = store?.getItem(SPENDING_SEGMENT_KEY);
    return raw === "personal" ? "personal" : "work";
  } catch {
    return "work";
  }
}

export function writeSpendingSegment(segment: SpendingSegment, storage?: Pick<Storage, "setItem"> | null): void {
  try {
    const store = storage === undefined ? globalThis.sessionStorage : storage;
    store?.setItem(SPENDING_SEGMENT_KEY, segment);
  } catch {
    // Session storage unavailable in restricted contexts.
  }
}

export function serializeInsightsRoute(route: InsightsRoute): string {
  const q = new URLSearchParams();
  switch (route.view) {
    case "today":
      return INSIGHTS_BASE;
    case "activity": {
      q.set("range", route.range);
      if (route.repo) q.set("repo", route.repo);
      if (route.day) {
        q.set("day", route.day);
        if (route.focus === "events") q.set("focus", "events");
      }
      return `${INSIGHTS_BASE}/activity?${q.toString()}`;
    }
    case "work": {
      q.set("range", route.range);
      if (route.provider) q.set("provider", route.provider);
      if (!route.fixed) q.set("fixed", "0");
      return `${INSIGHTS_BASE}/spending/work?${q.toString()}`;
    }
    case "personal": {
      if (route.month) q.set("month", route.month);
      if (route.category) q.set("category", route.category);
      if (route.all) q.set("all", "1");
      if (route.focus === "review") q.set("focus", "review");
      const qs = q.toString();
      return qs ? `${INSIGHTS_BASE}/spending/personal?${qs}` : `${INSIGHTS_BASE}/spending/personal`;
    }
    case "wealth": {
      q.set("range", route.range);
      q.set("ccy", route.ccy);
      if (route.scope === "liquid") q.set("scope", "liquid");
      if (route.holding) q.set("holding", route.holding);
      return `${INSIGHTS_BASE}/wealth?${q.toString()}`;
    }
  }
}

export function parseInsightsRoute(
  hash: string,
  opts: { defaultSegment?: SpendingSegment } = {},
): ParsedInsightsRoute {
  const qIdx = hash.indexOf("?");
  const rawPath = qIdx >= 0 ? hash.slice(0, qIdx) : hash;
  const rawQuery = qIdx >= 0 ? hash.slice(qIdx + 1) : "";
  const path = rawPath.replace(/\/+$/, "");
  const q = new URLSearchParams(rawQuery);

  let route: InsightsRoute;
  if (path === `${INSIGHTS_BASE}/activity`) {
    const rawRange = q.get("range");
    const range: ActivityRange = ACTIVITY_RANGES.includes(rawRange as ActivityRange)
      ? (rawRange as ActivityRange)
      : "30d";
    const repo = cleanParam(q.get("repo"), 120);
    const rawDay = q.get("day");
    const day = rawDay && isValidDay(rawDay) ? rawDay : null;
    const focus = day && q.get("focus") === "events" ? "events" : null;
    route = { view: "activity", range, repo, day, focus };
  } else if (path === `${INSIGHTS_BASE}/spending`) {
    const seg = opts.defaultSegment ?? "work";
    route =
      seg === "personal"
        ? { view: "personal", month: null, category: "", all: false, focus: null }
        : { view: "work", range: "mtd", provider: "", fixed: true };
  } else if (path === `${INSIGHTS_BASE}/spending/work`) {
    const rawRange = q.get("range");
    const range: WorkRange = WORK_RANGES.includes(rawRange as WorkRange) ? (rawRange as WorkRange) : "mtd";
    const provider = cleanParam(q.get("provider"), 64);
    const fixed = q.get("fixed") !== "0";
    route = { view: "work", range, provider, fixed };
  } else if (path === `${INSIGHTS_BASE}/spending/personal`) {
    const rawMonth = q.get("month");
    const month = rawMonth && isValidMonth(rawMonth) ? rawMonth : null;
    const category = cleanParam(q.get("category"), 64);
    const all = q.get("all") === "1";
    const focus = q.get("focus") === "review" ? "review" : null;
    route = { view: "personal", month, category, all, focus };
  } else if (path === `${INSIGHTS_BASE}/wealth`) {
    const rawRange = q.get("range");
    const range: WealthRange = WEALTH_RANGES.includes(rawRange as WealthRange) ? (rawRange as WealthRange) : "12m";
    const rawCcy = q.get("ccy");
    const ccy: WealthCcy = rawCcy === "USD" ? "USD" : "SGD";
    const scope: WealthScope = q.get("scope") === "liquid" ? "liquid" : "all";
    const holding = cleanParam(q.get("holding"), 64);
    route = { view: "wealth", range, ccy, scope, holding };
  } else {
    route = { view: "today" };
  }

  const normalizedHash = serializeInsightsRoute(route);
  return { route, normalizedHash, changed: hash !== normalizedHash };
}

/**
 * Canonical GitHub event link validation (CONTRACT.md §3.3 "Event links").
 * Rejects wrong host, path kind, repo, ID, zero, dot segments, userinfo, query and fragment.
 */
const REPO_SEGMENT_RE = /^[A-Za-z0-9_.-]+$/;
const POSITIVE_INT_RE = /^[1-9][0-9]*$/;

export function isValidRepoId(repo: string): boolean {
  const parts = repo.split("/");
  if (parts.length !== 2) return false;
  const [owner, name] = parts;
  if (!owner || !name) return false;
  if (owner === "." || owner === ".." || name === "." || name === "..") return false;
  return REPO_SEGMENT_RE.test(owner) && REPO_SEGMENT_RE.test(name);
}

export function validateEventUrl(
  url: string | null | undefined,
  kind: "pull_request" | "ci_run",
  repo: string,
  idOrNumber: string | number,
): string | null {
  if (!url || typeof url !== "string") return null;
  if (!isValidRepoId(repo)) return null;
  let expected: string;
  if (kind === "pull_request") {
    const numStr = typeof idOrNumber === "number" ? (Number.isInteger(idOrNumber) ? String(idOrNumber) : "") : idOrNumber;
    if (!POSITIVE_INT_RE.test(numStr)) return null;
    expected = `https://github.com/${repo}/pull/${numStr}`;
  } else {
    if (typeof idOrNumber !== "string") return null;
    const match = /^run:([1-9][0-9]*)$/.exec(idOrNumber);
    if (!match) return null;
    expected = `https://github.com/${repo}/actions/runs/${match[1]}`;
  }
  return url === expected ? url : null;
}
