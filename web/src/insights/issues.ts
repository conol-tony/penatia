// Unified issue counting (CONTRACT.md §5.2), status/flag copy builders,
// Attention copy builders and DayState visual mark mapping.

import type { Device } from "../api.ts";
import type { HostHealth } from "../host.ts";
import type { Catalog } from "../locations.ts";
import {
  addDays,
  formatDayRange,
  formatDayShort,
  formatDayTimeInOffset,
  formatOffsetLabel,
  formatTimeInOffset,
} from "./dates.ts";
import { formatMoney, formatPercent } from "./money.ts";
import { deviceHref, LOCATIONS_HREF, placeLinkForDevice } from "./placeLinks.ts";
import { INSIGHTS_BASE } from "./routes.ts";
import type { Attention, DayState, Issue, ReviewSummary, Source, SourcesResponse, TodayResponse } from "./types.ts";

const CAP_TEMP = "0x0402/0x0000";
const CAP_HUMIDITY = "0x0405/0x0000";
const CLIMATE_STALE_MS = 60 * 60_000;

export type IssueLevel = "crit" | "warn";
export type PillWorst = "ok" | "warn" | "crit";

export interface UnifiedIssue {
  key: string;
  level: IssueLevel;
  title: string;
  detail: string;
  href: string;
  origin: "server" | "browser";
}

export interface UnifiedIssueSummary {
  items: UnifiedIssue[];
  count: number;
  worst: PillWorst;
  checking: boolean;
  /** True when the initial /sources load failed and no cached snapshot exists. */
  failed: boolean;
  /** True when a refresh of /sources failed while showing a cached snapshot. */
  staleRefresh: boolean;
}

export interface BrowserIssueInput {
  connected: boolean;
  devices: Device[] | undefined;
  healthOf: (device: Device) => HostHealth | undefined;
  catalog: Catalog | undefined;
  catalogError: unknown;
  now: number;
  offsetMinutes?: number;
}

function allCapabilities(device: Device) {
  return device.endpoints.flatMap((e) => e.capabilities);
}

function latestDeviceReport(device: Device): number {
  return allCapabilities(device)
    .filter((c) => !c.id.startsWith("x.conol.") && !c.id.startsWith("x.host.drive-") && !c.id.startsWith("x.host.gpu-"))
    .reduce((max, c) => Math.max(max, c.reported_at ?? 0), 0);
}

function isHostDevice(device: Device): boolean {
  return allCapabilities(device).some(
    (c) =>
      c.id === "x.host.cpu-percent" ||
      c.id === "x.host.memory-percent" ||
      c.id === "x.host.disk-free" ||
      c.id === "x.host.disk-used" ||
      c.id === "x.host.disk-total" ||
      /^x\.host\.disk-[a-z0-9_-]+-(mount|free|used|total)$/.test(c.id),
  );
}

export function deviceClimateStale(device: Device, now: number): { stale: boolean; lastAt: number | null } {
  const climate = allCapabilities(device).filter((c) => c.id === CAP_TEMP || c.id === CAP_HUMIDITY);
  if (climate.length === 0) return { stale: false, lastAt: null };
  // Evaluate each climate reading individually so a fresh humidity timestamp never masks stale temperature.
  let oldestStaleAt: number | null = null;
  let anyStale = false;
  for (const c of climate) {
    if (c.reported_at === null || c.reported_at <= 0) {
      anyStale = true;
    } else if (now - c.reported_at > CLIMATE_STALE_MS) {
      anyStale = true;
      if (oldestStaleAt === null || c.reported_at < oldestStaleAt) oldestStaleAt = c.reported_at;
    }
  }
  if (!anyStale) {
    const latest = climate.reduce((m, c) => Math.max(m, c.reported_at ?? 0), 0);
    return { stale: false, lastAt: latest || null };
  }
  return { stale: true, lastAt: oldestStaleAt };
}

export function deviceHasNoData(device: Device): boolean {
  if (device.availability !== "available") return false;
  const caps = allCapabilities(device);
  if (caps.length === 0) return false;
  return caps.every((c) => c.reported_at === null);
}

/** Contract §5.2 counts host and climate warnings only; other readings are shown on the device's own page. */
function climateWarnings(device: Device): string[] {
  const alerts = allCapabilities(device)
    .filter((c) => c.id === CAP_TEMP || c.id === CAP_HUMIDITY)
    .filter((c) => typeof c.value === "number" && ((c.min !== null && c.value < c.min) || (c.max !== null && c.value > c.max)))
    .map((c) => `${c.label || c.id} out of range`);
  return [...new Set(alerts)];
}

export function evaluateDeviceIssue(
  device: Device,
  input: Pick<BrowserIssueInput, "healthOf" | "catalog" | "catalogError" | "now" | "offsetMinutes">,
): UnifiedIssue | null {
  const offset = input.offsetMinutes ?? 480;
  const tz = formatOffsetLabel(offset);
  const place = placeLinkForDevice(device.id, input.catalog, input.catalogError);
  const href = deviceHref(device.id);

  if (device.availability === "unavailable") {
    const last = latestDeviceReport(device);
    const when = last > 0 ? `Last report ${formatTimeInOffset(last, offset)} ${tz}` : "No report recorded";
    const placePart = input.catalog && !input.catalogError ? ` · ${place.label}` : "";
    return {
      key: `device:${device.id}`,
      level: "crit",
      title: `${device.name} offline`,
      detail: `${when}${placePart}`,
      href,
      origin: "browser",
    };
  }

  let level: IssueLevel | null = null;
  const reasons: string[] = [];

  if (isHostDevice(device)) {
    const health = input.healthOf(device);
    const bad = (health?.signals ?? []).filter((s) => s.level === "warn" || s.level === "crit");
    for (const s of bad) {
      reasons.push(s.phrase);
      if (s.level === "crit") level = "crit";
      else if (level === null) level = "warn";
    }
  }

  if (deviceHasNoData(device)) {
    reasons.push("Connected, telemetry unavailable");
    if (level === null) level = "warn";
  } else {
    const climate = deviceClimateStale(device, input.now);
    if (climate.stale) {
      reasons.push(
        climate.lastAt
          ? `Climate stale · last reading ${formatTimeInOffset(climate.lastAt, offset)} ${tz}`
          : "Climate readings unavailable",
      );
      if (level === null) level = "warn";
    }
  }

  for (const w of climateWarnings(device)) {
    if (!reasons.includes(w)) reasons.push(w);
    if (level === null) level = "warn";
  }

  if (!level || reasons.length === 0) return null;
  // The warning is about stored readings; nobody knows how the device is now.
  if (device.availability === "unknown") reasons.unshift("Unknown");
  return {
    key: `device:${device.id}`,
    level,
    title: reasons.length === 1 ? `${device.name} · ${reasons[0]}` : device.name,
    detail: reasons.join(" · "),
    href,
    origin: "browser",
  };
}

export function buildBrowserIssues(input: BrowserIssueInput): UnifiedIssue[] {
  const out: UnifiedIssue[] = [];
  if (!input.connected) {
    out.push({
      key: "gateway",
      level: "crit",
      title: "Gateway unreachable",
      detail: "Retrying device connection automatically",
      href: "#/devices",
      origin: "browser",
    });
  }
  if (input.catalogError) {
    out.push({
      key: "locations",
      level: "warn",
      title: "Locations unavailable",
      detail: "Device placement is unknown",
      href: LOCATIONS_HREF,
      origin: "browser",
    });
  }
  if (input.devices && input.connected) {
    for (const device of input.devices) {
      const issue = evaluateDeviceIssue(device, input);
      if (issue) out.push(issue);
    }
  }
  return out;
}

/** Combine server /sources issues with browser issues, deduplicated by key. */
export function combineUnifiedIssues(
  server: SourcesResponse | undefined,
  browserInput: BrowserIssueInput,
  sourcesError?: unknown,
): UnifiedIssueSummary {
  const failed = server === undefined && Boolean(sourcesError);
  const staleRefresh = server !== undefined && Boolean(sourcesError);
  const checking =
    !failed &&
    browserInput.connected &&
    (server === undefined ||
      browserInput.devices === undefined ||
      (browserInput.catalog === undefined && !browserInput.catalogError));

  const byKey = new Map<string, UnifiedIssue>();

  if (server) {
    for (const iss of server.issues) {
      byKey.set(iss.key, {
        key: iss.key,
        level: iss.level,
        title: iss.reason,
        detail: "",
        href: INSIGHTS_BASE,
        origin: "server",
      });
    }
  }

  for (const b of buildBrowserIssues(browserInput)) {
    const existing = byKey.get(b.key);
    if (!existing || (existing.level !== "crit" && b.level === "crit")) {
      byKey.set(b.key, b);
    }
  }

  const items = [...byKey.values()];
  let worst: PillWorst = "ok";
  for (const item of items) {
    if (item.level === "crit") {
      worst = "crit";
      break;
    }
    if (item.level === "warn") worst = "warn";
  }

  return { items, count: items.length, worst, checking, failed, staleRefresh };
}

/** The §2.3 issue of one source from its status alone; used when Today's attention list could not be read. */
function issueFromStatus(src: Source): Issue | null {
  const incomplete = src.status === "partial" && src.flags.some((f) => f === "awaiting" || f === "incomplete");
  if (src.status !== "error" && src.status !== "stale" && src.status !== "not_configured" && !incomplete) return null;
  const key =
    src.kind === "manual" && src.id.startsWith("manual:")
      ? `balance:${src.id.slice("manual:".length)}`
      : src.kind === "ledger"
        ? `import:${src.id}`
        : `source:${src.id}`;
  return {
    key,
    level: src.status === "error" ? "crit" : "warn",
    reason: `${src.name} · ${formatSourceStatus(src).text}`,
  };
}

/**
 * /sources and /today both report every source and issue, and either can be the newer one. The pill, the dialog and
 * Needs attention all read the single snapshot returned here: the response the server built last.
 */
export function latestSourceStatus(
  sources: SourcesResponse | undefined,
  today: TodayResponse | undefined,
): SourcesResponse | undefined {
  if (!sources || !today || today.as_of <= sources.as_of) return sources;
  const newer = new Map((today.sources ?? []).map((s) => [s.id, s]));
  const known = new Set(sources.sources.map((s) => s.id));
  const list = [
    ...sources.sources.map((s) => newer.get(s.id) ?? s),
    ...(today.sources ?? []).filter((s) => !known.has(s.id)),
  ];
  const issues: Issue[] = today.attention
    ? today.attention.flatMap((a) =>
        isServerIssueKey(a.key) && a.level !== "info"
          ? [{ key: a.key, level: a.level, reason: formatAttentionItem(a, false).title }]
          : [],
      )
    : [
        ...list.flatMap((s) => issueFromStatus(s) ?? []),
        // A missing price has no source of its own, so only the older response can name it.
        ...sources.issues.filter((i) => i.key.startsWith("price:")),
      ];
  const reviewError = today.errors.review;
  return {
    ...sources,
    as_of: today.as_of,
    today: today.today,
    sources: list,
    issues,
    to_check: issues.length,
    worst: issues.some((i) => i.level === "crit") ? "crit" : issues.length > 0 ? "warn" : "ok",
    review: today.review,
    errors: reviewError ? { review: reviewError } : {},
  };
}

export interface ReviewStatus {
  summary: ReviewSummary | null;
  /** The ledger could not be read, so nothing is known about the queue; never the same as an empty queue. */
  unavailable: boolean;
}

/**
 * The review queue as the server reported it last. The rail badge, the dialog and Needs attention all read this value.
 * Undefined while neither /sources nor /today has answered.
 */
export function latestReview(
  sources: SourcesResponse | undefined,
  today: TodayResponse | undefined,
): ReviewStatus | undefined {
  const read = (r: SourcesResponse | TodayResponse): ReviewStatus => {
    const unavailable = r.review === null || r.errors.review !== undefined;
    return { summary: unavailable ? null : r.review, unavailable };
  };
  if (!sources || !today) {
    const only = sources ?? today;
    return only ? read(only) : undefined;
  }
  if (sources.as_of !== today.as_of) return read(sources.as_of > today.as_of ? sources : today);
  // Built in the same moment: a failure in either one leaves the queue unconfirmed.
  const fromToday = read(today);
  return fromToday.unavailable ? fromToday : read(sources);
}

/** True only when all inputs have loaded without error and there is genuinely nothing needing attention. */
export function canClaimNothingNeedsYou(params: {
  checking: boolean;
  connected: boolean;
  catalogError: unknown;
  sourcesError?: unknown;
  todayErrors: Record<string, string> | undefined;
  sources: Source[] | undefined;
  /** Today's own list as the server sent it. §2.3: only an empty array allows the claim. */
  attention: readonly unknown[] | null | undefined;
  /** The latest known review queue, which can be newer than Today's list. */
  review: ReviewStatus | undefined;
  attentionCount: number;
  issueCount: number;
  /** Devices that have not reported. §5.2 does not count them as issues, but nobody can call them healthy. */
  unknownDevices?: number;
}): boolean {
  if (params.unknownDevices) return false;
  if (params.checking || !params.connected || params.catalogError || params.sourcesError) return false;
  if (!params.todayErrors || Object.keys(params.todayErrors).length > 0) return false;
  if (!params.sources) return false;
  if (params.sources.some((s) => s.flags.includes("awaiting") || s.flags.includes("incomplete"))) return false;
  if (!params.attention || params.attention.length > 0) return false;
  if (!params.review?.summary || params.review.summary.total > 0) return false;
  return params.attentionCount === 0 && params.issueCount === 0;
}

export interface StatusLabel {
  tone: "ok" | "warn" | "crit" | "info";
  text: string;
}

/** Map a Source's status + flags to honest user-facing copy (CONTRACT.md §2.2). */
export function formatSourceStatus(source: Source, offsetMinutes = 480): StatusLabel {
  const has = (f: Source["flags"][number]) => source.flags.includes(f);
  const timeOf = (ms: number | null) => (ms !== null ? formatTimeInOffset(ms, offsetMinutes) : null);

  if (source.status === "not_configured") {
    return {
      tone: "warn",
      text: source.id === "dbs_csv" ? "No bank import" : "Not configured",
    };
  }

  if (source.status === "error") {
    const parts = ["Fetch failed"];
    const http = source.error?.http_status;
    const failTime = timeOf(source.last_failure_at);
    if (http && failTime) parts.push(`${http} at ${failTime}`);
    else if (http) parts.push(`HTTP ${http}`);
    else if (failTime) parts.push(`at ${failTime}`);
    const lastOk = timeOf(source.last_success_at);
    if (lastOk) parts.push(`last success ${lastOk}`);
    return { tone: "crit", text: parts.join(" · ") };
  }

  if (source.status === "stale") {
    if (has("overdue") && has("manual")) {
      return {
        tone: "warn",
        text: source.covered_through ? `Update due · ${formatDayShort(source.covered_through)}` : "Update due",
      };
    }
    return {
      tone: "warn",
      text: source.covered_through ? `Stale · through ${formatDayShort(source.covered_through)}` : "Stale",
    };
  }

  if (source.status === "partial") {
    if (has("awaiting")) {
      return {
        tone: "warn",
        text: source.kind === "manual" ? "No balance entered yet" : "Waiting for the first run",
      };
    }
    if (has("incomplete")) {
      return {
        tone: "warn",
        text:
          source.id === "dbs_csv"
            ? source.covered_through
              ? `Partial · through ${formatDayShort(source.covered_through)}`
              : "Partial import"
            : "Partly fetched",
      };
    }
    if (has("settling")) {
      const asOf = timeOf(source.data_as_of);
      return { tone: "info", text: asOf ? `Settling · through ${asOf}` : "Settling" };
    }
    if (has("pending")) {
      return { tone: "info", text: "Pending UTC close" };
    }
    return { tone: "info", text: "Partial" };
  }

  // status === "current"
  if (source.id === "fixed") {
    return { tone: "info", text: "Manual schedule" };
  }
  if (source.id === "dbs_csv") {
    return {
      tone: "info",
      text: source.covered_through ? `Imported through ${formatDayShort(source.covered_through)}` : "Imported",
    };
  }
  if (has("manual")) {
    return {
      tone: "info",
      text: source.covered_through ? `Manual · ${formatDayShort(source.covered_through)}` : "Manual",
    };
  }
  if (has("estimated")) {
    const t = timeOf(source.last_success_at);
    return { tone: "info", text: t ? `Estimated · ${t}` : "Estimated" };
  }
  if (source.id === "fx" || source.id === "yahoo") {
    if (source.data_as_of !== null) {
      const d = formatDayTimeInOffset(source.data_as_of, offsetMinutes).split(" ").slice(0, 2).join(" ");
      return { tone: "ok", text: `${d} close` };
    }
    return { tone: "ok", text: "Current" };
  }
  const t = timeOf(source.last_success_at);
  return { tone: "ok", text: t ? `Current · ${t}` : "Current" };
}

export interface RenderedAttention {
  key: string;
  level: "crit" | "warn" | "info";
  icon: "crit" | "warn" | "info" | "review" | "watch";
  title: string;
  detail: string;
  href: string;
}

function viewHrefForSource(view: "work" | "wealth" | "activity" | "personal", source: string): string {
  switch (view) {
    case "work":
      return `${INSIGHTS_BASE}/spending/work?provider=${encodeURIComponent(source)}`;
    case "wealth":
      return `${INSIGHTS_BASE}/wealth`;
    case "activity":
      return `${INSIGHTS_BASE}/activity`;
    case "personal":
      return `${INSIGHTS_BASE}/spending/personal`;
  }
}

/** Build display copy for every Contract A Attention kind, honouring Hide amounts. */
export function formatAttentionItem(item: Attention, hide: boolean): RenderedAttention {
  switch (item.kind) {
    case "source": {
      const reasonTitle: Record<typeof item.reason, string> = {
        stale: `${item.name} data is stale`,
        error: `${item.name} fetch failed`,
        not_configured: `${item.name} is not configured`,
        awaiting: `${item.name} waiting for first run`,
        incomplete: `${item.name} data is incomplete`,
      };
      const span =
        item.from && item.to
          ? `Excludes ${item.name} for ${formatDayRange(item.from, item.to)}`
          : item.reason === "not_configured"
            ? `${item.name} excluded until configured`
            : item.reason === "awaiting"
              ? "Waiting for the first run"
              : `${item.name} coverage is incomplete`;
      return {
        key: item.key,
        level: item.level,
        icon: item.level,
        title: reasonTitle[item.reason],
        detail: span,
        href: viewHrefForSource(item.view, item.source),
      };
    }
    case "price_missing":
      return {
        key: item.key,
        level: item.level,
        icon: "warn",
        title: `${item.name} price unavailable`,
        detail: `Partial · excludes ${item.name}`,
        href: `${INSIGHTS_BASE}/wealth?holding=${encodeURIComponent(item.holding_id)}`,
      };
    case "budget": {
      const verb = item.state === "at" ? "at budget" : "over budget";
      const parts = [
        `${formatMoney(item.spent, item.ccy, { hide })} of ${formatMoney(item.budget, item.ccy, { decimals: 0, hide })}`,
      ];
      if (item.through) parts.push(`through ${formatDayShort(item.through)}`);
      if (item.estimated) parts.push("estimated");
      return {
        key: item.key,
        level: item.level,
        icon: "crit",
        title: `${item.name} ${verb}`,
        detail: parts.join(" · "),
        href: `${INSIGHTS_BASE}/spending/work?provider=${encodeURIComponent(item.provider)}`,
      };
    }
    case "balance_overdue": {
      const detail =
        item.reason === "no_balance" || item.last_entry === null
          ? "No balance entered yet · manual"
          : `Last updated ${formatDayShort(item.last_entry)} · manual`;
      return {
        key: item.key,
        level: item.level,
        icon: "warn",
        title: item.reason === "no_balance" ? `${item.name} has no balance` : `${item.name} balance overdue`,
        detail,
        href: `${INSIGHTS_BASE}/wealth?holding=${encodeURIComponent(item.holding_id)}`,
      };
    }
    case "personal_budget":
      return {
        key: item.key,
        level: item.level,
        icon: item.level,
        title: `Personal spend at ${formatPercent(item.percent, { hide })} of budget`,
        detail: `${formatMoney(item.spent, item.ccy, { hide })} of ${formatMoney(item.budget, item.ccy, { decimals: 0, hide })}`,
        href: `${INSIGHTS_BASE}/spending/personal?month=${encodeURIComponent(item.month)}`,
      };
    case "review":
      return formatReviewItem({ ...item, first_month: item.month });
    case "budget_watch":
      return {
        key: item.key,
        level: item.level,
        icon: "watch",
        title: `${item.name} at ${formatPercent(item.percent, { hide })} of budget`,
        detail: `Projected to reach ${formatPercent(item.projected_percent, { hide })} by ${formatDayShort(item.month_end)}`,
        href: `${INSIGHTS_BASE}/spending/work?provider=${encodeURIComponent(item.provider)}`,
      };
    case "activity_unavailable":
      return {
        key: item.key,
        level: item.level,
        icon: "info",
        title: "GitHub disconnected",
        detail: "Activity is unavailable",
        href: `${INSIGHTS_BASE}/activity`,
      };
  }
}

function isServerIssueKey(key: string): boolean {
  return (
    key.startsWith("source:") ||
    key.startsWith("import:") ||
    key.startsWith("balance:") ||
    key.startsWith("price:")
  );
}

function hrefForServerIssueKey(key: string, sources: readonly Source[] | undefined): string {
  if (key.startsWith("price:")) {
    return `${INSIGHTS_BASE}/wealth?holding=${encodeURIComponent(key.slice("price:".length))}`;
  }
  if (key.startsWith("balance:")) {
    return `${INSIGHTS_BASE}/wealth?holding=${encodeURIComponent(key.slice("balance:".length))}`;
  }
  if (key.startsWith("import:")) {
    return `${INSIGHTS_BASE}/spending/personal`;
  }
  if (key.startsWith("source:")) {
    const id = key.slice("source:".length);
    const src = sources?.find((s) => s.id === id);
    if (id === "github" || src?.kind === "activity") return `${INSIGHTS_BASE}/activity`;
    if (src?.kind === "work") return `${INSIGHTS_BASE}/spending/work?provider=${encodeURIComponent(id)}`;
    if (src?.kind === "ledger") return `${INSIGHTS_BASE}/spending/personal`;
    if (src?.kind === "fx" || src?.kind === "prices" || src?.kind === "manual") return `${INSIGHTS_BASE}/wealth`;
  }
  return INSIGHTS_BASE;
}

function sourceForIssueKey(key: string, sources: readonly Source[]): Source | undefined {
  const [kind, id] = [key.slice(0, key.indexOf(":")), key.slice(key.indexOf(":") + 1)];
  if (kind === "source" || kind === "import") return sources.find((s) => s.id === id);
  if (kind === "balance") return sources.find((s) => s.id === `manual:${id}`);
  return undefined;
}

/**
 * /today can be older than /sources. Its richer item is used only while it still describes the current problem:
 * same level and, for a source or a balance, the same reason.
 */
function attentionMatchesIssue(item: Attention, issue: Issue, current: SourcesResponse): boolean {
  if (item.level !== issue.level) return false;
  const src = sourceForIssueKey(issue.key, current.sources);
  if (!src) return true;
  if (item.kind === "source") {
    const reason =
      src.status === "partial" ? (src.flags.includes("awaiting") ? "awaiting" : "incomplete") : src.status;
    return item.reason === reason;
  }
  if (item.kind === "balance_overdue") {
    return item.last_entry === src.covered_through;
  }
  return true;
}

function formatReviewItem(review: ReviewSummary): RenderedAttention {
  const parts: string[] = [];
  if (review.uncategorised > 0) parts.push(`${review.uncategorised} uncategorised`);
  if (review.duplicates > 0) {
    parts.push(`${review.duplicates} possible ${review.duplicates === 1 ? "duplicate" : "duplicates"}`);
  }
  const month = review.first_month ? `month=${encodeURIComponent(review.first_month)}&` : "";
  return {
    key: "review",
    level: "info",
    icon: "review",
    title: `${review.total} ${review.total === 1 ? "transaction" : "transactions"} to review`,
    detail: parts.join(" · "),
    href: `${INSIGHTS_BASE}/spending/personal?${month}focus=review`,
  };
}

/**
 * Merge server Attention items with authoritative /sources issues and browser issues,
 * ensuring Top-bar, Source status dialog and Today Needs attention always agree on keys.
 * `review` is the latest known queue: it replaces Today's own review item, which can be older.
 */
export function mergeAttentionItems(
  serverAttention: Attention[] | null | undefined,
  browserIssues: UnifiedIssue[],
  hide: boolean,
  serverSources?: SourcesResponse,
  review?: ReviewStatus,
): RenderedAttention[] {
  const rank: Record<"crit" | "warn" | "info", number> = { crit: 0, warn: 1, info: 2 };
  const byKey = new Map<string, { item: RenderedAttention; order: number }>();
  let order = 0;

  const richByKey = new Map<string, { item: RenderedAttention; source: Attention }>();
  if (review?.summary && review.summary.total > 0) {
    // First of its level, where the server puts it (§2.3), unless Today's list already gives it a place.
    const at = (serverAttention ?? []).findIndex((a) => a.kind === "review");
    byKey.set("review", { item: formatReviewItem(review.summary), order: at });
  }
  for (const a of serverAttention ?? []) {
    if (review && a.kind === "review") {
      order++;
      continue;
    }
    const rendered = formatAttentionItem(a, hide);
    richByKey.set(a.key, { item: rendered, source: a });
    // Keep budget and activity items unconditionally;
    // keep server issue keys if /sources has not yet loaded to supersede them.
    if (!serverSources || !isServerIssueKey(a.key)) {
      byKey.set(a.key, { item: rendered, order });
    }
    order++;
  }

  if (serverSources) {
    for (const iss of serverSources.issues) {
      const rich = richByKey.get(iss.key);
      if (rich && attentionMatchesIssue(rich.source, iss, serverSources)) {
        byKey.set(iss.key, { item: rich.item, order: order++ });
      } else {
        const src = sourceForIssueKey(iss.key, serverSources.sources);
        byKey.set(iss.key, {
          item: {
            key: iss.key,
            level: iss.level,
            icon: iss.level,
            title: iss.reason,
            detail: src
              ? formatSourceStatus(src, serverSources.today.utc_offset_minutes).text
              : "From latest source status",
            href: hrefForServerIssueKey(iss.key, serverSources.sources),
          },
          order: order++,
        });
      }
    }
  }

  for (const b of browserIssues) {
    if (!byKey.has(b.key)) {
      byKey.set(b.key, {
        item: {
          key: b.key,
          level: b.level,
          icon: b.level,
          title: b.title,
          detail: b.detail,
          href: b.href,
        },
        order: order++,
      });
    }
  }

  return [...byKey.values()]
    .sort((a, b) => rank[a.item.level] - rank[b.item.level] || a.order - b.order)
    .map((x) => x.item);
}

const EXCLUDE_REASON: Record<string, string> = {
  missing: "missing",
  incomplete: "incomplete",
  stale: "stale",
  error: "fetch failed",
};

/** Join spans of one source only where they touch or overlap and share a reason; real gaps stay separate. */
function mergeSpans(
  excludes: readonly { reason: string; from: string | null; to: string | null }[],
): { reason: string; from: string; to: string }[] {
  const spans = excludes
    .filter((ex): ex is { reason: string; from: string; to: string } => ex.from !== null && ex.to !== null)
    .map(({ reason, from, to }) => ({ reason, from, to }))
    .sort((a, b) => (a.from < b.from ? -1 : a.from > b.from ? 1 : 0));
  const out: { reason: string; from: string; to: string }[] = [];
  for (const span of spans) {
    const prev = [...out].reverse().find((o) => o.reason === span.reason);
    if (prev && span.from <= addDays(prev.to, 1)) {
      if (span.to > prev.to) prev.to = span.to;
    } else {
      out.push(span);
    }
  }
  return out;
}

/** Shared honest coverage qualifier formatter for totals, pace and readouts (Finding #9). */
export function formatCoverageQualifications(coverage: {
  excludes: readonly { source: string; name: string; reason: string; from: string | null; to: string | null }[];
  pending: readonly { source: string; name: string; day: string }[];
  provisional: readonly { source: string; name: string; day: string; reason: string }[];
  estimated: readonly { source: string; name: string }[];
}): {
  excludesText: string | null;
  pendingText: string | null;
  provisionalText: string | null;
  estimatedText: string | null;
  provisionalOnly: boolean;
} {
  const excludesText =
    coverage.excludes.length > 0
      ? (() => {
          type Exclude = (typeof coverage.excludes)[number];
          const bySource = new Map<string, Exclude[]>();
          for (const ex of coverage.excludes) {
            const list = bySource.get(ex.source);
            if (list) list.push(ex);
            else bySource.set(ex.source, [ex]);
          }
          const parts = [...bySource.values()].map((list) => {
            const name = list[0]!.name;
            const whole = list.find((ex) => ex.reason === "not_configured" || ex.reason === "awaiting");
            if (whole) return `${name} (${whole.reason === "awaiting" ? "waiting for first run" : "not configured"})`;
            const spans = mergeSpans(list);
            if (spans.length === 0) return name;
            // Reasons are spelled out only when one source is missing days for different reasons.
            const mixed = new Set(spans.map((sp) => sp.reason)).size > 1;
            const texts = spans.map(
              (sp) => `${formatDayRange(sp.from, sp.to)}${mixed ? ` (${EXCLUDE_REASON[sp.reason] ?? sp.reason})` : ""}`,
            );
            const last = texts.pop()!;
            return `${name} for ${texts.length > 0 ? `${texts.join(", ")} and ` : ""}${last}`;
          });
          return `Partial · excludes ${parts.join(", ")}`;
        })()
      : null;

  const pendingText =
    coverage.pending.length > 0
      ? coverage.pending.map((p) => `${p.name} ${formatDayShort(p.day)} pending`).join(" · ")
      : null;

  const provisionalText =
    coverage.provisional.length > 0
      ? coverage.provisional
          .map((p) => `${p.name} ${formatDayShort(p.day)} ${p.reason}`)
          .join(" · ")
      : null;

  const estimatedText =
    coverage.estimated.length > 0
      ? coverage.estimated.map((e) => `${e.name} estimated until invoiced`).join(" · ")
      : null;

  const provisionalOnly =
    coverage.excludes.length === 0 &&
    (coverage.pending.length > 0 || coverage.provisional.length > 0);

  return { excludesText, pendingText, provisionalText, estimatedText, provisionalOnly };
}

export interface DayStateMark {
  hatched: boolean;
  missing: boolean;
  provisional: boolean;
  estimated: boolean;
  label: string;
}

/** Map a DayState to chart visual treatment and honest text label. */
export function dayStateMark(state: DayState): DayStateMark {
  switch (state) {
    case "complete":
      return { hatched: false, missing: false, provisional: false, estimated: false, label: "Complete" };
    case "estimated":
      return { hatched: false, missing: false, provisional: false, estimated: true, label: "Estimated" };
    case "open":
      return { hatched: true, missing: false, provisional: true, estimated: false, label: "Today so far" };
    case "settling":
      return { hatched: true, missing: false, provisional: true, estimated: false, label: "Settling" };
    case "incomplete":
      return { hatched: true, missing: false, provisional: false, estimated: false, label: "Incomplete" };
    case "pending":
      return { hatched: true, missing: true, provisional: true, estimated: false, label: "Pending" };
    case "missing":
      return { hatched: true, missing: true, provisional: false, estimated: false, label: "Unknown" };
  }
}
