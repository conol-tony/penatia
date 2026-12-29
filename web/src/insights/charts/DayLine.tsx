// Hand-built accessible line chart (Today pace, Activity CI pass rate, Wealth trend).
// Lines break cleanly at every null; gaps are hatched and never interpolated.

import { type ReactNode, useId, useRef, useState } from "react";
import { useWidth } from "../../hooks";
import { spokenText } from "../money";
import { EmptyState, Swatch, TableDisclosure } from "../ui";
import { niceTicks, regularTicks } from "./scale";

export interface LineSeries {
  id: string;
  name: string;
  color: string;
  values: readonly (number | null)[];
  dashed?: boolean;
  endDot?: boolean;
}

export function DayLine({
  name,
  basis,
  labels,
  axisLabels,
  series,
  formatValue,
  formatAxis,
  fixedGrid,
  tickIndices,
  zero = false,
  fillFirst = false,
  gapHatch = true,
  hatchIndices,
  manualDotIndices,
  height = 220,
  note,
  pointNote,
  emptyTitle = "No observations",
  emptyDescription = "No values are available for these days.",
}: {
  name: string;
  basis: string;
  labels: readonly string[];
  axisLabels: readonly string[];
  series: readonly LineSeries[];
  formatValue: (v: number | null, s: LineSeries, k: number) => string;
  formatAxis: (v: number) => string;
  fixedGrid?: readonly number[];
  tickIndices?: readonly number[];
  zero?: boolean;
  fillFirst?: boolean;
  gapHatch?: boolean;
  /** Optional explicit set of indices to hatch as uncovered (M5: distinguishes uncovered days from covered 0-run days). */
  hatchIndices?: ReadonlySet<number>;
  manualDotIndices?: ReadonlySet<number>;
  height?: number;
  note?: ReactNode;
  pointNote?: (k: number) => string;
  emptyTitle?: string;
  emptyDescription?: string;
}) {
  const uid = useId().replace(/[^a-zA-Z0-9_-]/g, "");
  const wrapRef = useRef<HTMLDivElement | null>(null);
  const measuredW = useWidth(wrapRef);
  const [inspectIdx, setInspectIdx] = useState<number | null>(null);
  const [isTouchReadout, setIsTouchReadout] = useState(false);

  const n = labels.length;
  const allNums = series.flatMap((s) => s.values.filter((v): v is number => v !== null && Number.isFinite(v)));
  const hasAny = allNums.length > 0;

  const W = measuredW > 140 ? measuredW : 640;
  const H = W < 500 ? Math.min(height, 192) : height;

  const grid =
    fixedGrid ??
    niceTicks(
      zero ? Math.min(0, ...allNums) : Math.min(...allNums),
      Math.max(0, ...allNums),
      false,
    );
  const tickTexts = grid.map((v) => formatAxis(v));
  const maxTickChars = Math.max(...tickTexts.map((t) => t.length), 3);
  const padL = Math.min(110, maxTickChars * 7.6 + 16);
  const padR = 12;
  const padT = 12;
  const padB = 27;
  const plotW = Math.max(40, W - padL - padR);
  const dx = n > 1 ? plotW / (n - 1) : plotW;
  const x = (k: number) => padL + k * dx;
  const gLo = grid[0] ?? 0;
  const gHi = grid[grid.length - 1] ?? 1;
  const gSpan = gHi - gLo || 1;
  const y = (v: number) => H - padB - ((v - gLo) / gSpan) * (H - padB - padT);

  const xTicks =
    tickIndices && tickIndices.length > 0
      ? tickIndices.filter((k) => k >= 0 && k < n)
      : regularTicks(n, dx, (k) => (axisLabels[k]?.length ?? 4) * 7.2);

  // Filter overlapping custom ticks while keeping first and last
  const visibleXTicks: number[] = [];
  let lastRight = -1;
  for (let j = 0; j < xTicks.length; j++) {
    const k = xTicks[j]!;
    const isFirst = j === 0;
    const isLast = j === xTicks.length - 1;
    const wLabel = (axisLabels[k]?.length ?? 4) * 7.2;
    const xk = x(k);
    if (!isFirst && !isLast) {
      const lastW = (axisLabels[xTicks[xTicks.length - 1]!]?.length ?? 4) * 7.2;
      if (xk - wLabel / 2 < lastRight + 8 || xk + wLabel / 2 > x(n - 1) - lastW - 8) continue;
    }
    visibleXTicks.push(k);
    lastRight = xk + (isFirst ? wLabel : wLabel / 2);
  }

  const summaryText = spokenText(
    `${name}. ${basis}. ${
      hasAny
        ? series
            .map((s) => {
              const firstIdx = s.values.findIndex((v) => v !== null);
              if (firstIdx < 0) return `${s.name}: no values`;
              let lastIdx = s.values.length - 1;
              while (lastIdx >= 0 && s.values[lastIdx] === null) lastIdx--;
              return `${s.name}: first ${formatValue(s.values[firstIdx]!, s, firstIdx)}, latest ${formatValue(s.values[lastIdx]!, s, lastIdx)}`;
            })
            .join(". ")
        : emptyTitle
    }`,
  );

  const hitIndex = (clientX: number, svgEl: SVGSVGElement): number => {
    const rect = svgEl.getBoundingClientRect();
    if (rect.width <= 0) return 0;
    const scale = W / rect.width;
    const svgX = (clientX - rect.left) * scale;
    const raw = Math.round((svgX - padL) / Math.max(dx, 0.01));
    return Math.max(0, Math.min(n - 1, raw));
  };

  const activeK = inspectIdx !== null && inspectIdx >= 0 && inspectIdx < n ? inspectIdx : null;

  return (
    <div className="ins-chart-wrap" ref={wrapRef}>
      {!hasAny || n === 0 ? (
        <EmptyState title={emptyTitle} description={emptyDescription} />
      ) : (
        <div className="ins-charts">
          <svg
            tabIndex={0}
            role="application"
            aria-label={summaryText}
            aria-roledescription="interactive chart"
            viewBox={`0 0 ${W} ${H}`}
            height={H}
            onPointerMove={(e) => {
              if (e.pointerType === "mouse") {
                setIsTouchReadout(false);
                setInspectIdx(hitIndex(e.clientX, e.currentTarget));
              }
            }}
            onPointerLeave={(e) => {
              if (e.pointerType === "mouse") setInspectIdx(null);
            }}
            onFocus={() => setInspectIdx(n - 1)}
            onBlur={() => {
              if (!isTouchReadout) setInspectIdx(null);
            }}
            onClick={(e) => {
              setInspectIdx(hitIndex(e.clientX, e.currentTarget));
              setIsTouchReadout(true);
            }}
            onKeyDown={(e) => {
              const cur = inspectIdx ?? n - 1;
              if (e.key === "ArrowLeft") {
                e.preventDefault();
                setInspectIdx(Math.max(0, cur - 1));
              } else if (e.key === "ArrowRight") {
                e.preventDefault();
                setInspectIdx(Math.min(n - 1, cur + 1));
              } else if (e.key === "Home") {
                e.preventDefault();
                setInspectIdx(0);
              } else if (e.key === "End") {
                e.preventDefault();
                setInspectIdx(n - 1);
              } else if (e.key === "Escape") {
                e.preventDefault();
                setInspectIdx(null);
                setIsTouchReadout(false);
              }
            }}
          >
            <defs>
              <pattern
                id={`ins-line-hatch-${uid}`}
                width="6"
                height="6"
                patternUnits="userSpaceOnUse"
                patternTransform="rotate(40)"
              >
                <path d="M1 0V6" stroke="var(--muted)" strokeWidth="1.3" opacity="0.66" />
              </pattern>
              {fillFirst && series[0] ? (
                <linearGradient id={`ins-line-grad-${uid}`} x2="0" y2="1">
                  <stop stopColor={series[0].color} stopOpacity="0.21" />
                  <stop offset="1" stopColor={series[0].color} stopOpacity="0.012" />
                </linearGradient>
              ) : null}
            </defs>

            {grid.map((v, i) => (
              <g key={i}>
                <path
                  d={`M${padL} ${y(v)}H${W - padR}`}
                  stroke="var(--line)"
                  strokeDasharray={v === 0 ? undefined : "3 4"}
                />
                <text x={padL - 10} y={y(v) + 4} textAnchor="end">
                  {tickTexts[i]}
                </text>
              </g>
            ))}

            {visibleXTicks.map((k, j) => (
              <text
                key={k}
                x={x(k)}
                y={H - 5}
                textAnchor={j === visibleXTicks.length - 1 ? "end" : j === 0 ? "start" : "middle"}
              >
                {axisLabels[k]}
              </text>
            ))}

            {gapHatch
              ? labels.map((_, k) => {
                  const shouldHatch = hatchIndices
                    ? hatchIndices.has(k)
                    : series.every((s) => s.values[k] === null || s.values[k] === undefined);
                  if (!shouldHatch) return null;
                  const gw = Math.max(4, dx);
                  return (
                    <rect
                      key={`g${k}`}
                      x={Math.max(padL, x(k) - gw / 2)}
                      y={padT}
                      width={Math.min(gw, W - padR - Math.max(padL, x(k) - gw / 2))}
                      height={H - padB - padT}
                      fill={`url(#ins-line-hatch-${uid})`}
                      opacity={0.45}
                    />
                  );
                })
              : null}

            {series.map((s, sIdx) => {
              const segPaths: string[] = [];
              const fillPaths: string[] = [];
              const dots: { k: number; r: number }[] = [];
              let seg = "";
              let startK = 0;

              for (let k = 0; k < n; k++) {
                const v = s.values[k];
                if (v === null || v === undefined || !Number.isFinite(v)) continue;
                if (!seg) startK = k;
                seg += `${seg ? "L" : "M"}${x(k).toFixed(1)},${y(v).toFixed(1)}`;
                const next = s.values[k + 1];
                if (next === null || next === undefined || !Number.isFinite(next)) {
                  segPaths.push(seg);
                  fillPaths.push(`${seg}L${x(k).toFixed(1)},${H - padB}H${x(startK).toFixed(1)}Z`);
                  if (k === startK || k === n - 1 || s.endDot) {
                    dots.push({ k, r: k === startK ? 3 : 4.5 });
                  }
                  seg = "";
                }
              }

              return (
                <g key={s.id}>
                  {sIdx === 0 && fillFirst
                    ? fillPaths.map((d, i) => <path key={`f${i}`} d={d} fill={`url(#ins-line-grad-${uid})`} />)
                    : null}
                  {segPaths.map((d, i) => (
                    <path
                      key={`p${i}`}
                      d={d}
                      fill="none"
                      stroke={s.color}
                      strokeWidth={s.dashed ? 1.8 : 2.4}
                      strokeDasharray={s.dashed ? "5 5" : undefined}
                      strokeLinecap="round"
                      strokeLinejoin="round"
                    />
                  ))}
                  {dots.map((dot) => (
                    <circle
                      key={`d${dot.k}`}
                      cx={x(dot.k)}
                      cy={y(s.values[dot.k]!)}
                      r={dot.r}
                      fill={s.color}
                      stroke="var(--surface)"
                      strokeWidth="1.6"
                    />
                  ))}
                  {sIdx === 0 && manualDotIndices
                    ? [...manualDotIndices].map((k) => {
                        const v = s.values[k];
                        if (v === null || v === undefined || !Number.isFinite(v)) return null;
                        return (
                          <circle
                            key={`m${k}`}
                            cx={x(k)}
                            cy={y(v)}
                            r={4}
                            fill="var(--surface)"
                            stroke={s.color}
                            strokeWidth="2"
                          />
                        );
                      })
                    : null}
                </g>
              );
            })}

            {activeK !== null ? (
              <g className="ins-marker">
                <path d={`M${x(activeK)} ${padT}V${H - padB}`} stroke="var(--muted)" strokeDasharray="3 3" />
                {series.map((s) => {
                  const v = s.values[activeK];
                  if (v === null || v === undefined || !Number.isFinite(v)) return null;
                  return (
                    <circle
                      key={s.id}
                      cx={x(activeK)}
                      cy={y(v)}
                      r={4.5}
                      fill={s.color}
                      stroke="var(--surface)"
                      strokeWidth="2"
                    />
                  );
                })}
              </g>
            ) : null}
          </svg>

          {activeK !== null ? (
            <div
              className={`ins-readout ${isTouchReadout ? "ins-readout-touch" : "ins-readout-float"}`}
              role="status"
              aria-live="polite"
            >
              <div className="ins-between">
                <strong>{labels[activeK]}</strong>
                <small>
                  {basis}
                  {pointNote?.(activeK) ? ` · ${pointNote(activeK)}` : ""}
                </small>
              </div>
              <div className="ins-readout-rows">
                {series.map((s) => (
                  <div key={s.id} className="ins-between">
                    <span className="ins-inline">
                      <Swatch color={s.color} dashed={s.dashed} />
                      <span>{s.name}</span>
                    </span>
                    <span className="num">{formatValue(s.values[activeK] ?? null, s, activeK)}</span>
                  </div>
                ))}
              </div>
            </div>
          ) : null}
        </div>
      )}

      <TableDisclosure name={name} note={note}>
        <table className="ins-table ins-numbers" aria-label={spokenText(name)}>
          <thead>
            <tr>
              <th scope="col">Date</th>
              <th scope="col">Series and values</th>
            </tr>
          </thead>
          <tbody>
            {labels.map((lbl, k) => ({ lbl, k })).reverse().map(({ lbl, k }) => (
              <tr key={k}>
                <td>
                  {lbl}
                  {pointNote?.(k) ? <small>{pointNote(k)}</small> : null}
                </td>
                <td>
                  {series.map((s) => (
                    <div key={s.id} className="ins-between">
                      <span>{s.name}</span>
                      <span className="num">{formatValue(s.values[k] ?? null, s, k)}</span>
                    </div>
                  ))}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </TableDisclosure>
    </div>
  );
}
