import {
  useEffect,
  useLayoutEffect,
  useRef,
  type ReactNode,
} from "react";
import type { Device } from "../api";
import { type HostHealth, isHost, offenders, worst } from "../host";
import type { Catalog } from "../locations";
import { capabilities, warnings } from "../model";
import {
  climateSensorState,
  type ClimateReadingValue,
  formatClock,
  readCurrentHostMetric,
  type PlacePlacementsResponse,
} from "./placeModel";
import { DEFAULT_MAX_AGE_MS, HOST_LIVE_MAX_AGE_MS } from "./metrics";

export { formatClock };

export type PlaceIconName =
  | "home"
  | "door"
  | "locations"
  | "find"
  | "move"
  | "room"
  | "climate"
  | "pending"
  | "history"
  | "server"
  | "devices"
  | "plus"
  | "close"
  | "next"
  | "down"
  | "arrow"
  | "ok"
  | "warn"
  | "crit"
  | "info";

const ICON_PATHS: Record<PlaceIconName, string> = {
  home: "M2 10 12 2l10 8m-2-1v12H4V9m5 12v-8h6v8",
  door: "M3 21h18M6 21V3h12v18M14 12h.5",
  locations: "M20 10c0 5-8 12-8 12S4 15 4 10a8 8 0 1 1 16 0 M15 10a3 3 0 1 1-6 0 3 3 0 1 1 6 0",
  find: "M17 10a7 7 0 1 1-14 0 7 7 0 0 1 14 0M15 15l6 6",
  move: "M3 7h17l-4-4M21 17H4l4 4",
  room: "M3 3h18v18H3zm0 9h6m4 0h8M9 3v9m5 0v5",
  climate: "M14 13V5a3 3 0 0 0-6 0v8a5 5 0 1 0 6 0M11 10v8M18 5h3m-3 4h2",
  pending: "M9 4H3v16h18v-6M8 12h5L21 4m-6 0h6v6",
  history: "M3 4v6h6M4 9a9 9 0 1 1 1 8M12 7v5l4 2",
  server: "M3 4h18v6H3zM3 14h18v6H3zM7 7h.1M7 17h.1",
  devices: "M3 4h18v13H3z M8 21h8m-4-4v4",
  plus: "M12 4v16M4 12h16",
  close: "M5 5l14 14M19 5 5 19",
  next: "m9 5 7 7-7 7",
  down: "m5 9 7 7 7-7",
  arrow: "M4 12h16m-6-6 6 6-6 6",
  ok: "M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0 M8 12l3 3 5-6",
  warn: "M12 3 2 21h20L12 3zM12 10v4m0 3v.3",
  crit: "M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0 M12 7v6m0 3v.3",
  info: "M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0 M12 11v5m0-9v.3",
};

export function PlaceIcon({
  name,
  size = 16,
  className = "",
}: {
  name: PlaceIconName;
  size?: number;
  className?: string;
}) {
  return (
    <svg
      aria-hidden="true"
      width={size}
      height={size}
      className={className || undefined}
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.8"
      strokeLinecap="round"
      strokeLinejoin="round"
    >
      <path d={ICON_PATHS[name]} />
    </svg>
  );
}

export type Tone = "ok" | "warn" | "crit" | "info";

/** Status indicator always pairing a distinct icon shape with text. */
export function StatusBadge({ tone, label }: { tone: Tone; label: string }) {
  return (
    <span className={`plc-status plc-tone-${tone}`}>
      <PlaceIcon name={tone} size={15} />
      <span>{label}</span>
    </span>
  );
}

export function Swatch({ color, dashed = false, hatched = false }: { color?: string; dashed?: boolean; hatched?: boolean }) {
  if (hatched) return <i className="plc-sw plc-sw-stripe" aria-hidden="true" />;
  if (dashed) return <i className="plc-dash" style={{ borderTopColor: color }} aria-hidden="true" />;
  return <i className="plc-sw" style={{ background: color }} aria-hidden="true" />;
}

export function TrackBar({ percent, color = "var(--other)" }: { percent: number; color?: string }) {
  const clamped = Math.max(0, Math.min(100, percent));
  return (
    <span className="plc-track" aria-hidden="true">
      <i style={{ width: `${clamped}%`, background: color }} />
    </span>
  );
}

export function SegmentedControl<T extends string | number>({
  label,
  value,
  options,
  onChange,
}: {
  label: string;
  value: T;
  options: readonly { value: T; label: string }[];
  onChange: (value: T) => void;
}) {
  return (
    <div className="plc-seg" role="group" aria-label={label}>
      {options.map((opt) => (
        <button
          key={String(opt.value)}
          type="button"
          aria-pressed={opt.value === value}
          onClick={() => onChange(opt.value)}
        >
          {opt.label}
        </button>
      ))}
    </div>
  );
}

/** Shared site/room destination selector used by MoveDialog and BulkMoveDialog. */
export function PlaceDestinationSelect({
  catalog,
  siteValue,
  roomValue,
  showSite = true,
  showRoom = true,
  includeChooseSite = false,
  autoFocusField,
  busy,
  onSiteChange,
  onRoomChange,
}: {
  catalog: Catalog;
  siteValue: string;
  roomValue: string;
  showSite?: boolean;
  showRoom?: boolean;
  includeChooseSite?: boolean;
  autoFocusField?: "site" | "room";
  busy: boolean;
  onSiteChange: (nextSite: string) => void;
  onRoomChange: (nextRoom: string) => void;
}) {
  const selectedSiteId = siteValue && siteValue !== "?" ? Number(siteValue) : null;
  const siteRooms = selectedSiteId !== null ? catalog.rooms.filter((r) => r.site_id === selectedSiteId) : [];

  return (
    <>
      {showSite && (
        <label className="plc-field">
          Site
          <select
            autoFocus={autoFocusField === "site"}
            aria-label="Site"
            value={siteValue}
            disabled={busy}
            onChange={(e) => onSiteChange(e.target.value)}
          >
            {includeChooseSite && siteValue === "?" && (
              <option value="?" disabled>
                Choose a destination
              </option>
            )}
            <option value="">Unassigned</option>
            {catalog.sites.map((s) => (
              <option key={s.id} value={String(s.id)}>
                {/^Unassigned$/i.test(s.name) ? `Site · ${s.name}` : s.name}
              </option>
            ))}
          </select>
        </label>
      )}
      {showRoom && (
        <label className="plc-field">
          Room
          <select
            autoFocus={autoFocusField === "room"}
            aria-label="Room"
            value={roomValue}
            disabled={busy || selectedSiteId === null}
            onChange={(e) => onRoomChange(e.target.value)}
          >
            {selectedSiteId !== null && roomValue === "?" && (
              <option value="?" disabled>
                Choose room or No room
              </option>
            )}
            <option value="">No room</option>
            {siteRooms.map((r) => (
              <option key={r.id} value={String(r.id)}>
                {/^No room$/i.test(r.name) ? `Room · ${r.name}` : r.name}
              </option>
            ))}
          </select>
        </label>
      )}
    </>
  );
}

/** Small line drawings identifying rooms without implying floor geometry. */
export function RoomVignette({ name }: { name: string }) {
  const glyphs: Record<string, string> = {
    Study:
      "M8 46h78M14 46v24m66-24v24M28 12h38v24H28zm19 24v7m-10 0h20M29 31h36M12 42v-9h10v9m-11-9h12m-6 0V21m0 8-6-6m6 3 6-7M71 42V26h10v16m-6-4h2M30 70v-9h27v9m-25-9-3-11h30l-4 11",
    Studio:
      "M6 46h86m-82 0v25m78-25v25M11 19h12v23H11zM72 19h12v23H72zM16 24h2m60 0h1M28 11h39v26H28zm19 26v7m-9 0h18m-23-19h4l2-5 3 10 3-14 3 15 3-9 2 4h8M20 54h25v12H20zm4 6h8m7 0h2M55 51h19v19H55zm1 7h17m-13 5h1",
    "Living room":
      "M22 8h50v14H22zm4 10h42M31 26l-3 5m14-5-2 5m14-5-2 5M16 48v-7q0-5 5-5h49q5 0 5 5v7M46 37v16M15 64v5m60-5v5M11 48q-4 0-4 4v12h76V52q0-4-4-4h-4q-4 0-4 4v2H19v-2q0-4-4-4zm14 6v5h42v-5",
  };
  const d =
    glyphs[name] ??
    "M20 70V12h46v58m-42 0V16h38v54M52 45h5m16 25V54h11v16m-6-16V33m0 15-6-9m6 4 8-12";
  return (
    <svg
      className="plc-room-art"
      viewBox="0 0 98 82"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.6"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <path d="M2 71h92" opacity=".4" />
      <path d={d} />
    </svg>
  );
}

let nextDomId = 0;

/** Compact inline SVG sparkline with hatched gaps where values are null. */
export function MiniSpark({
  values,
  color,
  domain,
  ariaLabel,
}: {
  values: readonly (number | null)[];
  color: string;
  domain?: readonly [number, number];
  ariaLabel?: string;
}) {
  const idRef = useRef<string | null>(null);
  if (idRef.current === null) idRef.current = `plc-sp-${++nextDomId}`;
  const id = idRef.current;

  const clean = values.filter((v): v is number => v !== null && Number.isFinite(v));
  if (clean.length === 0) return <div className="plc-mini plc-mini-empty" aria-hidden="true" />;

  const w = 300;
  const h = 36;
  const low = domain ? domain[0] : Math.min(...clean);
  const high = domain ? domain[1] : Math.max(...clean);
  const span = high - low || 1;
  const yOf = (v: number) => h - 2 - ((v - low) / span) * (h - 5);
  const stepX = w / Math.max(1, values.length - 1);

  const holeRects: { x: number; width: number }[] = [];
  let linePath = "";
  let fillPath = "";
  let section = "";
  let sectionStart = 0;
  const singleDots: { cx: number; cy: number }[] = [];

  for (let k = 0; k < values.length; k++) {
    const v = values[k];
    if (v === null || v === undefined || !Number.isFinite(v)) {
      holeRects.push({
        x: Math.max(0, (k - 0.5) * stepX),
        width: Math.min(w, stepX),
      });
      continue;
    }
    const x = values.length === 1 ? w / 2 : w * (k / (values.length - 1));
    const y = yOf(v);
    if (!section) sectionStart = x;
    section += `${section ? "L" : "M"}${x.toFixed(1)},${y.toFixed(1)}`;
    const next = values[k + 1];
    if (next === null || next === undefined || !Number.isFinite(next)) {
      if (x === sectionStart) singleDots.push({ cx: x, cy: y });
      linePath += section;
      fillPath += `${section}L${x.toFixed(1)},${h}H${sectionStart.toFixed(1)}Z`;
      section = "";
    }
  }

  return (
    <div className="plc-mini" aria-label={ariaLabel} role={ariaLabel ? "img" : undefined} aria-hidden={!ariaLabel || undefined}>
      <svg viewBox={`0 0 ${w} ${h}`} preserveAspectRatio="none">
        <defs>
          <pattern id={`${id}-gap`} width="5" height="5" patternUnits="userSpaceOnUse" patternTransform="rotate(40)">
            <path d="M0 0V5" stroke="var(--muted)" strokeOpacity=".36" strokeWidth="2" />
          </pattern>
          <linearGradient id={`${id}-fill`} x2="0" y2="1">
            <stop stopColor={color} stopOpacity=".23" />
            <stop offset="1" stopColor={color} stopOpacity=".015" />
          </linearGradient>
        </defs>
        {holeRects.map((r, i) => (
          <rect key={i} x={r.x} y={1} width={r.width} height={h - 2} fill={`url(#${id}-gap)`} />
        ))}
        {fillPath && <path d={fillPath} fill={`url(#${id}-fill)`} />}
        {linePath && (
          <path d={linePath} fill="none" stroke={color} strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" />
        )}
        {singleDots.map((pt, i) => (
          <circle key={i} cx={pt.cx} cy={pt.cy} r={3} fill={color} />
        ))}
      </svg>
    </div>
  );
}

/** Accessible modal dialog with focus trapping, Escape handling, backdrop dismiss, and opener focus return. */
export function PlaceModal({
  title,
  wide = false,
  busy = false,
  restoreFocus = true,
  onClose,
  children,
}: {
  title: string;
  wide?: boolean;
  busy?: boolean;
  restoreFocus?: boolean;
  onClose: () => void;
  children: ReactNode;
}) {
  const ref = useRef<HTMLDialogElement>(null);
  const openerRef = useRef<HTMLElement | null>(null);
  const restoreFocusRef = useRef(restoreFocus);
  restoreFocusRef.current = restoreFocus;
  const titleId = useRef(`plc-dlg-${++nextDomId}`).current;

  useLayoutEffect(() => {
    openerRef.current = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const el = ref.current;
    if (el && !el.open) el.showModal();
    return () => {
      if (el?.open) el.close();
      if (!restoreFocusRef.current) return;
      const prev = openerRef.current;
      if (prev && prev.isConnected && !prev.hasAttribute("disabled")) {
        prev.focus({ preventScroll: true });
      }
    };
  }, []);

  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key !== "Tab" || e.ctrlKey || e.altKey || e.metaKey || e.defaultPrevented) return;
      const stops = [
        ...el.querySelectorAll<HTMLElement>('a[href],button,input,select,textarea,summary,[tabindex]'),
      ].filter((node) => node.tabIndex >= 0 && !node.hasAttribute("disabled") && node.getClientRects().length > 0);
      if (stops.length === 0) return;
      const first = stops[0]!;
      const last = stops[stops.length - 1]!;
      if (document.activeElement === (e.shiftKey ? first : last)) {
        e.preventDefault();
        (e.shiftKey ? last : first).focus();
      }
    };
    el.addEventListener("keydown", onKeyDown);
    return () => el.removeEventListener("keydown", onKeyDown);
  }, []);

  const requestClose = () => {
    if (!busy) onClose();
  };

  return (
    <dialog
      ref={ref}
      className={`plc-dialog${wide ? " plc-dialog-wide" : ""}`}
      aria-labelledby={titleId}
      onCancel={(e) => {
        e.preventDefault();
        requestClose();
      }}
      onClick={(e) => {
        if (e.target !== ref.current) return;
        const rect = ref.current.getBoundingClientRect();
        if (
          e.clientX < rect.left ||
          e.clientX > rect.right ||
          e.clientY < rect.top ||
          e.clientY > rect.bottom
        ) {
          requestClose();
        }
      }}
    >
      <div className="plc-dialog-head">
        <h2 id={titleId}>{title}</h2>
        <button
          type="button"
          className="plc-iconbtn"
          aria-label="Close dialog"
          disabled={busy}
          onClick={requestClose}
        >
          <PlaceIcon name="close" size={17} />
        </button>
      </div>
      {children}
    </dialog>
  );
}

const dayMonthFmt = new Intl.DateTimeFormat("en-GB", { day: "numeric", month: "short" });
const tzShortFmt = new Intl.DateTimeFormat("en-GB", { hour: "2-digit", minute: "2-digit", hour12: false, timeZoneName: "short" });
const fullDateTimeFmt = new Intl.DateTimeFormat("en-GB", {
  day: "numeric",
  month: "short",
  year: "numeric",
  hour: "2-digit",
  minute: "2-digit",
  hour12: false,
});

export function formatTimeZoneShort(ms: number): string {
  const parts = tzShortFmt.formatToParts(ms);
  return parts.find((p) => p.type === "timeZoneName")?.value ?? "";
}

export function formatClockWithTz(ms: number): string {
  const tz = formatTimeZoneShort(ms);
  return tz ? `${formatClock(ms)} ${tz}` : formatClock(ms);
}

export function formatDayClock(ms: number): string {
  return `${dayMonthFmt.format(ms)} ${formatClock(ms)}`;
}

export function formatDayClockWithTz(ms: number): string {
  const tz = formatTimeZoneShort(ms);
  return tz ? `${dayMonthFmt.format(ms)} ${formatClock(ms)} ${tz}` : formatDayClock(ms);
}

export function formatPlacedAt(ms: number): string {
  return `${dayMonthFmt.format(ms)}, ${formatClock(ms)}`;
}

export function formatAuditTime(ms: number): string {
  return fullDateTimeFmt.format(ms);
}

export function plural(count: number, word: string): string {
  return `${count} ${word}${count === 1 ? "" : "s"}`;
}

/** Determine the latest reported timestamp across a device's core capabilities. */
export function latestDeviceReportAt(device: Device): number | null {
  let latest: number | null = null;
  for (const c of capabilities(device)) {
    if (c.id.startsWith("x.conol.") || c.id.startsWith("x.host.drive-") || c.id.startsWith("x.host.gpu-")) continue;
    if (c.reported_at !== null && (latest === null || c.reported_at > latest)) latest = c.reported_at;
  }
  return latest;
}

export interface DevicePlaceStatus {
  tone: Tone;
  label: string;
  offline: boolean;
  unknown: boolean;
  noData: boolean;
  /** Some climate value is old. */
  staleClimate: boolean;
  /** Names the climate measurements the device declares but does not report, or null. */
  missingClimate: string | null;
  hasIssue: boolean;
  detail: string;
  reportAt: number | null;
}

/** Consistent per-device status across map, place roster, Overview, and device page. */
export function summarizeDevicePlaceStatus(
  device: Device,
  connected: boolean,
  health: HostHealth | undefined,
  now: number,
  maxAgeMs = DEFAULT_MAX_AGE_MS,
): DevicePlaceStatus {
  const reportAt = latestDeviceReportAt(device);
  if (!connected) {
    return {
      tone: "info",
      label: "Unknown",
      offline: false,
      unknown: true,
      noData: false,
      staleClimate: false,
      missingClimate: null,
      hasIssue: false,
      detail: "Gateway unreachable",
      reportAt,
    };
  }
  if (device.availability === "unavailable") {
    return {
      tone: "crit",
      label: "Offline",
      offline: true,
      unknown: false,
      noData: false,
      staleClimate: false,
      missingClimate: null,
      hasIssue: true,
      detail: reportAt ? `Offline · last report ${formatClock(reportAt)}` : "Offline",
      reportAt,
    };
  }
  if (device.availability === "unknown") {
    return {
      tone: "info",
      label: "Pending",
      offline: false,
      unknown: true,
      noData: false,
      staleClimate: false,
      missingClimate: null,
      hasIssue: false,
      detail: "Waiting for first report",
      reportAt,
    };
  }

  const host = isHost(device);
  const climate = climateSensorState(device, now, maxAgeMs, connected);
  // A stale time belongs to the measurement that is stale. A missing measurement has no time to show.
  const staleLabel = climate.staleAt !== null ? `Stale · ${formatClock(climate.staleAt)}` : "Stale";
  const climateIssue: DevicePlaceStatus | null =
    climate.anyStale || climate.missingText !== null
      ? {
          tone: "warn",
          label: climate.anyStale ? staleLabel : climate.missingText!,
          offline: false,
          unknown: false,
          noData: false,
          staleClimate: climate.anyStale,
          missingClimate: climate.missingText,
          hasIssue: true,
          detail: [climate.anyStale ? staleLabel : null, climate.missingText].filter(Boolean).join(" · "),
          reportAt: climate.anyStale ? climate.staleAt : reportAt,
        }
      : null;

  if (host) {
    // Live host eligibility uses HOST_LIVE_MAX_AGE_MS (90 s, matching host.ts:CPU_SAMPLE_TTL_MS, A2).
    const opts = { now, connected, maxAgeMs: HOST_LIVE_MAX_AGE_MS };
    const hasFreshCore =
      readCurrentHostMetric(device, "CPU", opts) !== null ||
      readCurrentHostMetric(device, "RAM", opts) !== null ||
      readCurrentHostMetric(device, "Disk", opts) !== null;
    if (!hasFreshCore) {
      return {
        tone: "crit",
        label: "No data",
        offline: false,
        unknown: false,
        noData: true,
        staleClimate: false,
      missingClimate: null,
        hasIssue: true,
        detail: "connected, telemetry unavailable",
        reportAt,
      };
    }
    const bad = offenders(health?.signals ?? []);
    if (bad.length > 0) {
      const topLevel = worst(bad);
      return {
        tone: topLevel === "crit" ? "crit" : "warn",
        label: bad[0]!.phrase,
        offline: false,
        unknown: false,
        noData: false,
        staleClimate: climate.anyStale,
        missingClimate: climate.missingText,
        hasIssue: true,
        detail: bad.map((s) => s.phrase).join(" · "),
        reportAt,
      };
    }
    if (climateIssue) return climateIssue;
    return {
      tone: "ok",
      label: "Online",
      offline: false,
      unknown: false,
      noData: false,
      staleClimate: false,
      missingClimate: null,
      hasIssue: false,
      detail: health?.canClaimHealthy ? "Online · Healthy" : "Online",
      reportAt,
    };
  }

  if (climateIssue) return climateIssue;

  const w = warnings(device, health);
  if (w.length > 0) {
    return {
      tone: "warn",
      label: w[0]!,
      offline: false,
      unknown: false,
      noData: false,
      staleClimate: false,
      missingClimate: null,
      hasIssue: true,
      detail: w.join(" · "),
      reportAt,
    };
  }

  return {
    tone: "ok",
    label: "Online",
    offline: false,
    unknown: false,
    noData: false,
    staleClimate: false,
      missingClimate: null,
    hasIssue: false,
    detail: "Online",
    reportAt,
  };
}

/** Words for a climate measurement without a current value: its own old time, or that it is not reported. */
export function climateGapText(name: string, reading: ClimateReadingValue | null): string {
  if (!reading) return `${name} not reported`;
  return reading.reportedAt !== null ? `${name} stale · ${formatClock(reading.reportedAt)}` : `${name} stale`;
}

/**
 * Group-level health summary counting online, offline, unknown/pending, and distinct affected devices.
 * Unknown/pending availability is never counted as online; distinct issue count includes every affected device.
 */
export function PlaceHealthSummary({
  devices,
  connected,
  healthOf,
  now,
}: {
  devices: readonly Device[];
  connected: boolean;
  healthOf: (d: Device) => HostHealth | undefined;
  now: number;
}) {
  if (devices.length === 0) return <span className="quiet small">Empty</span>;
  const statuses = devices.map((d) => summarizeDevicePlaceStatus(d, connected, healthOf(d), now));
  const offlineCount = statuses.filter((s) => s.offline).length;
  const unknownCount = statuses.filter((s) => s.unknown).length;
  const onlineCount = devices.length - offlineCount - unknownCount;
  const affected = statuses.filter((s) => s.hasIssue);
  const nonOfflineIssues = affected.filter((s) => !s.offline);
  const worstAffected: Tone = affected.some((s) => s.tone === "crit") ? "crit" : "warn";

  const parts: string[] = [];
  if (onlineCount > 0 || (offlineCount === 0 && unknownCount === 0)) parts.push(`${onlineCount} online`);
  if (offlineCount > 0) parts.push(`${offlineCount} offline`);
  if (unknownCount > 0) parts.push(`${unknownCount} unknown`);
  const connTone: Tone = offlineCount > 0 ? "crit" : unknownCount > 0 && onlineCount === 0 ? "info" : "ok";

  return (
    <span className="plc-inline">
      <StatusBadge tone={connTone} label={parts.join(" · ")} />
      {nonOfflineIssues.length > 0 && (
        <StatusBadge tone={worstAffected} label={plural(affected.length, "issue")} />
      )}
    </span>
  );
}

/**
 * Build honest placement & provenance notes directly from C1 placement spans (never C2 series alone).
 * Handles lower bounds (`since_at_least`), silent former occupants, multiple visits, `known_since`, and `truncated`.
 * C1 proves the visit; only C2 can prove readings, so "Earlier readings remain here." needs `readingIds`.
 */
export function buildC1VisitNotes(
  placementsResp: PlacePlacementsResponse | null,
  currentIds: ReadonlySet<number>,
  deviceNameOf: (id: number) => string,
  windowFrom: number,
  readingIds: ReadonlySet<number>,
  filterDevice?: (deviceId: number) => boolean,
  includeWindowNotes = true,
): string[] {
  if (!placementsResp) return [];
  const notes: string[] = [];
  const remain = (id: number) => (readingIds.has(id) ? " Earlier readings remain here." : "");
  if (includeWindowNotes && windowFrom < placementsResp.known_since) {
    notes.push(`Not known before ${formatPlacedAt(placementsResp.known_since)}.`);
  }
  if (includeWindowNotes && placementsResp.truncated) {
    notes.push("Earlier placement history truncated.");
  }

  const byDevice = new Map<number, PlacePlacementsResponse["spans"]>();
  for (const span of placementsResp.spans) {
    if (span.kind === "unknown") continue;
    if (filterDevice && !filterDevice(span.device_id)) continue;
    let list = byDevice.get(span.device_id);
    if (!list) {
      list = [];
      byDevice.set(span.device_id, list);
    }
    list.push(span);
  }

  for (const [id, spans] of byDevice.entries()) {
    const ordered = [...spans].sort((a, b) => a.from - b.from);
    const latest = ordered[ordered.length - 1]!;
    const name = deviceNameOf(id);
    const isCurrent = currentIds.has(id);

    if (ordered.length > 1) {
      const latestEnd = latest.to !== null ? ` until ${formatPlacedAt(latest.to)}` : "";
      if (!isCurrent) {
        notes.push(
          `${name} had ${ordered.length} visits here (last from ${formatPlacedAt(latest.from)}${latestEnd}).${remain(id)}`,
        );
      } else {
        notes.push(
          `${name} had ${ordered.length} visits here (returned ${formatPlacedAt(latest.from)}). Only readings during placement are included.`,
        );
      }
      continue;
    }

    if (!isCurrent) {
      if (latest.to !== null) {
        notes.push(`${name} left at ${formatPlacedAt(latest.to)}.${remain(id)}`);
      } else {
        notes.push(`${name} previously placed here.${remain(id)}`);
      }
    } else if (latest.since_at_least) {
      if (latest.from > windowFrom) {
        notes.push(`${name} here since at least ${formatPlacedAt(latest.from)}.`);
      }
    } else if (latest.from > windowFrom) {
      notes.push(`${name} arrived ${formatPlacedAt(latest.from)}. Earlier readings are excluded.`);
    }
  }
  return notes;
}

export interface UndoMoveState {
  revision: number;
  moved: { device_id: number; from: { site_id: number | null; room_id: number | null } }[];
  destinationLabel: string;
  destinationPath: string;
  deviceNames: string[];
  seq: number;
}

export function MoveUndoBanner({
  undo,
  busy,
  onUndo,
  onDismiss,
  placeHref,
}: {
  undo: UndoMoveState | null;
  busy: boolean;
  onUndo: () => void;
  onDismiss: () => void;
  placeHref: (path: string) => string;
}) {
  const ref = useRef<HTMLDivElement>(null);
  const lastSeq = useRef(0);
  useEffect(() => {
    if (undo && undo.seq > lastSeq.current) {
      lastSeq.current = undo.seq;
      ref.current?.focus({ preventScroll: true });
      ref.current?.scrollIntoView({ block: "nearest" });
    }
  }, [undo]);

  if (!undo) return null;
  const subject =
    undo.deviceNames.length === 1 ? undo.deviceNames[0]! : plural(undo.moved.length, "device");

  return (
    <div id="plc-move-result" ref={ref} tabIndex={-1} className="plc-box plc-move-result" role="status">
      <div className="plc-inline">
        <StatusBadge tone="ok" label="Moved" />
        <span>
          {subject} to{" "}
          <a className="plc-link" href={placeHref(undo.destinationPath)}>
            {undo.destinationLabel}
          </a>
        </span>
      </div>
      <div className="plc-actions">
        <button type="button" className="plc-link-btn" disabled={busy} onClick={onUndo}>
          Undo
        </button>
        <button type="button" className="button button-quiet" onClick={onDismiss}>
          Dismiss
        </button>
      </div>
    </div>
  );
}
