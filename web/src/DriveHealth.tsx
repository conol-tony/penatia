import { useState } from "react";
import type { Device, Point } from "./api";
import { extent } from "./chart";
import {
  type Drive,
  type DriveReason,
  type DriveRowBadgeStatus,
  driveCoverageNote,
  driveRowStatus,
  isMetricStale,
  readDrives,
  sortDrives,
} from "./driveHealth";
import { ago, bytes, dayAndTime } from "./format";
import { type Signal, hostCapabilities } from "./host";
import { useTelemetryWindow } from "./useTelemetryWindow";

const HELP_URL = "https://github.com/conol-tony/penatia/blob/main/docs/disk-health.md";
const SEVEN_DAYS_BUCKETS = 168;
const HOUR_MS = 3_600_000;

interface TrendOption {
  suffix: string;
  label: string;
  unit: string;
  format: (v: number) => string;
  boolMarks?: boolean;
}

const TREND_OPTIONS: TrendOption[] = [
  { suffix: "temperature", label: "Temperature", unit: "°C", format: (v) => `${v.toFixed(1)}\u00a0°C` },
  { suffix: "wear", label: "Wear", unit: "%", format: (v) => `${Math.round(v)}%` },
  {
    suffix: "health",
    label: "SMART pass/fail",
    unit: "",
    format: (v) => (v >= 0.5 ? "Passed" : "Failed"),
    boolMarks: true,
  },
  { suffix: "reallocated", label: "Reallocated", unit: "", format: (v) => String(Math.round(v)) },
  { suffix: "pending", label: "Pending", unit: "", format: (v) => String(Math.round(v)) },
  { suffix: "uncorrectable", label: "Uncorrectable", unit: "", format: (v) => String(Math.round(v)) },
  { suffix: "media-errors", label: "Media errors", unit: "", format: (v) => String(Math.round(v)) },
  { suffix: "power-on-hours", label: "Power-on hours", unit: "h", format: (v) => `${Math.round(v)}\u00a0h` },
  { suffix: "written", label: "Data written", unit: "B", format: (v) => bytes(v) },
];

function reasonText(
  reason: DriveReason | undefined,
  state: Drive["info"]["state"],
  src: Drive["info"]["src"],
  lastChecked: string | null,
): string {
  if (state === "asleep") {
    return lastChecked ? `Asleep · last poll ${lastChecked}` : "Asleep";
  }
  const isLinux = src === "sysfs" || src === "export" || src === "smartctl" || src === "none";
  switch (reason) {
    case "tool-missing":
      return isLinux ? "SMART unavailable · install the exporter" : "SMART unavailable on this account";
    case "tool-incompatible":
      return "SMART unavailable · upgrade smartmontools";
    case "permission":
      return isLinux ? "Permission denied · install the exporter" : "Permission denied on this account";
    case "unsupported":
      return "SMART unsupported on this drive";
    case "timeout":
      return "Drive probe timed out";
    case "export-stale":
      return "SMART export is out of date";
    case "export-mismatch":
      return "SMART export identity mismatch";
    case "invalid":
      return "SMART output unreadable";
    default:
      return "SMART unavailable";
  }
}

function verdictText(d: Drive, now: number): string {
  if (d.stale) return "Last check expired";
  const flags = d.info.flags ?? 0;
  const smartStamp =
    d.info.state === "asleep" && d.health.reportedAt !== null
      ? ` (last read ${ago(d.health.reportedAt, now)})`
      : "";
  if (d.health.value === false || (flags & 0x08) !== 0) return `SMART failed${smartStamp}`;
  if ((flags & 0x10) !== 0) return `SMART prefail threshold${smartStamp}`;
  if (d.criticalWarning.value !== null && (Math.trunc(d.criticalWarning.value) & 0x1d) !== 0) {
    return `NVMe critical warning 0x${Math.trunc(d.criticalWarning.value).toString(16)}`;
  }
  if (d.health.value === true) return `SMART passed${smartStamp}`;
  if (d.info.os === "verified") return "macOS reports Verified";
  if (d.info.os === "failing") return "macOS reports Failing";
  if (d.info.os === "healthy") return "Windows reports Healthy";
  if (d.info.os === "warning") return "Windows reports Warning";
  if (d.info.os === "unhealthy") return "Windows reports Unhealthy";
  if (d.info.state === "asleep") return "Asleep · no SMART reading yet";
  return "No overall result";
}

function infoFlagNotes(flags: number | undefined): string[] {
  if (!flags) return [];
  const notes: string[] = [];
  if ((flags & 0x20) !== 0) notes.push("Attribute threshold reached in the past");
  if ((flags & 0x40) !== 0) notes.push("Device error log has entries");
  if ((flags & 0x80) !== 0) notes.push("Self-test log has errors");
  return notes;
}

function busLabel(bus: Drive["info"]["bus"], kind: Drive["info"]["kind"]): string {
  const busWord: Record<Drive["info"]["bus"], string> = {
    nvme: "NVMe",
    sata: "SATA",
    sas: "SAS",
    usb: "USB",
    mmc: "eMMC",
    virtual: "Virtual",
    other: "Other",
  };
  const kindWord = kind === "ssd" ? "SSD" : kind === "hdd" ? "HDD" : "";
  return kindWord ? `${busWord[bus]} ${kindWord}` : busWord[bus];
}

function backingSummary(d: Drive): string | null {
  const list: string[] = [];
  if (d.info.root) list.push("/");
  list.push(...d.info.mounts);
  if (!list.length) return null;
  const suffix = d.info.more ? ", …" : "";
  return `Backs ${list.join(", ")}${suffix}`;
}

function badgeFor(status: DriveRowBadgeStatus): { glyph: string; text: string; cls: string } {
  switch (status) {
    case "crit":
      return { glyph: "●", text: "Critical", cls: "drive-badge-crit" };
    case "warn":
      return { glyph: "▲", text: "Warning", cls: "drive-badge-warn" };
    case "ok":
      return { glyph: "✓", text: "Healthy", cls: "drive-badge-ok" };
    case "asleep":
      return { glyph: "◔", text: "Asleep", cls: "drive-badge-muted" };
    case "expired":
      return { glyph: "○", text: "Expired", cls: "drive-badge-muted" };
    case "offline":
      return { glyph: "○", text: "Offline", cls: "drive-badge-muted" };
    case "unmeasured":
      return { glyph: "○", text: "Unmeasured", cls: "drive-badge-muted" };
    case "unavailable":
      return { glyph: "○", text: "Limited", cls: "drive-badge-muted" };
  }
}

function SparseTrendSvg({
  points,
  from,
  to,
  option,
}: {
  points: Point[];
  from: number;
  to: number;
  option: TrendOption;
}) {
  const width = 520;
  const height = 84;
  const padL = 8;
  const padR = 8;
  const padT = 10;
  const padB = 18;
  const span = Math.max(1, to - from);
  const xOf = (t: number) => padL + ((t - from) / span) * (width - padL - padR);

  if (option.boolMarks) {
    return (
      <svg
        className="drive-trend-svg"
        viewBox={`0 0 ${width} ${height}`}
        role="img"
        aria-label={`${option.label}, last 7 days`}
      >
        <line
          x1={padL}
          y1={height / 2}
          x2={width - padR}
          y2={height / 2}
          className="drive-trend-axis"
        />
        {points.map((p) => {
          const passed = p.min >= 0.5;
          return (
            <circle
              key={p.t}
              cx={xOf(p.t)}
              cy={passed ? padT + 14 : height - padB - 14}
              r={4}
              className={passed ? "drive-mark-pass" : "drive-mark-fail"}
            >
              <title>
                {dayAndTime(p.t)}: {passed ? "Passed" : "Failed"}
              </title>
            </circle>
          );
        })}
        <text x={padL} y={height - 3} className="drive-trend-label">
          {dayAndTime(from)}
        </text>
        <text x={width - padR} y={height - 3} textAnchor="end" className="drive-trend-label">
          {dayAndTime(to)}
        </text>
      </svg>
    );
  }

  const range = extent(points);
  if (!range) return null;
  const lo = range[0];
  const hi = range[1] === lo ? lo + 1 : range[1];
  const yOf = (v: number) => height - padB - ((v - lo) / (hi - lo)) * (height - padT - padB);

  return (
    <svg
      className="drive-trend-svg"
      viewBox={`0 0 ${width} ${height}`}
      role="img"
      aria-label={`${option.label}, last 7 days`}
    >
      <line x1={padL} y1={height - padB} x2={width - padR} y2={height - padB} className="drive-trend-axis" />
      {points.map((p) => (
        <circle key={p.t} cx={xOf(p.t)} cy={yOf(p.v)} r={3.2} className="drive-trend-dot">
          <title>
            {dayAndTime(p.t)}: {option.format(p.v)}
          </title>
        </circle>
      ))}
      <text x={padL} y={height - 3} className="drive-trend-label">
        {dayAndTime(from)}
      </text>
      <text x={width - padR} y={height - 3} textAnchor="end" className="drive-trend-label">
        {dayAndTime(to)}
      </text>
    </svg>
  );
}

function DriveTrend({
  id,
  deviceId,
  token,
  drive,
}: {
  id: string;
  deviceId: number;
  token: string;
  drive: Drive;
}) {
  const [selected, setSelected] = useState<string>("temperature");
  const option = TREND_OPTIONS.find((o) => o.suffix === selected) ?? TREND_OPTIONS[0]!;
  const capId = `x.host.drive-${drive.id}-${option.suffix}`;

  const telemetry = useTelemetryWindow({
    token,
    deviceId,
    stream: "mini",
    rangeKey: `drive-7d-${drive.id}-${option.suffix}`,
    membershipKey: `4:${capId}`,
    capabilities: [capId],
    buckets: SEVEN_DAYS_BUCKETS,
    bucketMs: HOUR_MS,
    everyMs: 300_000,
    enabled: true,
    hideOnFailure: true,
  });

  const points = telemetry.data?.series.find((s) => s.capability === capId)?.points ?? [];
  const range = extent(points);

  return (
    <div id={id} className="drive-trend">
      <div className="drive-trend-head">
        <div className="chips" role="group" aria-label="Trend metric">
          {TREND_OPTIONS.map((opt) => (
            <button
              key={opt.suffix}
              type="button"
              className="chip"
              aria-pressed={opt.suffix === option.suffix}
              onClick={() => setSelected(opt.suffix)}
            >
              {opt.label}
            </button>
          ))}
        </div>
        <span className="quiet small">7-day hourly history</span>
      </div>
      {telemetry.failed ? (
        <p className="quiet small">History unavailable.</p>
      ) : !telemetry.data ? (
        <p className="quiet small">Loading 7-day history…</p>
      ) : points.length === 0 ? (
        <p className="quiet small">No readings recorded in the last 7 days.</p>
      ) : (
        <>
          <SparseTrendSvg
            points={points}
            from={telemetry.data.from}
            to={telemetry.data.to}
            option={option}
          />
          <p className="quiet small figures">
            {option.boolMarks
              ? `${points.filter((p) => p.min >= 0.5).length} passed · ${points.filter((p) => p.min < 0.5).length} failed (${points.length} hourly buckets)`
              : range &&
                (option.format(range[0]) === option.format(range[1])
                  ? `Steady at ${option.format(range[0])} across ${points.length} hourly buckets`
                  : `min ${option.format(range[0])} · max ${option.format(range[1])} across ${points.length} hourly buckets`)}
          </p>
        </>
      )}
    </div>
  );
}

function DriveRow({
  deviceId,
  token,
  drive,
  status,
  now,
}: {
  deviceId: number;
  token: string;
  drive: Drive;
  status: DriveRowBadgeStatus;
  now: number;
}) {
  const [expanded, setExpanded] = useState(false);
  const backing = backingSummary(drive);
  const lastCheckAge = drive.checkedAt !== null ? ago(drive.checkedAt, now) : null;
  const badge = badgeFor(status);
  const trendId = `drive-trend-${drive.id}`;
  const flagNotes = infoFlagNotes(drive.info.flags);

  const metricStamp = (metric: { reportedAt: number | null }) =>
    drive.info.state === "asleep" && metric.reportedAt !== null
      ? ` (${ago(metric.reportedAt, now)}${isMetricStale(metric, now) ? ", old" : ""})`
      : "";

  const sectorParts: string[] = [];
  if (drive.reallocated.value !== null)
    sectorParts.push(`Realloc ${Math.round(drive.reallocated.value)}${metricStamp(drive.reallocated)}`);
  if (drive.pending.value !== null)
    sectorParts.push(`Pending ${Math.round(drive.pending.value)}${metricStamp(drive.pending)}`);
  if (drive.uncorrectable.value !== null)
    sectorParts.push(`Uncorr ${Math.round(drive.uncorrectable.value)}${metricStamp(drive.uncorrectable)}`);
  if (drive.mediaErrors.value !== null)
    sectorParts.push(`Media ${Math.round(drive.mediaErrors.value)}${metricStamp(drive.mediaErrors)}`);

  const rowClass = status === "crit" || status === "warn" ? `drive-row-${status}` : "drive-row-normal";

  return (
    <article className={`drive-row ${rowClass}`} data-drive-id={drive.id} data-drive-status={status}>
      <div className="drive-row-body">
        <div className="drive-row-main">
          <div className="drive-row-title">
            <span className={`drive-badge ${badge.cls}`}>
              <span aria-hidden="true">{badge.glyph}</span> {badge.text}
            </span>
            <strong>{drive.info.model ?? drive.info.node}</strong>
            {drive.info.sn && <span className="quiet figures">…{drive.info.sn}</span>}
            <span className="quiet small figures">{drive.info.node}</span>
            <span className="quiet small">{busLabel(drive.info.bus, drive.info.kind)}</span>
            {drive.info.cap !== undefined && <span className="quiet small figures">{bytes(drive.info.cap)}</span>}
          </div>
          <div className="drive-row-sub quiet small">
            <span>{verdictText(drive, now)}</span>
            <span>·</span>
            <span>Source: {drive.info.src}</span>
            {lastCheckAge && (
              <>
                <span>·</span>
                <span className="figures">Checked {lastCheckAge}</span>
              </>
            )}
            {backing && (
              <>
                <span>·</span>
                <span className="figures">{backing}</span>
              </>
            )}
          </div>
          {(drive.info.state !== "ok" || drive.info.weak || flagNotes.length > 0) && (
            <div className="drive-row-notes quiet small">
              {drive.info.state !== "ok" && (
                <span>{reasonText(drive.info.reason, drive.info.state, drive.info.src, lastCheckAge)}</span>
              )}
              {drive.info.weak && <span>Identity unavailable · history may mix</span>}
              {flagNotes.map((note) => (
                <span key={note}>{note}</span>
              ))}
            </div>
          )}
        </div>
        <dl className="drive-row-metrics figures">
          <div>
            <dt>Temp</dt>
            <dd>
              {drive.temperature.value !== null
                ? `${drive.temperature.value.toFixed(1)}\u00a0°C${metricStamp(drive.temperature)}`
                : "—"}
            </dd>
          </div>
          <div>
            <dt>Wear</dt>
            <dd>
              {drive.wear.value !== null
                ? `${Math.round(drive.wear.value)}%${metricStamp(drive.wear)}`
                : "—"}
            </dd>
          </div>
          <div>
            <dt>Errors</dt>
            <dd>{sectorParts.length ? sectorParts.join(" · ") : "—"}</dd>
          </div>
          <div>
            <dt>Hours</dt>
            <dd>
              {drive.powerOnHours.value !== null
                ? `${Math.round(drive.powerOnHours.value)}\u00a0h${metricStamp(drive.powerOnHours)}`
                : "—"}
            </dd>
          </div>
          <div>
            <dt>Written</dt>
            <dd>
              {drive.written.value !== null
                ? `${bytes(drive.written.value)}${metricStamp(drive.written)}`
                : "—"}
            </dd>
          </div>
        </dl>
        <button
          type="button"
          className="chip drive-row-toggle"
          aria-expanded={expanded}
          aria-controls={trendId}
          aria-label={`${expanded ? "Hide" : "Show"} 7-day trend for ${drive.info.model ?? drive.info.node}`}
          onClick={() => setExpanded((v) => !v)}
        >
          {expanded ? "Hide trend ▴" : "Trend ▾"}
        </button>
      </div>
      {expanded && <DriveTrend id={trendId} deviceId={deviceId} token={token} drive={drive} />}
    </article>
  );
}

export function DriveHealthSection({
  device,
  token,
  now,
  live,
  signals,
}: {
  device: Device;
  token: string;
  now: number;
  live: boolean;
  signals: readonly Signal[];
}) {
  const caps = hostCapabilities(device);
  const { scan, drives } = readDrives(caps, now);

  // Only render when `drive-scan` exists and is non-null or any drive is present.
  if (!scan && drives.length === 0) return null;

  const ordered = sortDrives(drives, signals, live);
  const coverage = driveCoverageNote(scan, drives);

  return (
    <section className="panel drive-health" aria-label="Disk health">
      <header className="panel-head">
        <div>
          <h2>Disk health</h2>
          {coverage && <p className="quiet small">{coverage}</p>}
        </div>
        <a className="quiet small" href={HELP_URL} target="_blank" rel="noreferrer">
          Setup &amp; permissions
        </a>
      </header>
      {scan?.state === "error" && (
        <p className="notice" role="status">
          The last drive inventory scan failed ({scan.reason ?? "error"}); existing readings were retained.
        </p>
      )}
      {scan?.state === "disabled" ? (
        <p className="quiet small">
          Drive health monitoring is disabled on this agent (<code>PENATIA_DISK_HEALTH=off</code>).
        </p>
      ) : ordered.length === 0 ? (
        <p className="quiet small">
          {scan?.state === "error"
            ? "Drive inventory could not be read on the last sweep."
            : "No physical drives reported."}
        </p>
      ) : (
        <div className="drive-list">
          {ordered.map((d) => (
            <DriveRow
              key={d.id}
              deviceId={device.id}
              token={token}
              drive={d}
              status={driveRowStatus(d, signals, live)}
              now={now}
            />
          ))}
        </div>
      )}
      {scan?.more && (
        <p className="quiet small">
          Some drives were omitted (per-sweep 16-drive or per-instance 32-drive limit reached).
        </p>
      )}
    </section>
  );
}
