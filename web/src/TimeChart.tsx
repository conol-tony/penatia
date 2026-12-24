import { type KeyboardEvent, type PointerEvent, type ReactNode, useMemo, useRef } from "react";
import type { Point } from "./api";
import { type XY, band, nearest, polyline, segments, steps, timeTicks } from "./chart";
import { dayAndTime, time, timeWithSeconds } from "./format";
import { useWidth } from "./hooks";

/** One moment shared by every chart on a page. `pinned` survives the pointer leaving. */
export interface Cursor {
  t: number;
  pinned: boolean;
  source: string;
}

export interface Window {
  from: number;
  to: number;
  bucketMs: number;
}

export interface ChartSeries {
  key: string;
  label: string;
  points: Point[];
  /** Colour token: `s1` … `s6`, or `other`. */
  tone: string;
  form?: "area" | "line" | "step";
  /** 1 is the strongest stroke, 3 the faintest. */
  weight?: 1 | 2 | 3;
  dashed?: boolean;
  /** Draw the bucket min–max behind the mean. */
  band?: boolean;
  format: (v: number) => string;
  /** The current reading, for the legend when nothing is inspected. */
  now?: string;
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
  /** Hide the legend: one-series charts whose title already names it. */
  legend?: boolean;
}

const MARGIN = { top: 10, right: 12, bottom: 24, left: 64 };

export function TimeChart(props: Props) {
  const { window: w, series, axis, cursor, onCursor, id } = props;
  const frame = useRef<HTMLDivElement>(null);
  const width = useWidth(frame);
  const height = props.height ?? 180;
  const half = w.bucketMs / 2;
  const reach = w.bucketMs * 0.75;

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
          const halfPx = x(w.from + half) - x(w.from);
          return { fill: band(upper, lower, halfPx), line: steps(upper, halfPx), spread: "" };
        }
        const xy: XY[] = run.map((p) => [x(p.t), y(p.v)]);
        const halfPx = x(w.from + half) - x(w.from);
        const line = s.form === "step" ? steps(xy, halfPx) : run.length === 1 ? `M${xy[0]![0] - 1.5},${xy[0]![1]}h3` : polyline(xy);
        const spread = s.band
          ? band(run.map((p) => [x(p.t), y(p.max)] as XY), run.map((p) => [x(p.t), y(p.min)] as XY), s.form === "step" ? halfPx : undefined)
          : "";
        return { line, spread, fill: s.form === "area" ? polyArea(xy, bottom) : "" };
      });
      if (props.stacked) for (const p of s.points) stack.set(p.t, (stack.get(p.t) ?? 0) + p.v);
      return { s, runs };
    });
    return { left, right, top, bottom, x, y, times, drawn };
  }, [width, height, w.from, w.to, w.bucketMs, series, axis.max, props.stacked, half]);

  const empty = series.every((s) => s.points.length === 0);
  const at = cursor ? series.map((s) => nearest(s.points, cursor.t, reach)) : null;
  const shown = at?.find((p) => p) ?? null;
  const own = cursor?.source === id && shown;

  const pick = (event: PointerEvent<SVGRectElement>, pin: boolean) => {
    const box = event.currentTarget.getBoundingClientRect();
    const ratio = Math.min(1, Math.max(0, (event.clientX - box.left) / box.width));
    onCursor({ t: w.from + ratio * (w.to - w.from), pinned: pin, source: id });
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
    const current = cursor ? line.indexOf(nearest(line, cursor.t, Infinity)!) : line.length;
    const next = Math.min(line.length - 1, Math.max(0, current + step));
    onCursor({ t: line[next]!.t, pinned: true, source: id });
  };

  const latest = series.map((s) => s.points[s.points.length - 1]);
  const describe =
    `${props.name}.` +
    series
      .map((s, i) => (latest[i] ? ` ${s.label} ${s.now ?? s.format(latest[i]!.v)}.` : ""))
      .join("") +
    " Use the left and right arrow keys to read values, Escape to return to live.";
  const precise = w.bucketMs < 60_000;
  const start = props.historyStart !== null && props.historyStart > w.from + w.bucketMs * 2 ? props.historyStart : null;

  return (
    <div className="timechart">
      {props.legend !== false && (
        <ul className="legend">
          {series.map((s, i) => {
            const p = at?.[i];
            const value = cursor ? (p ? s.format(p.v) : "–") : (s.now ?? (latest[i] ? s.format(latest[i]!.v) : "–"));
            return (
              <li key={s.key} className={`w${s.weight ?? 1}`}>
                <span className={`swatch tone-${s.tone}${s.dashed ? " swatch-dashed" : ""}`} />
                <span>{s.label}</span>
                <b className="figures">{value}</b>
              </li>
            );
          })}
        </ul>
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
                <text
                  x={plot.x(start) - 6}
                  y={
                    props.rules?.some((r) => plot.y(r.value) < plot.top + 14) && plot.right - plot.x(start) < 130
                      ? plot.top + 26
                      : plot.top + 13
                  }
                  textAnchor="end"
                >
                  {plot.x(start) - plot.left > 120 ? `History starts ${time(start)}` : ""}
                </text>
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
              {plot.drawn.map(({ s, runs }) =>
                runs.map((run, i) => (
                  <g key={`${s.key}${i}`} className={`tone-${s.tone} w${s.weight ?? 1}`}>
                    {run.spread && <path d={run.spread} className="spread" />}
                    {run.fill && <path d={run.fill} className={props.stacked ? "stacked" : "fill"} />}
                    <path d={run.line} className={`line${s.dashed ? " dashed" : ""}`} />
                  </g>
                )),
              )}
            </g>
            {!empty &&
              props.rules?.map((rule) => {
                const ry = plot.y(rule.value);
                const below = ry < plot.top + 14;
                return (
                  <g key={rule.label} className="rule">
                    <line x1={plot.left} x2={plot.right} y1={ry} y2={ry} />
                    <text x={plot.right - 4} y={below ? ry + 13 : ry - 5} textAnchor="end">
                      {rule.label}
                    </text>
                  </g>
                );
              })}
            {shown && (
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
          <div className={`tooltip ${plot.x(shown.t) > width * 0.58 ? "tooltip-left" : ""}`} style={{ left: plot.x(shown.t) }}>
            <div className="tooltip-time">
              {(precise ? timeWithSeconds : time)(shown.t - half)}–{(precise ? timeWithSeconds : time)(shown.t + half)}
            </div>
            {series.map((s, i) => {
              const p = at[i];
              return (
                <div className="tooltip-row" key={s.key}>
                  <span className={`swatch tone-${s.tone}`} />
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
              {series.some((s, i) => s.band && at[i] && at[i]!.max > at[i]!.min) ? ", with range" : ""}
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
      {props.summary && <p className="chart-summary figures">{props.summary}</p>}
    </div>
  );
}

function polyArea(xy: XY[], bottom: number): string {
  if (xy.length < 2) return "";
  const first = xy[0]!;
  const last = xy[xy.length - 1]!;
  return `${polyline(xy)}L${last[0].toFixed(1)},${bottom}L${first[0].toFixed(1)},${bottom}Z`;
}

/** A 1-hour trace on a fixed scale, for summaries. The numbers next to it carry the meaning. */
export function MiniTrend({ points, window: w, max, tone, form }: {
  points: Point[];
  window: Window;
  max: number;
  tone: string;
  form?: "line" | "step";
}) {
  const frame = useRef<HTMLDivElement>(null);
  const width = useWidth(frame);
  const height = 32;
  const x = (t: number) => ((t - w.from) / (w.to - w.from)) * width;
  const y = (v: number) => height - 1 - (Math.min(Math.max(v, 0), max) / (max || 1)) * (height - 3);
  const runs = width ? segments(points, w.bucketMs).map((run) => run.map((p) => [x(p.t), y(p.v)] as XY)) : [];
  const halfPx = (w.bucketMs / (w.to - w.from)) * width * 0.5;
  return (
    <div className={`minitrend tone-${tone}`} ref={frame} aria-hidden="true">
      <svg width={width} height={height}>
        <line className="grid-base" x1={0} x2={width} y1={height - 0.5} y2={height - 0.5} />
        {runs.map((xy, i) => (
          <g key={i}>
            {form !== "step" && <path className="fill" d={polyArea(xy, height)} />}
            <path className="line" d={form === "step" ? steps(xy, halfPx) : xy.length === 1 ? `M${xy[0]![0] - 1.5},${xy[0]![1]}h3` : polyline(xy)} />
          </g>
        ))}
      </svg>
    </div>
  );
}
