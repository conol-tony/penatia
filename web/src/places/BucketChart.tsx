import { useEffect, useId, useMemo, useRef, useState } from "react";
import { formatMetricNumber, type PlaceHours } from "./metrics";
import {
  describeBucketSpan,
  emptyBucketLabel,
  formatBucketAverageLabel,
  formatBucketMaximumLabel,
  formatClock,
  type BucketPointEntry,
  type PlaceBucketDevice,
} from "./placeModel";
import { Swatch } from "./ui";

export type BucketLoadState = "loading" | "error" | "loaded";

export interface ChartSeriesItem {
  key: string;
  label: string;
  legendLabel?: string;
  color: string;
  unit: string | null;
  comparable: boolean;
  dev: PlaceBucketDevice;
  byBucket: ReadonlyMap<number, BucketPointEntry>;
}

/** The one loading / failed notice for bucket readings, shared by the chart and the history panels. */
export function BucketLoadNotice({
  state,
  label,
  onRetry,
}: {
  state: "loading" | "error";
  label?: string;
  onRetry: () => void;
}) {
  if (state === "loading") {
    return (
      <div className="plc-chart-state" data-state="loading" role="status">
        <p className="quiet small">Loading {label ? `${label} ` : ""}readings…</p>
      </div>
    );
  }
  return (
    <div className="plc-chart-state" data-state="error" role="alert">
      <p className="plc-err">Readings could not be loaded.</p>
      <button type="button" className="button" onClick={onRetry}>
        Retry
      </button>
    </div>
  );
}

/**
 * Shared bucket-average chart with diagonal gap hatching, keyboard inspection,
 * hover/focus tooltip, accessible bucket table, and honest loading/error/empty states.
 */
export function BucketChart({
  state,
  onRetry,
  ariaLabel,
  tableAriaLabel,
  hours,
  bucketCount,
  bucketMs,
  windowFrom,
  now,
  yMin,
  yMax,
  yAxisUnit,
  plotSeries,
  tableSeries,
  legendPrefix,
  footNote,
  autoOpenTableWhenEmpty = false,
  height = 220,
  padL = 48,
  onInspectBucket,
}: {
  state: BucketLoadState;
  onRetry: () => void;
  ariaLabel: string;
  tableAriaLabel: string;
  hours: PlaceHours;
  bucketCount: number;
  bucketMs: number;
  windowFrom: number;
  now: number;
  yMin: number;
  yMax: number;
  yAxisUnit: string | null;
  plotSeries: readonly ChartSeriesItem[];
  tableSeries: readonly ChartSeriesItem[];
  legendPrefix?: { color: string; label: string }[];
  footNote: string;
  autoOpenTableWhenEmpty?: boolean;
  height?: number;
  padL?: number;
  onInspectBucket: (bucketIndex: number) => void;
}) {
  const uid = useId().replace(/:/g, "");
  const hatchId = `plc-hatch-${uid}`;
  const [activeBucket, setActiveBucket] = useState<number | null>(null);
  const wrapRef = useRef<HTMLDivElement>(null);
  const [measuredWidth, setMeasuredWidth] = useState(640);

  useEffect(() => {
    const el = wrapRef.current;
    if (!el || typeof ResizeObserver === "undefined") return;
    const update = () => {
      const w = el.clientWidth;
      if (w > 0) setMeasuredWidth(Math.max(280, Math.min(760, Math.round(w))));
    };
    update();
    const ro = new ResizeObserver(update);
    ro.observe(el);
    return () => ro.disconnect();
  }, [state]);

  const W = measuredWidth;
  const H = height;
  const padR = 14;
  const padT = 14;
  const padB = 28;
  const plotW = W - padL - padR;
  const plotH = H - padT - padB;
  const slotW = plotW / Math.max(1, bucketCount);
  const xAt = (idx: number) => padL + ((idx + 0.5) / Math.max(1, bucketCount)) * plotW;
  const yAt = (v: number) => padT + plotH - ((Math.max(yMin, Math.min(yMax, v)) - yMin) / (yMax - yMin || 1)) * plotH;

  const hasAnyPoints = useMemo(
    () => plotSeries.some((s) => s.byBucket.size > 0),
    [plotSeries],
  );

  const activeBucketInfo = useMemo(() => {
    if (activeBucket === null || state !== "loaded") return null;
    const bStart = windowFrom + activeBucket * bucketMs;
    const bEnd = bStart + bucketMs;
    return tableSeries.map((s) => {
      const pt = s.byBucket.get(activeBucket);
      if (pt) {
        const span = describeBucketSpan(bStart, bEnd, now, s.dev.visits, formatClock);
        return {
          series: s,
          hasData: true as const,
          avgText: formatMetricNumber(pt.avg, s.unit, "capability"),
          maxText: formatMetricNumber(pt.max, s.unit, "capability"),
          avgLabel: formatBucketAverageLabel(span, pt.n),
          maxLabel: formatBucketMaximumLabel(span, pt.peakAt, formatClock),
        };
      }
      return {
        series: s,
        hasData: false as const,
        emptyReason: emptyBucketLabel(bStart, bEnd, s.dev.visits, s.dev.unknown),
      };
    });
  }, [activeBucket, state, windowFrom, bucketMs, tableSeries, now]);

  if (state !== "loaded") return <BucketLoadNotice state={state} onRetry={onRetry} />;

  const formatTickValue = (val: number): string => {
    const rounded = Math.round(val * 10) / 10;
    const text = Number.isInteger(rounded) ? String(rounded) : rounded.toFixed(1);
    if (!yAxisUnit) return text;
    return yAxisUnit === "%" ? `${text}%` : `${text}\u00a0${yAxisUnit}`;
  };

  return (
    <div data-state="loaded">
      <div className="plc-legend">
        {legendPrefix
          ? legendPrefix.map((item) => (
              <span key={item.label}>
                <Swatch color={item.color} />
                {item.label}
              </span>
            ))
          : plotSeries.map((s) => (
              <span key={s.key}>
                <Swatch color={s.color} />
                {s.legendLabel ?? `${s.label} (bucket average)`}
              </span>
            ))}
        <span>
          <Swatch hatched /> Gap / outside / unknown
        </span>
      </div>

      <div className="plc-chart-wrap" ref={wrapRef}>
        <svg
          tabIndex={0}
          role="application"
          aria-label={ariaLabel}
          viewBox={`0 0 ${W} ${H}`}
          onPointerLeave={() => setActiveBucket(null)}
          onKeyDown={(e) => {
            const cur = activeBucket ?? bucketCount - 1;
            if (e.key === "ArrowLeft") {
              e.preventDefault();
              setActiveBucket(Math.max(0, cur - 1));
            } else if (e.key === "ArrowRight") {
              e.preventDefault();
              setActiveBucket(Math.min(bucketCount - 1, cur + 1));
            } else if (e.key === "Home") {
              e.preventDefault();
              setActiveBucket(0);
            } else if (e.key === "End") {
              e.preventDefault();
              setActiveBucket(bucketCount - 1);
            } else if (e.key === "Escape") {
              setActiveBucket(null);
            } else if (e.key === "Enter" || e.key === " ") {
              e.preventDefault();
              onInspectBucket(cur);
            }
          }}
        >
          <defs>
            <pattern
              id={hatchId}
              width="6"
              height="6"
              patternUnits="userSpaceOnUse"
              patternTransform="rotate(40)"
            >
              <path d="M0 0V6" stroke="var(--muted)" strokeOpacity=".22" strokeWidth="2" />
            </pattern>
          </defs>

          {[0, 0.25, 0.5, 0.75, 1].map((frac) => {
            const val = yMin + (yMax - yMin) * frac;
            const y = yAt(val);
            return (
              <g key={frac}>
                <line
                  x1={padL}
                  x2={W - padR}
                  y1={y}
                  y2={y}
                  stroke="var(--line-soft)"
                  strokeDasharray={frac === 0 ? undefined : "3 3"}
                />
                <text x={padL - 8} y={y + 4} textAnchor="end">
                  {formatTickValue(val)}
                </text>
              </g>
            );
          })}

          {Array.from({ length: bucketCount }, (_, idx) => {
            const anyHere = plotSeries.some((s) => s.byBucket.has(idx));
            if (anyHere) return null;
            return (
              <rect
                key={`gap-${idx}`}
                x={padL + idx * slotW}
                y={padT}
                width={slotW}
                height={plotH}
                fill={`url(#${hatchId})`}
              />
            );
          })}

          {plotSeries.map((s) => {
            const segments: string[] = [];
            const dots: { cx: number; cy: number; idx: number }[] = [];
            let seg = "";
            for (let idx = 0; idx < bucketCount; idx++) {
              const pt = s.byBucket.get(idx);
              if (!pt) {
                if (seg) {
                  segments.push(seg);
                  seg = "";
                }
                continue;
              }
              const cx = xAt(idx);
              const cy = yAt(pt.avg);
              seg += `${seg ? "L" : "M"}${cx.toFixed(1)},${cy.toFixed(1)}`;
              if (!s.byBucket.has(idx - 1) || !s.byBucket.has(idx + 1) || idx === bucketCount - 1) {
                dots.push({ cx, cy, idx });
              }
            }
            if (seg) segments.push(seg);
            return (
              <g key={s.key}>
                {segments.map((d, si) => (
                  <path
                    key={si}
                    d={d}
                    fill="none"
                    stroke={s.color}
                    strokeWidth="2.2"
                    strokeLinecap="round"
                    strokeLinejoin="round"
                  />
                ))}
                {dots.map((pt) => (
                  <circle
                    key={pt.idx}
                    cx={pt.cx}
                    cy={pt.cy}
                    r={3.5}
                    fill={s.color}
                    stroke="var(--surface)"
                    strokeWidth="1.5"
                  />
                ))}
              </g>
            );
          })}

          {activeBucket !== null && (
            <line
              x1={xAt(activeBucket)}
              x2={xAt(activeBucket)}
              y1={padT}
              y2={padT + plotH}
              stroke="var(--muted)"
              strokeDasharray="3 3"
            />
          )}

          {Array.from({ length: bucketCount }, (_, idx) => {
            const step =
              hours === 1
                ? W < 420
                  ? 4
                  : 3
                : W < 420
                  ? 8
                  : 6;
            if (idx % step !== 0 && idx !== bucketCount - 1) return null;
            return (
              <text key={`tick-${idx}`} x={xAt(idx)} y={H - 6} textAnchor="middle">
                {formatClock(windowFrom + idx * bucketMs)}
              </text>
            );
          })}

          {Array.from({ length: bucketCount }, (_, idx) => (
            <rect
              key={`hit-${idx}`}
              x={padL + idx * slotW}
              y={padT}
              width={slotW}
              height={plotH}
              fill="transparent"
              data-bucket-index={idx}
              onPointerMove={() => setActiveBucket(idx)}
              onClick={() => onInspectBucket(idx)}
            />
          ))}
        </svg>

        {activeBucket !== null && activeBucketInfo && (
          <div className="plc-chart-tooltip" role="status" aria-live="polite">
            {activeBucketInfo.map((row) => (
              <div key={row.series.key} className="plc-between">
                <span className="plc-inline">
                  <Swatch color={row.series.color} />
                  <strong>{row.series.label}</strong>
                </span>
                {row.hasData ? (
                  <span className="figures small">
                    <strong>{row.avgText}</strong> ({row.avgLabel}) · max <strong>{row.maxText}</strong> ({row.maxLabel})
                    {!row.series.comparable && " · different unit, not compared"}
                  </span>
                ) : (
                  <span className="quiet small">{row.emptyReason}</span>
                )}
              </div>
            ))}
          </div>
        )}

        <div className="plc-chart-foot">
          <span>{footNote}</span>
          <details className="plc-table-disclosure" open={autoOpenTableWhenEmpty && !hasAnyPoints}>
            <summary>View as table</summary>
            <div className="plc-table-region">
              <table className="plc-data-table" aria-label={tableAriaLabel}>
                <thead>
                  <tr>
                    <th scope="col">Bucket</th>
                    {tableSeries.map((s) => (
                      <th scope="col" key={s.key}>
                        {s.label} (Average during / Maximum during)
                      </th>
                    ))}
                  </tr>
                </thead>
                <tbody>
                  {Array.from({ length: bucketCount }, (_, idx) => {
                    const bStart = windowFrom + idx * bucketMs;
                    const bEnd = bStart + bucketMs;
                    const partial = bEnd > now && bStart < now;
                    return (
                      <tr key={idx}>
                        <td>
                          <button
                            type="button"
                            className="plc-link-btn"
                            onClick={() => onInspectBucket(idx)}
                          >
                            {formatClock(bStart)}–{formatClock(bEnd)}
                            {partial ? ` (until ${formatClock(now)})` : ""}
                          </button>
                        </td>
                        {tableSeries.map((s) => {
                          const pt = s.byBucket.get(idx);
                          if (!pt) {
                            return (
                              <td key={s.key} className="quiet">
                                {emptyBucketLabel(bStart, bEnd, s.dev.visits, s.dev.unknown)}
                              </td>
                            );
                          }
                          const span = describeBucketSpan(bStart, bEnd, now, s.dev.visits, formatClock);
                          return (
                            <td key={s.key} className="figures">
                              <div>
                                <strong>{formatMetricNumber(pt.avg, s.unit, "capability")}</strong> ·{" "}
                                {formatBucketAverageLabel(span, pt.n)}
                              </div>
                              <div className="quiet">
                                {formatMetricNumber(pt.max, s.unit, "capability")} ·{" "}
                                {formatBucketMaximumLabel(span, pt.peakAt, formatClock)}
                                {!s.comparable && " · different unit, not compared"}
                              </div>
                            </td>
                          );
                        })}
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          </details>
        </div>
      </div>
    </div>
  );
}
