// Unified issue counting (CONTRACT.md §5.2), status/flag copy builders,
// Attention copy builders and DayState visual mark mapping.

import type { Device } from "../api.ts";
import type { HostHealth } from "../host.ts";
import type { Catalog } from "../locations.ts";
import {
  formatDayRange,
  formatDayShort,
  formatDayTimeInOffset,
  formatOffsetLabel,
  formatTimeInOffset,
} from "./dates.ts";
import { formatMoney, formatPercent } from "./money.ts";
import { deviceHref, LOCATIONS_HREF, placeLinkForDevice } from "./placeLinks.ts";
import { INSIGHTS_BASE } from "./routes.ts";
import type { Attention, DayState, Issue, Source, SourcesResponse } from "./types.ts";

const CAP_TEMP = "0x0402/0x0000";
const CAP_HUMIDITY = "0x0405/0x0000";
const CAP_BATTERY_PCT = "x.daikin.battery-percent";
const CAP_CHARGE_STATE = "x.daikin.charge-state";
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
  let latest = 0;
  for (const c of climate) {
    if (c.reported_at && c.reported_at > latest) latest = c.reported_at;
  }
  if (latest === 0) return { stale: true, lastAt: null };
  return { stale: now - latest > CLIMATE_STALE_MS, lastAt: latest };
}

export function deviceHasNoData(device: Device): boolean {
  if (device.availability !== "available") return false;
  const caps = allCapabilities(device);
  if (caps.length === 0) return false;
  return caps.every((c) => c.reported_at === null);
}

function nonHostWarnings(device: Device): string[] {
  const alerts: string[] = [];
  if (device.lifecycle !== "ready" && device.lifecycle !== "unavailable") {
    alerts.push(device.lifecycle);
  }
  for (const ep of device.endpoints) {
    for (const c of ep.capabilities) {
      if (c.pending) alerts.push("Command pending");
      if (typeof c.value === "number" && ((c.min !== null && c.value < c.min) || (c.max !== null && c.value > c.max))) {
        alerts.push(`${c.label || c.id} out of range`);
      }
      if (c.id === CAP_BATTERY_PCT && typeof c.value === "number" && c.value <= 15) {
        const charge = ep.capabilities.find((x) => x.id === CAP_CHARGE_STATE)?.value;
        if (charge !== "not_present" && charge !== "charging") alerts.push("Low battery");
      }
      const warnChoice = c.choices.find((choice) => choice.warning && choice.value === c.value);
      if (warnChoice) alerts.push(`${c.label || c.id} · ${warnChoice.label}`);
    }
  }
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

  for (const w of nonHostWarnings(device)) {
    if (!reasons.includes(w)) reasons.push(w);
    if (level === null) level = "warn";
  }

  if (!level || reasons.length === 0) return null;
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
): UnifiedIssueSummary {
  const checking =
    server === undefined ||
    browserInput.devices === undefined ||
    (browserInput.catalog === undefined && !browserInput.catalogError);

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

  return { items, count: items.length, worst, checking };
}

/** True only when all inputs have loaded and there is genuinely nothing needing attention. */
export function canClaimNothingNeedsYou(params: {
  checking: boolean;
  connected: boolean;
  catalogError: unknown;
  todayErrors: Record<string, string> | undefined;
  sources: Source[] | undefined;
  attentionCount: number;
  issueCount: number;
}): boolean {
  if (params.checking || !params.connected || params.catalogError) return false;
  if (!params.todayErrors || Object.keys(params.todayErrors).length > 0) return false;
  if (!params.sources) return false;
  if (params.sources.some((s) => s.flags.includes("awaiting") || s.flags.includes("incomplete"))) return false;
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
        text: has("manual") ? "No balance entered yet" : "Waiting for the first run",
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
    case "review": {
      const parts: string[] = [];
      if (item.uncategorised > 0) parts.push(`${item.uncategorised} uncategorised`);
      if (item.duplicates > 0) {
        parts.push(`${item.duplicates} possible ${item.duplicates === 1 ? "duplicate" : "duplicates"}`);
      }
      return {
        key: item.key,
        level: item.level,
        icon: "review",
        title: `${item.total} ${item.total === 1 ? "transaction" : "transactions"} to review`,
        detail: parts.join(" · "),
        href: `${INSIGHTS_BASE}/spending/personal?month=${encodeURIComponent(item.month)}&focus=review`,
      };
    }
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

/** Merge server Attention items with browser issues, ordered crit -> warn -> info, deduplicated by key. */
export function mergeAttentionItems(
  serverAttention: Attention[] | null | undefined,
  browserIssues: UnifiedIssue[],
  hide: boolean,
): RenderedAttention[] {
  const rank: Record<"crit" | "warn" | "info", number> = { crit: 0, warn: 1, info: 2 };
  const byKey = new Map<string, { item: RenderedAttention; order: number }>();
  let order = 0;

  for (const a of serverAttention ?? []) {
    byKey.set(a.key, { item: formatAttentionItem(a, hide), order: order++ });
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

export type ServerIssueSummary = Issue;
