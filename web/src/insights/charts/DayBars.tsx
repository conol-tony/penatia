// Hand-built accessible stacked vertical bar chart (Work daily cost, Activity daily commits & CI runs).

import { type ReactNode, useId, useRef, useState } from "react";
import { useWidth } from "../../hooks";
import { formatDayFull, formatDayShort } from "../dates";
import { dayStateMark } from "../issues";
import { spokenText } from "../money";
import type { Day, DayState } from "../types";
import { EmptyState, Swatch, TableDisclosure } from "../ui";
import { niceTicks, regularTicks } from "./scale";

export interface BarSeries {
  id: string;
  name: string;
  color: string;
  values: readonly (number | null)[];
  states?: readonly DayState[];
  hatch?: boolean;
}

export function DayBars({
  name,
  basis,
  days,
  dayStates,
  series,
  formatValue,
  formatAxis,
  formatTotal,
  integer = false,
  height = 220,
  selectedDay,
  onSelectDay,
  note,
  dayNote,
  emptyTitle = "No observations",
  emptyDescription = "No values are available for these days.",
}: {
  name: string;
  basis: string;
  days: readonly Day[];
  dayStates?: readonly DayState[];
  series: readonly BarSeries[];
  formatValue: (v: number | null, s: BarSeries, k: number) => string;
  formatAxis: (v: number) => string;
  formatTotal?: (sum: number | null, k: number) => string;
  integer?: boolean;
  height?: number;
  selectedDay?: Day | null;
  onSelectDay?: (day: Day) => void;
  note?: ReactNode;
  dayNote?: (k: number) => string;
  emptyTitle?: string;
  emptyDescription?: string;
}) {
  const uid = useId().replace(/[^a-zA-Z0-9_-]/g, "");
  const wrapRef = useRef<HTMLDivElement | null>(null);
  const measuredW = useWidth(wrapRef);
  const [inspectIdx, setInspectIdx] = useState<number | null>(null);
  const [isTouchReadout, setIsTouchReadout] = useState(false);

  const n = days.length;
  const hasAny = series.some((s) => s.values.some((v) => v !== null && Number.isFinite(v)));

  const dayTotal = (k: number): number | null => {
    let sum = 0;
    let any = false;
    for (const s of series) {
      const v = s.values[k];
      if (v !== null && v !== undefined && Number.isFinite(v)) {
        sum += v;
        any = true;
      }
    }
    return any ? sum : null;
  };

  const dayHasGap = (k: number): boolean => {
    const st = dayStates?.[k];
    if (st && (st === "missing" || st === "pending" || st === "incomplete")) return true;
    return series.some((s) => s.values[k] === null || s.states?.[k] === "missing" || s.states?.[k] === "pending" || s.states?.[k] === "incomplete");
  };

  const dayIsProvisional = (k: number): boolean => {
    const st = dayStates?.[k];
    if (st && dayStateMark(st).hatched) return true;
    return series.some((s) => {
      const ss = s.states?.[k];
      return ss ? dayStateMark(ss).hatched : false;
    });
  };

  const W = measuredW > 140 ? measuredW : 640;
  const H = W < 500 ? Math.min(height, 192) : height;

  const totals = Array.from({ length: n }, (_, k) => dayTotal(k));
  // Compute stacked positive max & stacked negative min separately so offsetting credits (+100 / -99) never clip!
  let posStackMax = 0;
  let negStackMin = 0;
  for (let k = 0; k < n; k++) {
    let posSum = 0;
    let negSum = 0;
    for (const s of series) {
      const v = s.values[k];
      if (v !== null && v !== undefined && Number.isFinite(v)) {
        if (v >= 0) posSum += v;
        else negSum += v;
      }
    }
    if (posSum > posStackMax) posStackMax = posSum;
    if (negSum < negStackMin) negStackMin = negSum;
  }
  const minVal = Math.min(0, negStackMin);
  const maxVal = Math.max(0, posStackMax);
  const grid = niceTicks(minVal, maxVal, integer);
  const tickLabels = grid.map((v) => formatAxis(v));
  const maxTickChars = Math.max(...tickLabels.map((t) => t.length), 3);
  const padL = Math.min(110, maxTickChars * 7.6 + 16);
  const padR = 12;
  const padT = 12;
  const padB = 27;
  const plotW = Math.max(40, W - padL - padR);
  const dx = n > 0 ? plotW / n : plotW;
  const x = (k: number) => padL + (k + 0.5) * dx;
  const gLo = grid[0] ?? 0;
  const gHi = grid[grid.length - 1] ?? 1;
  const gSpan = gHi - gLo || 1;
  const y = (v: number) => H - padB - ((v - gLo) / gSpan) * (H - padB - padT);
  const barW = Math.min(46, dx * (n < 13 ? 0.64 : n < 60 ? 0.72 : 0.79));
  const xTickIdxs = regularTicks(n, dx, (k) => formatDayShort(days[k]!).length * 7.2);

  const summaryText = spokenText(
    `${name}. ${basis}. ${
      hasAny
        ? series
            .map((s) => {
              const vals = s.values.filter((v): v is number => v !== null);
              if (vals.length === 0) return `${s.name}: no values`;
              const firstIdx = s.values.findIndex((v) => v !== null);
              let lastIdx = s.values.length - 1;
              while (lastIdx >= 0 && s.values[lastIdx] === null) lastIdx--;
              return `${s.name}: first ${formatValue(vals[0]!, s, firstIdx)}, latest ${formatValue(vals[vals.length - 1]!, s, lastIdx)}`;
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
    const raw = Math.round((svgX - x(0)) / dx);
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
            onFocus={() => {
              const selIdx = selectedDay ? days.indexOf(selectedDay) : -1;
              setInspectIdx(selIdx >= 0 ? selIdx : n - 1);
            }}
            onBlur={() => {
              if (!isTouchReadout) setInspectIdx(null);
            }}
            onClick={(e) => {
              const k = hitIndex(e.clientX, e.currentTarget);
              setInspectIdx(k);
              setIsTouchReadout(true);
              if (onSelectDay && days[k]) onSelectDay(days[k]!);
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
              } else if ((e.key === "Enter" || e.key === " ") && onSelectDay && days[cur]) {
                e.preventDefault();
                onSelectDay(days[cur]!);
              }
            }}
          >
            <defs>
              <pattern
                id={`ins-bar-hatch-${uid}`}
                width="6"
                height="6"
                patternUnits="userSpaceOnUse"
                patternTransform="rotate(40)"
              >
                <path d="M1 0V6" stroke="var(--muted)" strokeWidth="1.3" opacity="0.66" />
              </pattern>
            </defs>

            {grid.map((v, i) => (
              <g key={i}>
                <path
                  d={`M${padL} ${y(v)}H${W - padR}`}
                  stroke="var(--line)"
                  strokeDasharray={v === 0 ? undefined : "3 4"}
                />
                <text x={padL - 10} y={y(v) + 4} textAnchor="end">
                  {tickLabels[i]}
                </text>
              </g>
            ))}

            {xTickIdxs.map((k, j) => (
              <text
                key={k}
                x={x(k)}
                y={H - 5}
                textAnchor={j === xTickIdxs.length - 1 ? "end" : j === 0 ? "start" : "middle"}
              >
                {formatDayShort(days[k]!)}
              </text>
            ))}

            {days.map((day, k) => {
              const left = x(k) - barW / 2;
              const gap = dayHasGap(k);
              const provisional = dayIsProvisional(k);
              const isSelected = selectedDay === day;
              let posAcc = 0;
              let negAcc = 0;

              return (
                <g key={day}>
                  {gap ? (
                    <rect
                      x={left}
                      y={padT}
                      width={barW}
                      height={H - padB - padT}
                      fill={`url(#ins-bar-hatch-${uid})`}
                      opacity={0.55}
                    />
                  ) : null}
                  {series.map((s) => {
                    const v = s.values[k];
                    if (v === null || v === undefined || v === 0) return null;
                    const sState = s.states?.[k];
                    const hatchSeg = Boolean(s.hatch || provisional || (sState && dayStateMark(sState).hatched));
                    let rectY: number;
                    let rectH: number;
                    if (v > 0) {
                      const y0 = y(posAcc);
                      posAcc += v;
                      const y1 = y(posAcc);
                      rectY = y1;
                      rectH = Math.max(0.5, y0 - y1 - 0.55);
                    } else {
                      const y0 = y(negAcc);
                      negAcc += v;
                      const y1 = y(negAcc);
                      rectY = y0;
                      rectH = Math.max(0.5, y1 - y0 - 0.55);
                    }
                    const rx = Math.min(2, barW / 6, rectH / 4);
                    return (
                      <g key={s.id}>
                        <rect x={left} y={rectY} width={barW} height={rectH} rx={rx} fill={s.color} />
                        {hatchSeg ? (
                          <rect
                            x={left}
                            y={rectY}
                            width={barW}
                            height={rectH}
                            rx={rx}
                            fill={`url(#ins-bar-hatch-${uid})`}
                          />
                        ) : null}
                      </g>
                    );
                  })}
                  {isSelected ? (
                    <rect
                      x={left - 1.5}
                      y={padT}
                      width={barW + 3}
                      height={H - padB - padT}
                      fill="none"
                      stroke="var(--accent)"
                      strokeWidth="1.8"
                      rx={3}
                    />
                  ) : null}
                </g>
              );
            })}

            {activeK !== null ? (
              <path
                className="ins-marker"
                d={`M${x(activeK)} ${padT}V${H - padB}`}
                stroke="var(--muted)"
                strokeDasharray="3 3"
              />
            ) : null}
          </svg>

          {activeK !== null ? (
            <div
              className={`ins-readout ${isTouchReadout ? "ins-readout-touch" : "ins-readout-float"}`}
              role="status"
              aria-live="polite"
            >
              <div className="ins-between">
                <strong>{formatDayFull(days[activeK]!)}</strong>
                <small>
                  {basis}
                  {dayNote?.(activeK) ? ` · ${dayNote(activeK)}` : ""}
                </small>
              </div>
              <div className="ins-readout-rows">
                {series.map((s) => (
                  <div key={s.id} className="ins-between">
                    <span className="ins-inline">
                      <Swatch color={s.color} />
                      <span>{s.name}</span>
                    </span>
                    <span className="num">{formatValue(s.values[activeK] ?? null, s, activeK)}</span>
                  </div>
                ))}
                {series.length > 1 && formatTotal ? (
                  <div className="ins-between ins-readout-total">
                    <b>{dayHasGap(activeK) ? "Known total" : "Total"}</b>
                    <b className="num">{formatTotal(totals[activeK] ?? null, activeK)}</b>
                  </div>
                ) : null}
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
              <th scope="col">Breakdown and values</th>
            </tr>
          </thead>
          <tbody>
            {[...days].map((d, k) => ({ d, k })).reverse().map(({ d, k }) => (
              <tr key={d}>
                <td>
                  {onSelectDay ? (
                    <button type="button" className="ins-link" onClick={() => onSelectDay(d)}>
                      {formatDayFull(d)}
                    </button>
                  ) : (
                    formatDayFull(d)
                  )}
                  {dayNote?.(k) ? <small>{dayNote(k)}</small> : null}
                </td>
                <td>
                  {series.map((s) => (
                    <div key={s.id} className="ins-between">
                      <span>{s.name}</span>
                      <span className="num">{formatValue(s.values[k] ?? null, s, k)}</span>
                    </div>
                  ))}
                  {series.length > 1 && formatTotal ? (
                    <div className="ins-between">
                      <b>{dayHasGap(k) ? "Known total" : "Total"}</b>
                      <b className="num">{formatTotal(totals[k] ?? null, k)}</b>
                    </div>
                  ) : null}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </TableDisclosure>
    </div>
  );
}
