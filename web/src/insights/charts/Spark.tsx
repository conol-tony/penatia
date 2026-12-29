// Compact sparkline / mini bar chart for Today tiles, with a spoken summary and a table. Breaks at null gaps and includes 0 baseline for bars.

import { useId } from "react";
import { addDays, formatDayFull, formatDayRange, formatDayShort } from "../dates";
import { centsToPlotNumber, formatMoney, parseMoneyCents } from "../money";
import type { Day, Money } from "../types";
import { TableDisclosure } from "../ui";

export function Spark({
  values: money,
  from,
  ccy,
  label,
  color = "var(--s1)",
  bars = false,
  hide = false,
}: {
  values: readonly (Money | null)[];
  /** Day of the first value; the rest follow one per day. */
  from: Day;
  ccy: string;
  label: string;
  color?: string;
  bars?: boolean;
  hide?: boolean;
}) {
  const uid = useId().replace(/[^a-zA-Z0-9_-]/g, "");
  const cents = money.map((v) => parseMoneyCents(v));
  const values = cents.map((c) => (c === null ? null : centsToPlotNumber(c)));
  const clean = values.filter((v): v is number => v !== null);
  if (clean.length === 0) return null;

  const w = 300;
  const h = 36;
  // Bar sparklines always include 0 in [low, high] so all-negative bars never drop their zero baseline (Finding #12).
  const low = bars ? Math.min(0, ...clean) : Math.min(...clean);
  const high = bars ? Math.max(0, ...clean) : Math.max(...clean);
  const range = high - low || 1;
  const y = (v: number) => h - 2 - ((v - low) / range) * (h - 5);

  const holes: { x: number; width: number }[] = [];
  const barRects: { x: number; width: number; y: number; height: number; opacity: number }[] = [];
  const linePaths: string[] = [];
  const fillPaths: string[] = [];

  if (bars) {
    const step = w / values.length;
    for (let k = 0; k < values.length; k++) {
      const v = values[k] ?? null;
      if (v === null) {
        holes.push({ x: k * step, width: Math.max(2, step * 0.85) });
      } else {
        const y0 = y(0);
        const yv = y(v);
        barRects.push({
          x: k * step,
          width: Math.max(1.5, step * 0.72),
          y: Math.min(yv, y0),
          height: Math.max(1, Math.abs(yv - y0)),
          opacity: k === values.length - 1 ? 0.55 : 0.85,
        });
      }
    }
  } else {
    let segment = "";
    let segStartX = 0;
    const denom = Math.max(1, values.length - 1);
    for (let k = 0; k < values.length; k++) {
      const v = values[k] ?? null;
      if (v === null) {
        holes.push({
          x: Math.max(0, (k - 0.5) * (w / denom)),
          width: Math.max(3, w / denom),
        });
        continue;
      }
      const x = (w * k) / denom;
      if (!segment) segStartX = x;
      segment += `${segment ? "L" : "M"}${x.toFixed(1)},${y(v).toFixed(1)}`;
      if (values[k + 1] === null || values[k + 1] === undefined) {
        linePaths.push(segment);
        fillPaths.push(`${segment}L${x.toFixed(1)},${h}H${segStartX.toFixed(1)}Z`);
        segment = "";
      }
    }
  }

  const points = cents.map((c, k) => ({ day: addDays(from, k), cents: c }));
  const known = points.filter((p): p is { day: Day; cents: bigint } => p.cents !== null);
  const say = (p: { day: Day; cents: bigint }) => `${formatMoney(p.cents, ccy, { hide })} on ${formatDayShort(p.day)}`;
  const missing = points.length - known.length;
  const missingText = missing > 0 ? `${missing} ${missing === 1 ? "day" : "days"} unknown` : "no unknown days";
  const span = `${formatDayRange(from, points[points.length - 1]!.day)}`;
  const accessibleSummary = hide
    ? `${label}, ${span}: amounts hidden, ${missingText}`
    : `${label}, ${span}: first ${say(known[0]!)}, latest ${say(known[known.length - 1]!)}, lowest ${say(
        known.reduce((a, b) => (b.cents < a.cents ? b : a)),
      )}, highest ${say(known.reduce((a, b) => (b.cents > a.cents ? b : a)))}, ${missingText}`;

  return (
    <>
      <div className="ins-mini" data-hidden-amounts={hide ? "1" : undefined}>
        <svg viewBox={`0 0 ${w} ${h}`} preserveAspectRatio="none" role="img" aria-label={accessibleSummary}>
          <defs>
            <pattern
              id={`ins-gap-${uid}`}
              width="5"
              height="5"
              patternUnits="userSpaceOnUse"
              patternTransform="rotate(40)"
            >
              <path d="M0 0V5" stroke="var(--muted)" strokeOpacity="0.38" strokeWidth="2" />
            </pattern>
            <linearGradient id={`ins-grad-${uid}`} x2="0" y2="1">
              <stop stopColor={color} stopOpacity="0.23" />
              <stop offset="1" stopColor={color} stopOpacity="0.015" />
            </linearGradient>
          </defs>
          {holes.map((hole, i) => (
            <rect key={i} x={hole.x} y={1} width={hole.width} height={h - 2} fill={`url(#ins-gap-${uid})`} />
          ))}
          {bars
            ? barRects.map((r, i) => (
                <rect
                  key={i}
                  x={r.x}
                  y={r.y}
                  width={r.width}
                  height={r.height}
                  rx={1.5}
                  fill={color}
                  opacity={r.opacity}
                />
              ))
            : (
                <>
                  {fillPaths.map((d, i) => (
                    <path key={`f${i}`} d={d} fill={`url(#ins-grad-${uid})`} />
                  ))}
                  {linePaths.map((d, i) => (
                    <path
                      key={`l${i}`}
                      d={d}
                      fill="none"
                      stroke={color}
                      strokeWidth="2"
                      vectorEffect="non-scaling-stroke"
                      strokeLinecap="round"
                      strokeLinejoin="round"
                    />
                  ))}
                </>
              )}
        </svg>
      </div>
      <TableDisclosure name={label}>
        <table className="ins-table ins-numbers" aria-label={label}>
          <thead>
            <tr>
              <th scope="col">Date</th>
              <th scope="col">{ccy}</th>
            </tr>
          </thead>
          <tbody>
            {[...points].reverse().map((p) => (
              <tr key={p.day}>
                <td>{formatDayFull(p.day)}</td>
                <td className="num">{p.cents === null ? "Unknown" : formatMoney(p.cents, ccy, { hide })}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </TableDisclosure>
    </>
  );
}
