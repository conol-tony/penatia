import type { ReactNode } from "react";
import type { Endpoint, Point, Telemetry } from "./api";
import { ClimateChart, type ClimatePointSet } from "./ClimateChart";
import { ago, fixed } from "./format";
import { CAP, asNumber, findCapability } from "./model";
import type { Cursor } from "./TimeChart";
import { type Range, historyStart } from "./Toolbar";

function spread(points: Point[]): { low: number; high: number } | null {
  if (!points.length) return null;
  return {
    low: Math.min(...points.map((p) => p.min)),
    high: Math.max(...points.map((p) => p.max)),
  };
}

const RANGE_WORD: Record<string, string> = { "15m": "15 min", "1h": "Last hour", "6h": "6 hours", "24h": "24 hours" };

/** Label, a large value with a small muted unit, and one secondary line. */
export function Readout(props: {
  tone?: "temperature" | "humidity";
  label: string;
  value: string | null;
  unit: string;
  detail?: ReactNode;
  stale?: boolean;
}) {
  return (
    <div className={`readout${props.tone ? ` readout-${props.tone}` : ""}${props.stale ? " readout-stale" : ""}`}>
      <div className="readout-label">
        {props.tone && <span className={`swatch tone-${props.tone}`} />}
        {props.label}
      </div>
      <div className="readout-value">
        {props.value === null ? <span className="skeleton skeleton-number" /> : <span className="figures">{props.value}</span>}
        <span className={`readout-unit${props.unit === "%" ? " readout-unit-tight" : ""}`}>{props.unit}</span>
      </div>
      <div className="readout-range figures">{props.detail || "\u00a0"}</div>
    </div>
  );
}

const points = (telemetry: Telemetry | undefined, id: string) =>
  telemetry?.series.find((s) => s.capability === id)?.points ?? [];

function window(range: Range, list: Point[], unit: string) {
  const r = spread(list);
  return r ? (
    <>
      <span className="range-word">{RANGE_WORD[range.key]} · </span>min {fixed(r.low)} · max {fixed(r.high)}
      {unit}
    </>
  ) : (
    ""
  );
}

/** The measured room: what is true now. */
export function ClimateNow({ sensor, telemetry, range, now, live }: {
  sensor: Endpoint;
  telemetry: Telemetry | undefined;
  range: Range;
  now: number;
  live: boolean;
}) {
  const temperature = findCapability(sensor, CAP.temperature);
  const humidity = findCapability(sensor, CAP.humidity);
  const pressure = findCapability(sensor, CAP.pressure);
  const readAt = temperature?.reported_at ?? null;
  const t = asNumber(temperature?.value);
  const h = asNumber(humidity?.value);
  const p = asNumber(pressure?.value);
  return (
    <section className="panel climate-now" aria-labelledby="climate-title">
      <header className="panel-head">
        <div>
          <h2 id="climate-title">Room climate</h2>
          <p className="quiet">
            <span className="tag tag-reported">Measured</span>
            {sensor.label}
            {readAt ? `, read ${ago(readAt, now)}` : ""}
          </p>
        </div>
      </header>
      <div className="readouts">
        <Readout
          tone="temperature"
          label="Temperature"
          value={t === null ? null : fixed(t)}
          unit="°C"
          detail={window(range, points(telemetry, CAP.temperature), " °C")}
          stale={!live}
        />
        <Readout
          tone="humidity"
          label="Humidity"
          value={h === null ? null : fixed(h)}
          unit="%"
          detail={window(range, points(telemetry, CAP.humidity), "%")}
          stale={!live}
        />
        {p !== null && (
          <Readout label="Pressure" value={fixed(p)} unit="hPa" detail={window(range, points(telemetry, CAP.pressure), " hPa")} stale={!live} />
        )}
      </div>
    </section>
  );
}

/** How the room got here: the history for the toolbar's range. */
export function ClimateHistory({
  sensor,
  telemetry,
  telemetryFailed,
  range,
  live,
  cursor,
  onCursor,
  lockedAt,
  fetchedAt,
  lockedPartialThrough,
}: {
  sensor: Endpoint;
  telemetry: Telemetry | undefined;
  telemetryFailed: boolean;
  range: Range;
  live: boolean;
  cursor: Cursor | null;
  onCursor: (cursor: Cursor | null) => void;
  lockedAt?: ClimatePointSet | null;
  fetchedAt?: number;
  lockedPartialThrough?: number | null;
}) {
  const nowTemp = asNumber(findCapability(sensor, CAP.temperature)?.value);
  const nowHum = asNumber(findCapability(sensor, CAP.humidity)?.value);
  return (
    <section
      className={`panel climate${!live ? " stale" : ""}${telemetryFailed && telemetry ? " paused-history" : ""}`}
      aria-labelledby="climate-history-title"
    >
      <header className="panel-head">
        <div>
          <h2 id="climate-history-title">Climate history</h2>
          <p className="quiet">Aligned interval averages. Hover, tap or use the arrow keys to inspect a moment.</p>
        </div>
      </header>
      <ClimateChart
        data={telemetry}
        loading={telemetry === undefined && !telemetryFailed}
        rangeName={range.name}
        rangeKey={range.key}
        live={live && !telemetryFailed}
        nowTemp={nowTemp}
        nowHum={nowHum}
        cursor={cursor}
        onCursor={onCursor}
        lockedAt={lockedAt}
        fetchedAt={fetchedAt}
        lockedPartialThrough={lockedPartialThrough}
        historyStart={historyStart(telemetry)}
      />
      {telemetry === undefined && telemetryFailed && (
        <p className="notice notice-inline" role="status">
          The history could not be loaded. Trying again.
        </p>
      )}
    </section>
  );
}
