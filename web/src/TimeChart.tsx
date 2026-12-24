import { type KeyboardEvent, type PointerEvent, type ReactNode, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { Point } from "./api";
import { type XY, band, nearest, polyline, segments, steps, timeTicks } from "./chart";
import { dayAndTime, time, timeWithSeconds } from "./format";
import { useWidth } from "./hooks";

/** One moment shared by every chart on a page. `pinned` survives the pointer leaving. */
export interface Cursor {
  t: number;
  pinned: boolean;
  source: string;
  /** True when the user tapped/clicked a region with no populated bucket. */
  empty?: boolean;
  /** Frozen bucket width when pinned so interval bounds never drift across polls. */
  bucketMs?: number;
}

export interface Window {
  from: number;
  to: number;
  bucketMs: number;
}

export type StrokePattern = "solid" | "long-dash" | "dot";

export interface ChartSeries {
  key: string;
  label: string;
  points: Point[];
  /** Colour token: `s1` … `s6`, or `other`. */
  tone: string;
  form?: "area" | "line" | "step";
  /** 1 is the strongest stroke, 3 the faintest. */
  weight?: 1 | 2 | 3;
  pattern?: StrokePattern;
  dashed?: boolean;
  /** Draw the bucket min–max behind the mean. */
  band?: boolean;
  format: (v: number) => string;
  /** Current live reading for the legend when not inspecting. */
  now?: string;
  /** Frozen point when cursor is pinned so refreshes do not alter the inspected reading. */
  lockedPoint?: Point | null;
}

export interface ValueAxis {
  max: number;
  ticks: number[];
  labels: string[];
}

interface Props {
  id: string;
  /** Accessible name: "CPU busy, last hour". */
  name: string;
  window: Window;
  series: ChartSeries[];
  stacked?: boolean;
  axis: ValueAxis;
  rules?: { value: number; label: string }[];
  height?: number;
  cursor: Cursor | null;
  onCursor: (cursor: Cursor | null) => void;
  /** First reading in this page's history, when it starts inside the window. */
  historyStart: number | null;
  /** "min 14% · avg 41% · max 100%", for the whole window. */
  summary?: ReactNode;
  /** Hide the legend: stacked charts whose breakdown carries the legend. */
  legend?: boolean;
  /** Live vs stale context for labeling the legend ("Now" vs "Last" vs "Avg"). */
  live?: boolean;
}

const MARGIN = { top: 10, right: 12, bottom: 24, left: 64 };

function strokePattern(s: ChartSeries): StrokePattern {
  return s.pattern ?? (s.dashed ? "dot" : "solid");
}

export function TimeChart(props: Props) {
  const { window: w, series, axis, cursor, onCursor, id } = props;
  const frame = useRef<HTMLDivElement>(null);
  const tipRef = useRef<HTMLDivElement>(null);
  const width = useWidth(frame);
  const height = props.height ?? 180;
  const effectiveBucketMs = cursor?.pinned && cursor.bucketMs ? cursor.bucketMs : w.bucketMs;
  const half = effectiveBucketMs / 2;
  const reach = w.bucketMs * 0.75;
  const compact = width > 0 && width < 520;

  const plot = useMemo(() => {
    if (width === 0) return null;
    const left = MARGIN.left;
    const right = Math.max(left + 10, width - MARGIN.right);
    const top = MARGIN.top;
    const bottom = height - MARGIN.bottom;
    const x = (t: number) => left + ((t - w.from) / (w.to - w.from)) * (right - left);
    const y = (v: number) => bottom - (Math.min(Math.max(v, 0), axis.max) / axis.max) * (bottom - top);
    const days = w.to - w.from >= 6 * 3_600_000;
    const times = timeTicks(w.from, w.to, right - left, days ? 96 : 84).map((t, i, all) => {
      const previous = all[i - 1];
      const newDay = previous !== undefined && new Date(previous).getDate() !== new Date(t).getDate();
      return { t, label: days && (i === 0 || newDay) ? dayAndTime(t) : time(t) };
    });
    const stack = new Map<number, number>();
    const drawn = series.map((s) => {
      const runs = segments(s.points, w.bucketMs).map((run) => {
        if (props.stacked) {
          const upper: XY[] = run.map((p) => [x(p.t), y((stack.get(p.t) ?? 0) + p.v)]);
          const lower: XY[] = run.map((p) => [x(p.t), y(stack.get(p.t) ?? 0)]);
          const halfPx = x(w.from + w.bucketMs / 2) - x(w.from);
          return { fill: band(upper, lower, halfPx), line: steps(upper, halfPx), spread: "" };
        }
        const xy: XY[] = run.map((p) => [x(p.t), y(p.v)]);
        const halfPx = x(w.from + w.bucketMs / 2) - x(w.from);
        const line = s.form === "step" ? steps(xy, halfPx) : run.length === 1 ? `M${xy[0]![0] - 1.5},${xy[0]![1]}h3` : polyline(xy);
        const spread = s.band
          ? band(
              run.map((p) => [x(p.t), y(p.max)] as XY),
              run.map((p) => [x(p.t), y(p.min)] as XY),
              s.form === "step" ? halfPx : undefined,
            )
          : "";
        return { line, spread, fill: s.form === "area" ? polyArea(xy, bottom) : "" };
      });
      if (props.stacked) for (const p of s.points) stack.set(p.t, (stack.get(p.t) ?? 0) + p.v);
      return { s, runs };
    });
    return { left, right, top, bottom, x, y, times, drawn };
  }, [width, height, w.from, w.to, w.bucketMs, series, axis.max, props.stacked]);

  const empty = series.every((s) => s.points.length === 0);
  const at = cursor
    ? cursor.empty
      ? series.map(() => null)
      : series.map((s) => (cursor.pinned && s.lockedPoint !== undefined ? s.lockedPoint : nearest(s.points, cursor.t, reach)))
    : null;
  const shown = at?.find((p) => p) ?? null;
  const own = !compact && cursor?.source === id && shown;

  const [tipLeft, setTipLeft] = useState<number | null>(null);
  useLayoutEffect(() => {
    if (!plot || !own || !shown || !tipRef.current) {
      setTipLeft(null);
      return;
    }
    const tipWidth = tipRef.current.offsetWidth || 190;
    const anchorX = plot.x(shown.t);
    const fitsRight = anchorX + 14 + tipWidth <= width - 6;
    const raw = fitsRight ? anchorX + 14 : anchorX - 14 - tipWidth;
    setTipLeft(Math.max(plot.left, Math.min(raw, width - tipWidth - 6)));
  }, [plot, own, shown, width]);

  const pick = (event: PointerEvent<SVGRectElement>, pin: boolean) => {
    const box = event.currentTarget.getBoundingClientRect();
    const ratio = Math.min(1, Math.max(0, (event.clientX - box.left) / box.width));
    const t = w.from + ratio * (w.to - w.from);
    if (pin) {
      const hit = series.map((s) => nearest(s.points, t, reach)).find((p) => p);
      if (hit) {
        onCursor({ t: hit.t, pinned: true, source: id, empty: false, bucketMs: w.bucketMs });
      } else {
        onCursor({ t, pinned: true, source: id, empty: true, bucketMs: w.bucketMs });
      }
      return;
    }
    onCursor({ t, pinned: false, source: id, empty: false, bucketMs: w.bucketMs });
  };
  const move = (event: PointerEvent<SVGRectElement>) => {
    // A drag keeps reading; a pinned cursor otherwise stays where it was put.
    if (cursor?.pinned && event.buttons === 0) return;
    pick(event, event.buttons !== 0 || !!cursor?.pinned);
  };

  // Arrow keys walk bucket by bucket, for people not using a pointer.
  const key = (event: KeyboardEvent<HTMLDivElement>) => {
    const line = series.find((s) => s.points.length)?.points ?? [];
    if (event.key === "Escape") return onCursor(null);
    const step = event.key === "ArrowLeft" ? -1 : event.key === "ArrowRight" ? 1 : 0;
    if (!step || !line.length) return;
    event.preventDefault();
    const current = cursor && !cursor.empty ? line.indexOf(nearest(line, cursor.t, Infinity)!) : line.length;
    const next = Math.min(line.length - 1, Math.max(0, current + step));
    onCursor({ t: line[next]!.t, pinned: true, source: id, empty: false, bucketMs: w.bucketMs });
  };

  const latest = series.map((s) => s.points[s.points.length - 1]);
  const describe =
    `${props.name}.` +
    series
      .map((s, i) => (s.now ? ` ${s.label} ${s.now}.` : latest[i] ? ` ${s.label} ${s.format(latest[i]!.v)}.` : ""))
      .join("") +
    " Use the left and right arrow keys to read values, Escape to return to live.";
  const precise = effectiveBucketMs < 60_000;
  const start = props.historyStart !== null && props.historyStart > w.from + w.bucketMs * 2 ? props.historyStart : null;
  const hasAnyNow = series.some((s) => s.now !== undefined);
  const legendBasis = cursor ? "Avg" : hasAnyNow ? (props.live === false ? "Last" : "Now") : "Last avg";
  const hasSpreadBand = series.some((s) => s.band && s.points.some((p) => p.max > p.min));

  // Position reference-line labels so neither curves nor "History starts" strike through them.
  const placeRule = (rule: { value: number; label: string }) => {
    if (!plot) return null;
    const ry = plot.y(rule.value);
    const labelW = rule.label.length * 7.2 + 10;
    const rightZoneFrom = w.from + (w.to - w.from) * 0.65;
    const leftZoneTo = w.from + (w.to - w.from) * 0.35;
    const crowded = (fromT: number, toT: number) =>
      series.some((s) =>
        s.points.some((p) => p.t >= fromT && p.t <= toT && Math.abs(plot.y(p.v) - ry) < 16),
      );
    const startX = start !== null ? plot.x(start) : null;
    const historyNearRight = startX !== null && plot.right - startX < labelW + 24;
    const putLeft = !historyNearRight && startX === null && crowded(rightZoneFrom, w.to) && !crowded(w.from, leftZoneTo);
    const below = ry < plot.top + 16;
    const textY = below ? ry + 13 : ry - 5;
    const x = putLeft ? plot.left + 6 : plot.right - 6;
    const anchor: "start" | "end" = putLeft ? "start" : "end";
    const bgX = putLeft ? x - 4 : x - labelW + 4;
    return { ry, x, textY, anchor, bgX, bgY: textY - 11, bgW: labelW };
  };

  return (
    <div className="timechart">
      {props.legend !== false && (
        <div className="legend-row">
          <ul className="legend">
            {series.map((s, i) => {
              const p = at?.[i];
              const pat = strokePattern(s);
              const value = cursor
                ? p
                  ? s.format(p.v)
                  : "–"
                : (s.now ?? (latest[i] ? s.format(latest[i]!.v) : "–"));
              return (
                <li key={s.key} className={`w${s.weight ?? 1}`}>
                  <span className={`swatch tone-${s.tone} swatch-${pat}`} />
                  <span>{s.label}</span>
                  <b className="figures">{value}</b>
                </li>
              );
            })}
          </ul>
          <span className="legend-basis quiet">{legendBasis}</span>
        </div>
      )}
      <div
        className="chart"
        ref={frame}
        style={{ height }}
        tabIndex={0}
        role="group"
        aria-label={describe}
        onKeyDown={key}
      >
        {plot && (
          <svg width={width} height={height} aria-hidden="true">
            {start !== null && (
              <g className="no-history">
                <rect x={plot.left} y={plot.top} width={Math.max(0, plot.x(start) - plot.left)} height={plot.bottom - plot.top} />
                {plot.x(start) - plot.left > 120 && (
                  <text
                    x={plot.x(start) - 6}
                    y={
                      props.rules?.some((r) => plot.y(r.value) < plot.top + 16) && plot.right - plot.x(start) < 150
                        ? plot.top + 28
                        : plot.top + 13
                    }
                    textAnchor="end"
                  >
                    History starts {time(start)}
                  </text>
                )}
              </g>
            )}
            {axis.ticks.map((tick, i) => (
              <g key={tick}>
                <line className={i === 0 ? "grid grid-base" : "grid"} x1={plot.left} x2={plot.right} y1={plot.y(tick)} y2={plot.y(tick)} />
                {!empty && (
                  <text className="tick" x={plot.left - 8} y={plot.y(tick)} dy="0.32em" textAnchor="end">
                    {axis.labels[i]}
                  </text>
                )}
              </g>
            ))}
            {plot.times.map(({ t, label }) => (
              <g key={t}>
                <line className="grid-time" x1={plot.x(t)} x2={plot.x(t)} y1={plot.bottom} y2={plot.bottom + 4} />
                <text className="tick" x={plot.x(t)} y={plot.bottom + 17} textAnchor="middle">
                  {label}
                </text>
              </g>
            ))}
            <g className="curves">
              {plot.drawn.map(({ s, runs }) => {
                const pat = strokePattern(s);
                return runs.map((run, i) => (
                  <g key={`${s.key}${i}`} className={`tone-${s.tone} w${s.weight ?? 1}`}>
                    {run.spread && <path d={run.spread} className="spread" />}
                    {run.fill && <path d={run.fill} className={props.stacked ? "stacked" : "fill"} />}
                    <path d={run.line} className={`line pat-${pat}`} />
                  </g>
                ));
              })}
            </g>
            {!empty &&
              props.rules?.map((rule) => {
                const placed = placeRule(rule);
                if (!placed) return null;
                return (
                  <g key={rule.label} className="rule">
                    <line x1={plot.left} x2={plot.right} y1={placed.ry} y2={placed.ry} />
                    <rect className="rule-bg" x={placed.bgX} y={placed.bgY} width={placed.bgW} height={14} rx={3} />
                    <text x={placed.x} y={placed.textY} textAnchor={placed.anchor}>
                      {rule.label}
                    </text>
                  </g>
                );
              })}
            {shown && shown.t >= w.from && shown.t <= w.to && (
              <g>
                <line className="crosshair" x1={plot.x(shown.t)} x2={plot.x(shown.t)} y1={plot.top} y2={plot.bottom} />
                {!props.stacked &&
                  at!.map(
                    (p, i) =>
                      p && <circle key={i} className={`marker tone-${series[i]!.tone}`} cx={plot.x(p.t)} cy={plot.y(p.v)} r="3.5" />,
                  )}
              </g>
            )}
            <rect
              className="hit"
              x={plot.left}
              y={plot.top}
              width={Math.max(0, plot.right - plot.left)}
              height={Math.max(0, plot.bottom - plot.top)}
              onPointerMove={move}
              onPointerDown={(event) => pick(event, true)}
              onPointerLeave={() => {
                if (!cursor?.pinned) onCursor(null);
              }}
            />
          </svg>
        )}
        {plot && own && shown && at && (
          <div
            ref={tipRef}
            className="tooltip"
            style={{ left: tipLeft ?? Math.max(plot.left, Math.min(plot.x(shown.t) + 14, width - 200)) }}
          >
            <div className="tooltip-time">
              {(precise ? timeWithSeconds : time)(shown.t - half)}–{(precise ? timeWithSeconds : time)(shown.t + half)}
            </div>
            {series.map((s, i) => {
              const p = at[i];
              return (
                <div className="tooltip-row" key={s.key}>
                  <span className={`swatch tone-${s.tone} swatch-${strokePattern(s)}`} />
                  <span>{s.label}</span>
                  <b>{p ? s.format(p.v) : "–"}</b>
                  {p && p.n > 1 && p.max > p.min && (
                    <span className="tooltip-range">
                      {s.format(p.min)}–{s.format(p.max)}
                    </span>
                  )}
                </div>
              );
            })}
            <div className="tooltip-note">
              Average of {shown.n} {shown.n === 1 ? "reading" : "readings"}
              {series.some((s, i) => s.band && at[i] && at[i]!.max > at[i]!.min) ? ", with min–max range" : ""}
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
      {(props.summary || hasSpreadBand) && (
        <p className="chart-summary figures">
          {props.summary}
          {props.summary && hasSpreadBand && " · "}
          {hasSpreadBand && "Shaded band: interval min–max"}
        </p>
      )}
    </div>
  );
}

function polyArea(xy: XY[], bottom: number): string {
  if (xy.length < 2) return "";
  const first = xy[0]!;
  const last = xy[xy.length - 1]!;
  return `${polyline(xy)}L${last[0].toFixed(1)},${bottom}L${first[0].toFixed(1)},${bottom}Z`;
}

/** A 1-hour trace on a fixed scale, for summaries. Carries its own duration caption. */
export function MiniTrend({
  points,
  window: w,
  max,
  tone,
  form,
  caption,
}: {
  points: Point[];
  window: Window;
  max: number;
  tone: string;
  form?: "line" | "step";
  caption?: string;
}) {
  const frame = useRef<HTMLDivElement>(null);
  const width = useWidth(frame);
  const height = 28;
  const x = (t: number) => ((t - w.from) / (w.to - w.from)) * width;
  const y = (v: number) => height - 1 - (Math.min(Math.max(v, 0), max) / (max || 1)) * (height - 3);
  const runs = width ? segments(points, w.bucketMs).map((run) => run.map((p) => [x(p.t), y(p.v)] as XY)) : [];
  const halfPx = (w.bucketMs / (w.to - w.from)) * width * 0.5;
  const spanMs = points.length >= 2 ? points[points.length - 1]!.t - points[0]!.t : 0;
  const note = points.length === 0 || (spanMs < 10 * 60_000 && w.to - w.from >= 30 * 60_000) ? "collecting" : caption;
  return (
    <div className={`minitrend tone-${tone}`} ref={frame} aria-hidden="true">
      <svg width={width} height={height}>
        <line className="grid-base" x1={0} x2={width} y1={height - 0.5} y2={height - 0.5} />
        {runs.map((xy, i) => (
          <g key={i}>
            {form !== "step" && <path className="fill" d={polyArea(xy, height)} />}
            <path
              className="line"
              d={
                form === "step"
                  ? steps(xy, halfPx)
                  : xy.length === 1
                    ? `M${xy[0]![0] - 1.5},${xy[0]![1]}h3`
                    : polyline(xy)
              }
            />
          </g>
        ))}
      </svg>
      {note && <span className="minitrend-caption figures">{note}</span>}
    </div>
  );
}
