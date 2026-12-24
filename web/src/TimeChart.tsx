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
  /** True when the user tapped/clicked a region with no populated bucket. */
  empty?: boolean;
  /** Frozen bucket width when pinned so interval bounds never drift across polls. */
  bucketMs?: number;
  /** Timestamp when a pin was committed, to ignore synthetic post-tap clicks on newly mounted controls. */
  pinnedAt?: number;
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
  /** Draw a soft translucent area under a non-stacked step series. */
  fill?: boolean;
  /** 1 is the strongest stroke, 3 the faintest. */
  weight?: 1 | 2 | 3;
  pattern?: StrokePattern;
  dashed?: boolean;
  /** In a stacked chart, draw this series from zero instead of on the stack. */
  overlay?: boolean;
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
  /** When the current telemetry payload was fetched, used to qualify unfinished open buckets. */
  fetchedAt?: number;
  /** Frozen partial-through timestamp when pinned on an unfinished bucket. */
  lockedPartialThrough?: number | null;
  /** Quiet inline note inside the plot when observed data is all zero (not missing history). */
  zeroNote?: string;
  /** Replaces "No readings in this range" when the chart has no points. */
  emptyNote?: { head: string; detail: string };
}

const MARGIN = { top: 10, right: 12, bottom: 24, left: 64 };
const TAP_SLOP_PX = 10;

function strokePattern(s: ChartSeries): StrokePattern {
  return s.pattern ?? (s.dashed ? "dot" : "solid");
}

export function formatBucketSpan(
  midpoint: number,
  bucketMs: number,
  partialThrough?: number | null,
): { span: string; partial: string | null } {
  const half = bucketMs / 2;
  const start = midpoint - half;
  const end = midpoint + half;
  const fmt = bucketMs < 60_000 ? timeWithSeconds : time;
  const span = `${fmt(start)}–${fmt(end)}`;
  if (partialThrough !== null && partialThrough !== undefined && end > partialThrough + 1000) {
    return { span, partial: `Partial · through ${timeWithSeconds(partialThrough)}` };
  }
  return { span, partial: null };
}

interface TouchGesture {
  id: number;
  x: number;
  y: number;
  box: DOMRect;
  moved: boolean;
  scrolling: boolean;
}

export function TimeChart(props: Props) {
  const { window: w, series, axis, cursor, onCursor, id } = props;
  const frame = useRef<HTMLDivElement>(null);
  const touchRef = useRef<TouchGesture | null>(null);
  const width = useWidth(frame);
  const height = props.height ?? 180;
  const effectiveBucketMs = cursor?.pinned && cursor.bucketMs ? cursor.bucketMs : w.bucketMs;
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
      const onStack = props.stacked && !s.overlay;
      const runs = segments(s.points, w.bucketMs).map((run) => {
        if (onStack) {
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
        const fill =
          s.form === "area"
            ? polyArea(xy, bottom)
            : s.form === "step" && s.fill
              ? band(
                  xy,
                  xy.map(([px]) => [px, bottom] as XY),
                  halfPx,
                )
              : "";
        return { line, spread, fill };
      });
      if (onStack) for (const p of s.points) stack.set(p.t, (stack.get(p.t) ?? 0) + p.v);
      return { s, runs };
    });
    return { left, right, top, bottom, x, y, times, drawn };
  }, [width, height, w.from, w.to, w.bucketMs, series, axis.max, props.stacked]);

  const empty = series.every((s) => s.points.length === 0);
  const at = cursor
    ? series.map((s) =>
        cursor.pinned && s.lockedPoint !== undefined ? s.lockedPoint : cursor.empty ? null : nearest(s.points, cursor.t, reach),
      )
    : null;
  const shown = at?.find((p) => p) ?? null;
  const own = cursor?.source === id && !cursor.pinned && shown;
  const tipPos = (() => {
    if (!plot || !own || !shown) return null;
    const anchorX = plot.x(shown.t);
    const gap = 12;
    const tipMax = 215;
    if (anchorX + gap + tipMax <= width - 6) {
      return { left: Math.max(plot.left, anchorX + gap), maxWidth: Math.max(140, Math.min(tipMax, width - anchorX - gap - 6)) };
    }
    return { right: Math.max(6, width - anchorX + gap), maxWidth: Math.max(140, Math.min(tipMax, anchorX - plot.left - gap)) };
  })();

  const commitAt = (clientX: number, box: DOMRect, pin: boolean) => {
    const ratio = Math.min(1, Math.max(0, (clientX - box.left) / box.width));
    const t = w.from + ratio * (w.to - w.from);
    if (pin) {
      const hit = series.map((s) => nearest(s.points, t, reach)).find((p) => p);
      if (hit) {
        onCursor({ t: hit.t, pinned: true, source: id, empty: false, bucketMs: w.bucketMs, pinnedAt: performance.now() });
      } else {
        // Pin the bucket itself, clamped inside the window so every series and scope can be read at the same interval.
        const count = Math.max(1, Math.round((w.to - w.from) / w.bucketMs));
        const idx = Math.min(count - 1, Math.max(0, Math.floor((t - w.from) / w.bucketMs)));
        const bucket = w.from + (idx + 0.5) * w.bucketMs;
        onCursor({ t: bucket, pinned: true, source: id, empty: true, bucketMs: w.bucketMs, pinnedAt: performance.now() });
      }
      return;
    }
    onCursor({ t, pinned: false, source: id, empty: false, bucketMs: w.bucketMs });
  };

  const onDown = (event: PointerEvent<SVGRectElement>) => {
    const box = event.currentTarget.getBoundingClientRect();
    if (event.pointerType === "touch" || event.pointerType === "pen") {
      // Wait for pointerup to confirm a tap vs vertical scroll, preventing accidental unpin on newly mounted controls.
      touchRef.current = { id: event.pointerId, x: event.clientX, y: event.clientY, box, moved: false, scrolling: false };
      return;
    }
    commitAt(event.clientX, box, true);
  };

  const onMove = (event: PointerEvent<SVGRectElement>) => {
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
    // Mouse hover/drag: a pinned cursor stays unless mouse button is held.
    if (cursor?.pinned && event.buttons === 0) return;
    commitAt(event.clientX, event.currentTarget.getBoundingClientRect(), event.buttons !== 0 || !!cursor?.pinned);
  };

  const onUp = (event: PointerEvent<SVGRectElement>) => {
    const g = touchRef.current;
    if (!g || g.id !== event.pointerId) return;
    touchRef.current = null;
    if (g.scrolling || g.moved) return;
    event.preventDefault();
    commitAt(g.x, g.box, true);
  };

  const onCancel = (event: PointerEvent<SVGRectElement>) => {
    if (touchRef.current?.id === event.pointerId) touchRef.current = null;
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
    onCursor({ t: line[next]!.t, pinned: true, source: id, empty: false, bucketMs: w.bucketMs, pinnedAt: performance.now() });
  };

  const latest = series.map((s) => s.points[s.points.length - 1]);
  const describe =
    `${props.name}.` +
    series
      .map((s, i) => (s.now ? ` ${s.label} ${s.now}.` : latest[i] ? ` ${s.label} ${s.format(latest[i]!.v)}.` : ""))
      .join("") +
    " Use the left and right arrow keys to read values, Escape to return to live.";
  const start = props.historyStart !== null && props.historyStart > w.from + w.bucketMs * 2 ? props.historyStart : null;
  const hasAnyNow = series.some((s) => s.now !== undefined);
  const legendBasis = cursor ? "Avg" : hasAnyNow ? (props.live === false ? "Last" : "Now") : "Last avg";
  const hasSpreadBand = series.some((s) => s.band && s.points.some((p) => p.max > p.min));
  const partialThrough = cursor?.pinned && props.lockedPartialThrough !== undefined ? props.lockedPartialThrough : props.fetchedAt;
  const tipInterval = shown ? formatBucketSpan(shown.t, effectiveBucketMs, partialThrough) : null;
  const tipSampleNote = (() => {
    if (!shown || !at) return "";
    const present = series.map((s, i) => ({ s, p: at[i] })).filter((x): x is { s: ChartSeries; p: Point } => !!x.p);
    const distinct = new Set(present.map((x) => x.p.n));
    if (distinct.size <= 1) {
      return `Average of ${shown.n} ${shown.n === 1 ? "reading" : "readings"}`;
    }
    return `${present.map((x) => `${x.s.label}: ${x.p.n}`).join(" · ")} readings`;
  })();
  const startTextY = (() => {
    if (!plot) return 23;
    let y = plot.top + 13;
    if (!empty && props.rules) {
      for (const rule of props.rules) {
        const ry = plot.y(rule.value);
        if (ry >= plot.top - 2 && ry <= y + 6) {
          y = Math.min(plot.bottom - 6, Math.round(ry) + 14);
        }
      }
    }
    return y;
  })();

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
            {!empty &&
              props.rules?.map((rule) => (
                <li key={rule.label} className="rule-key">
                  <span className="swatch swatch-rule" aria-hidden="true" />
                  <span className="figures">{rule.label}</span>
                </li>
              ))}
          </ul>
          <span className="legend-basis quiet">{legendBasis}</span>
        </div>
      )}
      <div
        className="chart"
        data-chart-id={id}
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
                  <text x={plot.x(start) - 6} y={startTextY} textAnchor="end">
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
              props.rules?.map((rule) => (
                <g key={rule.label} className="rule">
                  <line x1={plot.left} x2={plot.right} y1={plot.y(rule.value)} y2={plot.y(rule.value)} />
                </g>
              ))}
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
              onPointerDown={onDown}
              onPointerMove={onMove}
              onPointerUp={onUp}
              onPointerCancel={onCancel}
              onPointerLeave={() => {
                if (!cursor?.pinned) onCursor(null);
              }}
            />
          </svg>
        )}
        {plot && own && shown && at && tipInterval && tipPos && (
          <div className="tooltip" style={tipPos}>
            <div className="tooltip-time">{tipInterval.span}</div>
            {tipInterval.partial && <div className="tooltip-partial">{tipInterval.partial}</div>}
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
            <div className="tooltip-note">{tipSampleNote}</div>
          </div>
        )}
        {empty ? (
          <div className="chart-empty">
            <p>{props.emptyNote?.head ?? "No readings in this range."}</p>
            <p className="quiet">{props.emptyNote?.detail ?? "Try a longer time range."}</p>
          </div>
        ) : (
          props.zeroNote && (
            <div className="chart-zero-note quiet small" aria-live="polite">
              {props.zeroNote}
            </div>
          )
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

function clampedSteps(xy: XY[], half: number, lo: number, hi: number): string {
  return xy
    .map(([x, y], i) => {
      const x0 = Math.max(lo, Math.min(hi, x - half));
      const x1 = Math.max(lo, Math.min(hi, x + half));
      return `${i ? "L" : "M"}${x0.toFixed(1)},${y.toFixed(1)}H${x1.toFixed(1)}`;
    })
    .join("");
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
  const x = (t: number) => Math.max(0, Math.min(width, ((t - w.from) / (w.to - w.from)) * width));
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
                  ? clampedSteps(xy, halfPx, 0, width)
                  : xy.length === 1
                    ? `M${Math.max(0, xy[0]![0] - 1.5)},${xy[0]![1]}h3`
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
