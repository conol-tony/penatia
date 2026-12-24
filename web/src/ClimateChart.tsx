import { type KeyboardEvent, type PointerEvent, useMemo, useRef, useState } from "react";
import type { Point, Telemetry } from "./api";
import { type XY, alignedAxis, band, curve, extent, nearest, segments, timeTicks } from "./chart";
import { dayAndTime, fixed, time } from "./format";
import { useWidth } from "./hooks";
import { CAP } from "./model";
import { type Cursor, formatBucketSpan } from "./TimeChart";

const MARGIN_TOP = { top: 10, right: 12, bottom: 10, left: 60 };
const MARGIN_BOTTOM = { top: 10, right: 12, bottom: 26, left: 60 };
const TAP_SLOP_PX = 10;

export interface ClimatePointSet {
  t: Point | null;
  h: Point | null;
  p: Point | null;
}

interface Props {
  data: Telemetry | undefined;
  /** Nothing has loaded for this range yet. */
  loading: boolean;
  /** Shown in the accessible name: "last hour". */
  rangeName: string;
  /** Changes when the range does, so the curves draw in again. */
  rangeKey: string;
  /** The readings are current: mark the newest point. */
  live: boolean;
  /** Live readings from the room sensor so strip legends match Room climate when not inspecting. */
  nowTemp?: number | null;
  nowHum?: number | null;
  cursor: Cursor | null;
  onCursor: (cursor: Cursor | null) => void;
  /** Frozen points for a pinned cursor so refreshes never drift the inspected interval. */
  lockedAt?: ClimatePointSet | null;
  /** When telemetry was fetched, for qualifying unfinished open intervals. */
  fetchedAt?: number;
  lockedPartialThrough?: number | null;
  historyStart: number | null;
}

function pointsOf(data: Telemetry | undefined, capability: string): Point[] {
  return data?.series.find((series) => series.capability === capability)?.points ?? [];
}

function spreadText(points: Point[], unit: string): string {
  const r = extent(points);
  if (!r) return "";
  return `min ${fixed(r[0])} · max ${fixed(r[1])}${unit}`;
}

interface TouchGesture {
  id: number;
  x: number;
  y: number;
  box: DOMRect;
  source: string;
  moved: boolean;
  scrolling: boolean;
}

export function ClimateChart({
  data,
  loading,
  rangeName,
  rangeKey,
  live,
  nowTemp,
  nowHum,
  cursor,
  onCursor,
  lockedAt,
  fetchedAt,
  lockedPartialThrough,
  historyStart,
}: Props) {
  const frame = useRef<HTMLDivElement>(null);
  const touchRef = useRef<TouchGesture | null>(null);
  const width = useWidth(frame);
  const narrow = width > 0 && width < 520;
  const topHeight = narrow ? 112 : 132;
  const bottomHeight = narrow ? 132 : 154;

  const temperature = pointsOf(data, CAP.temperature);
  const humidity = pointsOf(data, CAP.humidity);
  const pressure = pointsOf(data, CAP.pressure);

  const plot = useMemo(() => {
    if (!data || width === 0) return null;
    const left = MARGIN_TOP.left;
    const right = Math.max(left + 10, width - MARGIN_TOP.right);
    const x = (t: number) => left + ((t - data.from) / (data.to - data.from)) * (right - left);

    const tRange = extent(temperature) ?? [26, 28];
    const hRange = extent(humidity) ?? [50, 60];
    // At least 0.5 °C and 2 % per gridline: a quiet room draws a quiet line.
    const tAxis = alignedAxis(tRange[0], tRange[1], 0.5, 3);
    const hAxis = alignedAxis(hRange[0], hRange[1], 2, 3);

    const tTop = MARGIN_TOP.top;
    const tBottom = topHeight - MARGIN_TOP.bottom;
    const yT = (v: number) => tBottom - ((v - tAxis.lo) / (tAxis.hi - tAxis.lo)) * (tBottom - tTop);

    const hTop = MARGIN_BOTTOM.top;
    const hBottom = bottomHeight - MARGIN_BOTTOM.bottom;
    const yH = (v: number) => hBottom - ((v - hAxis.lo) / (hAxis.hi - hAxis.lo)) * (hBottom - hTop);

    const paths = (points: Point[], scale: (v: number) => number) =>
      segments(points, data.bucket_ms).map((run) => {
        const xy: XY[] = run.map((p) => [x(p.t), scale(p.v)]);
        const hasSpread = run.some((p) => p.max > p.min);
        const spread = hasSpread
          ? band(
              run.map((p) => [x(p.t), scale(p.max)] as XY),
              run.map((p) => [x(p.t), scale(p.min)] as XY),
            )
          : "";
        return { line: curve(xy), spread, single: xy.length === 1 ? xy[0]! : null };
      });

    const days = data.to - data.from >= 6 * 3_600_000;
    const times = timeTicks(data.from, data.to, right - left, days ? 96 : 84).map((t, i, all) => {
      const previous = all[i - 1];
      const newDay = previous !== undefined && new Date(previous).getDate() !== new Date(t).getDate();
      return { t, label: days && (i === 0 || newDay) ? dayAndTime(t) : time(t) };
    });

    return {
      left,
      right,
      tTop,
      tBottom,
      hTop,
      hBottom,
      x,
      yT,
      yH,
      tAxis,
      hAxis,
      times,
      temperature: paths(temperature, yT),
      humidity: paths(humidity, yH),
    };
  }, [data, width, topHeight, bottomHeight, temperature, humidity]);

  const empty = !!data && temperature.length === 0 && humidity.length === 0;
  const effectiveBucketMs = cursor?.pinned && cursor.bucketMs ? cursor.bucketMs : (data?.bucket_ms ?? 30_000);
  const reach = data ? data.bucket_ms * 0.75 : 0;
  const at: ClimatePointSet | null =
    cursor === null
      ? null
      : cursor.empty
        ? { t: null, h: null, p: null }
        : cursor.pinned && lockedAt
          ? lockedAt
          : {
              t: nearest(temperature, cursor.t, reach),
              h: nearest(humidity, cursor.t, reach),
              p: nearest(pressure, cursor.t, reach),
            };
  const shown = at && (at.t ?? at.h);
  const showDesktopTooltip = !!plot && !!data && !!shown && !!at && !cursor?.pinned;
  const tipPos = (() => {
    if (!showDesktopTooltip || !plot || !shown) return null;
    const anchorX = plot.x(shown.t);
    const gap = 12;
    const tipMax = 215;
    const top = cursor?.source === "humidity" ? topHeight + 36 : 28;
    if (anchorX + gap + tipMax <= width - 6) {
      return { top, left: Math.max(plot.left, anchorX + gap), maxWidth: Math.max(140, Math.min(tipMax, width - anchorX - gap - 6)) };
    }
    return { top, right: Math.max(6, width - anchorX + gap), maxWidth: Math.max(140, Math.min(tipMax, anchorX - plot.left - gap)) };
  })();

  const commitAt = (clientX: number, box: DOMRect, pin: boolean, source: string) => {
    if (!plot || !data) return;
    const ratio = Math.min(1, Math.max(0, (clientX - box.left) / box.width));
    const t = data.from + ratio * (data.to - data.from);
    if (pin) {
      const hit = nearest(temperature, t, reach) ?? nearest(humidity, t, reach);
      if (hit) {
        onCursor({ t: hit.t, pinned: true, source, empty: false, bucketMs: data.bucket_ms, pinnedAt: performance.now() });
      } else {
        onCursor({ t, pinned: true, source, empty: true, bucketMs: data.bucket_ms, pinnedAt: performance.now() });
      }
      return;
    }
    onCursor({ t, pinned: false, source, empty: false, bucketMs: data.bucket_ms });
  };

  const onDown = (event: PointerEvent<SVGRectElement>, source: string) => {
    const box = event.currentTarget.getBoundingClientRect();
    if (event.pointerType === "touch" || event.pointerType === "pen") {
      touchRef.current = { id: event.pointerId, x: event.clientX, y: event.clientY, box, source, moved: false, scrolling: false };
      return;
    }
    commitAt(event.clientX, box, true, source);
  };

  const onMove = (event: PointerEvent<SVGRectElement>, source: string) => {
    if (event.pointerType === "touch" || event.pointerType === "pen") {
      const g = touchRef.current;
      if (!g || g.id !== event.pointerId) return;
      const dx = event.clientX - g.x;
      const dy = event.clientY - g.y;
      if (Math.hypot(dx, dy) > TAP_SLOP_PX) {
        g.moved = true;
        if (Math.abs(dy) >= Math.abs(dx)) g.scrolling = true;
      }
      return;
    }
    if (cursor?.pinned && event.buttons === 0) return;
    commitAt(event.clientX, event.currentTarget.getBoundingClientRect(), event.buttons !== 0 || !!cursor?.pinned, source);
  };

  const onUp = (event: PointerEvent<SVGRectElement>) => {
    const g = touchRef.current;
    if (!g || g.id !== event.pointerId) return;
    touchRef.current = null;
    if (g.scrolling || g.moved) return;
    event.preventDefault();
    commitAt(g.x, g.box, true, g.source);
  };

  const onCancel = (event: PointerEvent<SVGRectElement>) => {
    if (touchRef.current?.id === event.pointerId) touchRef.current = null;
  };

  // Arrow keys walk bucket by bucket along the readings, for people not using a pointer.
  const key = (event: KeyboardEvent<HTMLDivElement>) => {
    const line = temperature.length ? temperature : humidity;
    if (!line.length || !data) return;
    if (event.key === "Escape") return onCursor(null);
    const step = event.key === "ArrowLeft" ? -1 : event.key === "ArrowRight" ? 1 : 0;
    if (!step) return;
    event.preventDefault();
    const current = cursor === null || cursor.empty ? line.length : line.findIndex((p) => p === nearest(line, cursor.t, Infinity));
    const next = Math.min(line.length - 1, Math.max(0, current + step));
    onCursor({ t: line[next]!.t, pinned: true, source: "climate", empty: false, bucketMs: data.bucket_ms, pinnedAt: performance.now() });
  };

  const latestT = temperature[temperature.length - 1];
  const latestH = humidity[humidity.length - 1];
  const label =
    `Temperature and humidity, ${rangeName}.` +
    (nowTemp !== null && nowTemp !== undefined
      ? ` Temperature ${fixed(nowTemp)} degrees Celsius.`
      : latestT
        ? ` Temperature ${fixed(latestT.v)} degrees Celsius.`
        : "") +
    (nowHum !== null && nowHum !== undefined
      ? ` Humidity ${fixed(nowHum)} percent.`
      : latestH
        ? ` Humidity ${fixed(latestH.v)} percent.`
        : "") +
    " Use the left and right arrow keys to read values, Escape to return to live.";
  const start = data && historyStart !== null && historyStart > data.from + data.bucket_ms * 2 ? historyStart : null;

  const displayT = cursor ? (at?.t ? `${fixed(at.t.v)}\u00a0°C` : "–") : nowTemp !== null && nowTemp !== undefined ? `${fixed(nowTemp)}\u00a0°C` : latestT ? `${fixed(latestT.v)}\u00a0°C` : "–";
  const displayH = cursor ? (at?.h ? `${fixed(at.h.v)}%` : "–") : nowHum !== null && nowHum !== undefined ? `${fixed(nowHum)}%` : latestH ? `${fixed(latestH.v)}%` : "–";
  const basis = cursor ? "Avg" : nowTemp !== undefined || nowHum !== undefined ? (live ? "Now" : "Last") : "Last avg";
  const partialThrough = cursor?.pinned && lockedPartialThrough !== undefined ? lockedPartialThrough : fetchedAt;
  const tipInterval = shown ? formatBucketSpan(shown.t, effectiveBucketMs, partialThrough) : null;

  return (
    <div
      className="chart climate-strips"
      ref={frame}
      tabIndex={0}
      role="group"
      aria-label={label}
      onKeyDown={key}
    >
      {loading && <div className="chart-skeleton" style={{ height: topHeight + bottomHeight + 48 }} aria-hidden="true" />}

      <div className="strip">
        <div className="strip-head">
          <span className="strip-title">
            <span className="swatch swatch-temperature" />
            Temperature
            <b className="figures">{displayT}</b>
            <span className="legend-basis quiet">{basis}</span>
          </span>
          <span className="quiet small figures">
            {cursor && at?.t && at.t.n > 1 && at.t.max > at.t.min
              ? `${fixed(at.t.min)}–${fixed(at.t.max)}\u00a0°C`
              : spreadText(temperature, "\u00a0°C")}
          </span>
        </div>
        <div className="strip-plot" data-chart-id="temperature" style={{ height: topHeight }}>
          {plot && data && (
            <svg width={width} height={topHeight} aria-hidden="true">
              {start !== null && (
                <g className="no-history">
                  <rect
                    x={plot.left}
                    y={plot.tTop}
                    width={Math.max(0, plot.x(start) - plot.left)}
                    height={plot.tBottom - plot.tTop}
                  />
                  {plot.x(start) - plot.left > 120 && (
                    <text x={plot.x(start) - 6} y={plot.tTop + 13} textAnchor="end">
                      History starts {time(start)}
                    </text>
                  )}
                </g>
              )}
              {plot.tAxis.ticks.map((tick, i) => (
                <g key={tick}>
                  <line
                    className={i === 0 ? "grid grid-base" : "grid"}
                    x1={plot.left}
                    x2={plot.right}
                    y1={plot.yT(tick)}
                    y2={plot.yT(tick)}
                  />
                  {!empty && (
                    <text className="tick tick-temperature" x={plot.left - 8} y={plot.yT(tick)} dy="0.32em" textAnchor="end">
                      {tick.toFixed(plot.tAxis.step < 1 ? 1 : 0)} °C
                    </text>
                  )}
                </g>
              ))}
              <g key={`t-${rangeKey}`} className="curves">
                {plot.temperature.map((run, i) => (
                  <g key={`t${i}`} className="tone-temperature">
                    {run.spread && <path d={run.spread} className="spread" />}
                    <path d={run.line} className="line line-temperature" />
                    {run.single && <circle cx={run.single[0]} cy={run.single[1]} r="2" className="dot-temperature" />}
                  </g>
                ))}
              </g>
              {live && !shown && latestT && (
                <circle className="now now-temperature" cx={plot.x(latestT.t)} cy={plot.yT(latestT.v)} r="3" />
              )}
              {shown && shown.t >= data.from && shown.t <= data.to && (
                <g>
                  <line className="crosshair" x1={plot.x(shown.t)} x2={plot.x(shown.t)} y1={plot.tTop} y2={plot.tBottom} />
                  {at.t && <circle className="marker dot-temperature" cx={plot.x(at.t.t)} cy={plot.yT(at.t.v)} r="4" />}
                </g>
              )}
              <rect
                className="hit"
                x={plot.left}
                y={plot.tTop}
                width={Math.max(0, plot.right - plot.left)}
                height={Math.max(0, plot.tBottom - plot.tTop)}
                onPointerDown={(e) => onDown(e, "temperature")}
                onPointerMove={(e) => onMove(e, "temperature")}
                onPointerUp={onUp}
                onPointerCancel={onCancel}
                onPointerLeave={() => {
                  if (!cursor?.pinned) onCursor(null);
                }}
              />
            </svg>
          )}
        </div>
      </div>

      <div className="strip">
        <div className="strip-head">
          <span className="strip-title">
            <span className="swatch swatch-humidity" />
            Humidity
            <b className="figures">{displayH}</b>
            <span className="legend-basis quiet">{basis}</span>
          </span>
          <span className="quiet small figures">
            {cursor && at?.h && at.h.n > 1 && at.h.max > at.h.min
              ? `${fixed(at.h.min)}–${fixed(at.h.max)}%`
              : spreadText(humidity, "%")}
          </span>
        </div>
        <div className="strip-plot" data-chart-id="humidity" style={{ height: bottomHeight }}>
          {plot && data && (
            <svg width={width} height={bottomHeight} aria-hidden="true">
              {start !== null && (
                <g className="no-history">
                  <rect
                    x={plot.left}
                    y={plot.hTop}
                    width={Math.max(0, plot.x(start) - plot.left)}
                    height={plot.hBottom - plot.hTop}
                  />
                </g>
              )}
              {plot.hAxis.ticks.map((tick, i) => (
                <g key={tick}>
                  <line
                    className={i === 0 ? "grid grid-base" : "grid"}
                    x1={plot.left}
                    x2={plot.right}
                    y1={plot.yH(tick)}
                    y2={plot.yH(tick)}
                  />
                  {!empty && (
                    <text className="tick tick-humidity" x={plot.left - 8} y={plot.yH(tick)} dy="0.32em" textAnchor="end">
                      {tick.toFixed(plot.hAxis.step < 1 ? 1 : 0)}%
                    </text>
                  )}
                </g>
              ))}
              {plot.times.map(({ t, label: tickLabel }) => (
                <g key={t}>
                  <line className="grid-time" x1={plot.x(t)} x2={plot.x(t)} y1={plot.hBottom} y2={plot.hBottom + 4} />
                  <text className="tick" x={plot.x(t)} y={plot.hBottom + 18} textAnchor="middle">
                    {tickLabel}
                  </text>
                </g>
              ))}
              <g key={`h-${rangeKey}`} className="curves">
                {plot.humidity.map((run, i) => (
                  <g key={`h${i}`} className="tone-humidity">
                    {run.spread && <path d={run.spread} className="spread" />}
                    <path d={run.line} className="line line-humidity" />
                    {run.single && <circle cx={run.single[0]} cy={run.single[1]} r="2" className="dot-humidity" />}
                  </g>
                ))}
              </g>
              {live && !shown && latestH && (
                <circle className="now now-humidity" cx={plot.x(latestH.t)} cy={plot.yH(latestH.v)} r="3" />
              )}
              {shown && shown.t >= data.from && shown.t <= data.to && (
                <g>
                  <line className="crosshair" x1={plot.x(shown.t)} x2={plot.x(shown.t)} y1={plot.hTop} y2={plot.hBottom} />
                  {at.h && <circle className="marker dot-humidity" cx={plot.x(at.h.t)} cy={plot.yH(at.h.v)} r="4" />}
                </g>
              )}
              <rect
                className="hit"
                x={plot.left}
                y={plot.hTop}
                width={Math.max(0, plot.right - plot.left)}
                height={Math.max(0, plot.hBottom - plot.hTop)}
                onPointerDown={(e) => onDown(e, "humidity")}
                onPointerMove={(e) => onMove(e, "humidity")}
                onPointerUp={onUp}
                onPointerCancel={onCancel}
                onPointerLeave={() => {
                  if (!cursor?.pinned) onCursor(null);
                }}
              />
            </svg>
          )}
        </div>
      </div>

      {showDesktopTooltip && plot && data && shown && at && tipInterval && tipPos && (
        <div className="tooltip" style={tipPos} role="status">
          <div className="tooltip-time">{tipInterval.span}</div>
          {tipInterval.partial && <div className="tooltip-partial">{tipInterval.partial}</div>}
          <div className="tooltip-row">
            <span className="swatch swatch-temperature" />
            <span>Temperature</span>
            <b>{at.t ? `${fixed(at.t.v)}\u00a0°C` : "–"}</b>
            {at.t && at.t.n > 1 && at.t.max > at.t.min && (
              <span className="tooltip-range">
                {`${fixed(at.t.min)}–${fixed(at.t.max)}\u00a0°C`}
              </span>
            )}
          </div>
          <div className="tooltip-row">
            <span className="swatch swatch-humidity" />
            <span>Humidity</span>
            <b>{at.h ? `${fixed(at.h.v)}%` : "–"}</b>
            {at.h && at.h.n > 1 && at.h.max > at.h.min && (
              <span className="tooltip-range">
                {`${fixed(at.h.min)}–${fixed(at.h.max)}%`}
              </span>
            )}
          </div>
          {at.p && (
            <div className="tooltip-row tooltip-quiet">
              <span className="swatch swatch-pressure" />
              <span>Pressure</span>
              <b>{`${fixed(at.p.v)}\u00a0hPa`}</b>
            </div>
          )}
          <div className="tooltip-note">
            {at.t && at.h && at.t.n !== at.h.n
              ? `Temperature: ${at.t.n} · Humidity: ${at.h.n} readings`
              : `Average of ${shown.n} ${shown.n === 1 ? "reading" : "readings"}`}
          </div>
        </div>
      )}

      {empty && (
        <div className="chart-empty">
          <p>No readings in this range.</p>
          <p className="quiet">Try a longer time range.</p>
        </div>
      )}
    </div>
  );
}

/** A slim line for a third quantity that does not need an axis of its own. */
export function Sparkline({ points, from, to, bucketMs, inspect }: {
  points: Point[];
  from: number;
  to: number;
  bucketMs: number;
  inspect?: (point: Point | null) => void;
}) {
  const frame = useRef<HTMLDivElement>(null);
  const width = useWidth(frame);
  const height = inspect ? 56 : 34;
  const [cursor, setCursor] = useState<Point | null>(null);
  const x = (t: number) => ((t - from) / (to - from)) * width;
  const select = (point: Point | null) => {
    setCursor(point);
    inspect?.(point);
  };
  const range = extent(points);
  let paths: string[] = [];
  let y = (_: number) => 0;
  if (range && width > 0) {
    const pad = Math.max(0.4, (range[1] - range[0]) * 0.2);
    const lo = range[0] - pad;
    const hi = range[1] + pad;
    y = (v) => height - 3 - ((v - lo) / (hi - lo)) * (height - 6);
    paths = segments(points, bucketMs).map((run) => {
      const path = curve(run.map((p) => [x(p.t), y(p.v)]));
      return run.length === 1 ? path + "h0.1" : path;
    });
  }
  return (
    <div className="sparkline" ref={frame} aria-hidden="true">
      <svg
        width={width}
        height={height}
        onPointerMove={inspect && ((event) => {
          const offset = event.clientX - event.currentTarget.getBoundingClientRect().left;
          select(nearest(points, from + (offset / width) * (to - from), bucketMs * 0.75));
        })}
        onPointerLeave={inspect && (() => select(null))}
      >
        {inspect && points.map((p) => p.max > p.min && (
          <line key={p.t} x1={x(p.t)} x2={x(p.t)} y1={y(p.min)} y2={y(p.max)} className="spread" />
        ))}
        {cursor && <circle cx={x(cursor.t)} cy={y(cursor.v)} r="3" fill="currentColor" />}
        {paths.map((d, i) => (
          <path key={i} d={d} className="line line-pressure" />
        ))}
      </svg>
    </div>
  );
}
