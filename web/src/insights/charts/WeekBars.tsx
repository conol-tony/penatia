// Seven-day commit bars on Today: one tab stop, arrow keys, readout and a table with a link per day.

import { useId, useRef, useState } from "react";
import { useWidth } from "../../hooks";
import { formatDayFull, formatDayRange, weekdayShort } from "../dates";
import { dayStateMark } from "../issues";
import type { Day, DayState } from "../types";
import { TableDisclosure } from "../ui";

export interface WeekBar {
  day: Day;
  commits: number | null;
  state: DayState;
}

function isUnknown(d: WeekBar): boolean {
  return d.commits === null || dayStateMark(d.state).missing;
}

function countLabel(d: WeekBar): string {
  if (isUnknown(d)) return "—";
  return d.state === "incomplete" ? `≥${d.commits}` : String(d.commits);
}

function spokenCount(d: WeekBar): string {
  if (isUnknown(d)) return "unknown, no coverage";
  const commits = `${d.commits} ${d.commits === 1 ? "commit" : "commits"}`;
  if (d.state === "incomplete") return `at least ${commits}, incomplete`;
  return d.state === "open" ? `${commits}, today so far` : commits;
}

export function WeekBars({
  name,
  days,
  hrefFor,
}: {
  name: string;
  days: readonly WeekBar[];
  hrefFor: (day: Day) => string;
}) {
  const uid = useId().replace(/[^a-zA-Z0-9_-]/g, "");
  const wrapRef = useRef<HTMLDivElement | null>(null);
  const measured = useWidth(wrapRef);
  const [active, setActive] = useState<number | null>(null);

  const n = days.length;
  if (n === 0) return null;
  const W = measured > 140 ? measured : 420;
  const H = 104;
  const top = 20;
  const base = H - 22;
  const step = W / n;
  const barW = Math.min(36, step * 0.55);
  const peak = Math.max(1, ...days.map((d) => (isUnknown(d) ? 0 : d.commits ?? 0)));
  const x = (k: number) => (k + 0.5) * step;
  const open = (k: number) => {
    window.location.hash = hrefFor(days[k]!.day);
  };
  const indexAt = (clientX: number, svg: SVGSVGElement) => {
    const rect = svg.getBoundingClientRect();
    return Math.max(0, Math.min(n - 1, Math.floor(((clientX - rect.left) / rect.width) * n)));
  };
  const summary = `${name}, ${formatDayRange(days[0]!.day, days[n - 1]!.day)}. ${days
    .map((d) => `${weekdayShort(d.day)} ${spokenCount(d)}`)
    .join(". ")}. Use arrow keys, Home or End to inspect days, Enter to see events.`;

  return (
    <div className="ins-chart-wrap" ref={wrapRef}>
      <div className="ins-charts ins-week">
        <svg
          tabIndex={0}
          role="application"
          aria-roledescription="interactive chart"
          aria-label={summary}
          viewBox={`0 0 ${W} ${H}`}
          height={H}
          onFocus={() => setActive((cur) => cur ?? n - 1)}
          onBlur={() => setActive(null)}
          onPointerMove={(e) => {
            if (e.pointerType === "mouse") setActive(indexAt(e.clientX, e.currentTarget));
          }}
          onPointerLeave={(e) => {
            if (e.pointerType === "mouse" && document.activeElement !== e.currentTarget) setActive(null);
          }}
          onClick={(e) => open(indexAt(e.clientX, e.currentTarget))}
          onKeyDown={(e) => {
            const cur = active ?? n - 1;
            const next =
              e.key === "ArrowLeft" || e.key === "ArrowUp"
                ? Math.max(0, cur - 1)
                : e.key === "ArrowRight" || e.key === "ArrowDown"
                  ? Math.min(n - 1, cur + 1)
                  : e.key === "Home"
                    ? 0
                    : e.key === "End"
                      ? n - 1
                      : null;
            if (next !== null) {
              e.preventDefault();
              setActive(next);
            } else if (e.key === "Enter" || e.key === " ") {
              e.preventDefault();
              open(cur);
            } else if (e.key === "Escape") {
              e.preventDefault();
              setActive(null);
            }
          }}
        >
          <defs>
            <pattern
              id={`ins-week-hatch-${uid}`}
              width="6"
              height="6"
              patternUnits="userSpaceOnUse"
              patternTransform="rotate(40)"
            >
              <path d="M1 0V6" stroke="var(--muted)" strokeWidth="1.3" opacity="0.66" />
            </pattern>
          </defs>
          {days.map((d, k) => {
            const unknown = isUnknown(d);
            const h = unknown ? base - top : ((d.commits ?? 0) / peak) * (base - top);
            const rect = { x: x(k) - barW / 2, y: base - h, width: barW, height: h, rx: Math.min(3, h / 2) };
            return (
              <g key={d.day}>
                {active === k ? (
                  <rect x={k * step + 1} y={0} width={step - 2} height={H} rx={6} fill="var(--raised)" />
                ) : null}
                {unknown ? (
                  <rect {...rect} fill={`url(#ins-week-hatch-${uid})`} stroke="var(--muted)" strokeDasharray="3 3" />
                ) : (
                  <rect {...rect} fill="var(--s1)" />
                )}
                {!unknown && dayStateMark(d.state).hatched ? (
                  <rect {...rect} fill={`url(#ins-week-hatch-${uid})`} />
                ) : null}
                <text x={x(k)} y={unknown ? top - 7 : base - h - 6} textAnchor="middle" className="ins-week-count">
                  {countLabel(d)}
                </text>
                <text x={x(k)} y={H - 6} textAnchor="middle">
                  {weekdayShort(d.day)}
                </text>
              </g>
            );
          })}
        </svg>
        <p className="ins-week-readout quiet small" role="status" aria-live="polite">
          {active !== null
            ? `${formatDayFull(days[active]!.day)} · ${spokenCount(days[active]!)}`
            : "Select a day to see its events."}
        </p>
      </div>
      <TableDisclosure name={name}>
        <table className="ins-table ins-numbers" aria-label={name}>
          <thead>
            <tr>
              <th scope="col">Date</th>
              <th scope="col">Commits</th>
              <th scope="col">State</th>
            </tr>
          </thead>
          <tbody>
            {days.map((d) => (
              <tr key={d.day}>
                <td>
                  <a className="ins-link" href={hrefFor(d.day)}>
                    {formatDayFull(d.day)}
                  </a>
                </td>
                <td className="num">{countLabel(d)}</td>
                <td>{dayStateMark(d.state).label}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </TableDisclosure>
    </div>
  );
}
