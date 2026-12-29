// 53-week Monday-first GitHub contribution heatmap (Activity).
// One tab stop, Arrow keys (±1 day / ±7 days), Home/End, Enter to select, date picker and table.

import { useId, useMemo, useRef, useState } from "react";
import { useWidth } from "../../hooks";
import { addDays, formatDayFull, formatDayShort, formatMonthShort, parseDay } from "../dates";
import { dayStateMark } from "../issues";
import { formatInteger } from "../money";
import type { Day, DayState } from "../types";
import { Swatch, TableDisclosure } from "../ui";
import { buildHeatmapGrid, type HeatmapCell } from "./scale";

const WEEKDAY_LABELS = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"] as const;

function heatFill(level: 0 | 1 | 2 | 3 | 4 | null, patternId: string): string {
  if (level === null) return `url(#${patternId})`;
  if (level === 0) return "var(--raised-hover)";
  const pct = [0, 35, 56, 78, 100][level];
  return `color-mix(in oklch, var(--s1) ${pct}%, var(--surface))`;
}

export function Heatmap({
  from,
  to,
  total,
  uncoveredDays,
  commits,
  states,
  selectedDay,
  onSelectDay,
  onClearDay,
}: {
  from: Day;
  to: Day;
  total: number | null;
  uncoveredDays: number;
  commits: readonly (number | null)[];
  states: readonly DayState[];
  selectedDay: Day | null;
  onSelectDay: (day: Day) => void;
  onClearDay: () => void;
}) {
  const uid = useId().replace(/[^a-zA-Z0-9_-]/g, "");
  const wrapRef = useRef<HTMLDivElement | null>(null);
  const heatRef = useRef<HTMLDivElement | null>(null);
  const measuredW = useWidth(wrapRef);

  const days = useMemo(() => {
    const out: Day[] = [];
    for (let i = 0; i < commits.length; i++) out.push(addDays(from, i));
    return out;
  }, [from, commits.length]);

  const { cells, weeks } = useMemo(() => buildHeatmapGrid(days, commits, states), [days, commits, states]);

  const [focusIdx, setFocusIdx] = useState<number | null>(null);
  const selectedIdx = selectedDay ? days.indexOf(selectedDay) : -1;
  const activeIdx = focusIdx !== null ? focusIdx : selectedIdx >= 0 ? selectedIdx : null;
  const activeCell = activeIdx !== null ? cells[activeIdx] ?? null : null;

  const W = measuredW > 180 ? measuredW : 720;
  const left = 34;
  const rows = W < 630 ? 2 : 1;
  const colsPerRow = Math.ceil(Math.max(1, weeks) / rows);
  const pitch = (W - left) / colsPerRow;
  const step = Math.min(22, pitch);
  const H = step * 7 + 26;

  const describeCell = (cell: HeatmapCell): string => {
    const mark = dayStateMark(cell.state);
    if (cell.state === "missing" || cell.state === "pending" || cell.commits === null) {
      return `${formatDayFull(cell.day)} · Unknown · no coverage`;
    }
    const base = `${cell.commits} ${cell.commits === 1 ? "commit" : "commits"}`;
    if (cell.state === "incomplete") return `${formatDayFull(cell.day)} · at least ${base} (incomplete)`;
    if (cell.state === "open") return `${formatDayFull(cell.day)} · ${base} so far`;
    return `${formatDayFull(cell.day)} · ${base}${mark.estimated ? " (estimated)" : ""}`;
  };

  const renderBand = (bandIdx: number) => {
    const startWeek = bandIdx * colsPerRow;
    const endWeek = Math.min(weeks, startWeek + colsPerRow);
    const bandCells = cells.filter((c) => c.week >= startWeek && c.week < endWeek);
    const patternId = `ins-hm-miss-${uid}-${bandIdx}`;

    const monthMarks: { x: number; label: string; anchor: "start" | "end" }[] = [];
    let priorCol = -100;
    for (let w = startWeek; w < endWeek; w++) {
      const col = w - startWeek;
      const firstInWeek = bandCells.find((c) => c.week === w);
      if (!firstInWeek) continue;
      const p = parseDay(firstInWeek.day);
      if (!p) continue;
      if ((col === 0 || p.d < 8) && (col - priorCol > 2 || col === 1) && col < colsPerRow - 1) {
        const shortWeek = col === 0 && p.d > 24;
        monthMarks.push({
          x: left + col * pitch + (shortWeek ? pitch - 7 : 0),
          label: formatMonthShort(`${p.y}-${String(p.m).padStart(2, "0")}`),
          anchor: shortWeek ? "end" : "start",
        });
        priorCol = col;
      }
    }

    return (
      <svg key={bandIdx} height={H} viewBox={`0 0 ${W} ${H}`} aria-hidden="true">
        <defs>
          <pattern
            id={patternId}
            patternUnits="userSpaceOnUse"
            width="5"
            height="5"
            patternTransform="rotate(45)"
          >
            <path d="M1 0V5" stroke="var(--muted)" strokeWidth="2" />
          </pattern>
        </defs>
        {monthMarks.map((m, i) => (
          <text key={i} x={m.x} y={14} textAnchor={m.anchor}>
            {m.label}
          </text>
        ))}
        {[0, 2, 4, 6].map((r) => (
          <text key={r} x={0} y={23 + r * step + step * 0.5 + 3}>
            {WEEKDAY_LABELS[r]}
          </text>
        ))}
        {bandCells.map((cell) => {
          const col = cell.week - startWeek;
          const x = left + col * pitch + 1;
          const y = 23 + cell.row * step + 1;
          const sizeW = Math.max(2, pitch - 2.5);
          const sizeH = Math.max(2, step - 2.5);
          const isSelected = selectedDay === cell.day;
          const isFocused = focusIdx === cell.index;
          const isIncomplete = cell.state === "incomplete";
          const fill = heatFill(cell.intensity, patternId);
          return (
            <g key={cell.day}>
              <rect
                x={x}
                y={y}
                width={sizeW}
                height={sizeH}
                rx={step > 14 ? 3 : 1.6}
                fill={fill}
                stroke={isSelected ? "var(--accent)" : isFocused ? "var(--text)" : "transparent"}
                strokeWidth="2"
                onPointerEnter={(e) => {
                  if (e.pointerType === "mouse") setFocusIdx(cell.index);
                }}
                onClick={() => {
                  setFocusIdx(cell.index);
                  onSelectDay(cell.day);
                }}
              />
              {isIncomplete ? (
                <rect
                  x={x}
                  y={y}
                  width={sizeW}
                  height={sizeH}
                  rx={step > 14 ? 3 : 1.6}
                  fill={`url(#${patternId})`}
                  pointerEvents="none"
                />
              ) : null}
            </g>
          );
        })}
      </svg>
    );
  };

  // Uncovered days include incomplete ones whose known commits are in the total, so the total is a lower bound.
  const uncoveredText = `${uncoveredDays} ${uncoveredDays === 1 ? "day" : "days"} without complete coverage`;

  return (
    <div ref={wrapRef}>
      <div className="ins-head">
        <div>
          <h2>Contributions</h2>
          <p>
            {total !== null
              ? uncoveredDays > 0
                ? `At least ${formatInteger(total)} default-branch commits known so far (${uncoveredText})`
                : `${formatInteger(total)} default-branch commits`
              : "Commit total unavailable"}{" "}
            · 53 calendar weeks from {formatDayShort(from)} {from.slice(0, 4)}
          </p>
        </div>
        <div className="ins-legend">
          <span className="ins-inline">
            Fewer
            {([0, 1, 2, 3, 4] as const).map((lvl) => (
              <Swatch key={lvl} color={heatFill(lvl, "")} />
            ))}
            More
          </span>
          <span className="ins-inline">
            <Swatch stripe />
            Unknown
          </span>
        </div>
      </div>

      <div
        ref={heatRef}
        className="ins-heat"
        tabIndex={0}
        role="application"
        aria-label={`Contribution calendar, ${
          total !== null
            ? uncoveredDays > 0
              ? `at least ${formatInteger(total)} commits known so far, ${uncoveredText}`
              : `${formatInteger(total)} commits`
            : "unknown total"
        }. Left and right move by week, up and down move by day, Enter selects a day.`}
        onFocus={() => {
          if (focusIdx === null) setFocusIdx(selectedIdx >= 0 ? selectedIdx : Math.max(0, cells.length - 1));
        }}
        onBlur={() => setFocusIdx(null)}
        onPointerLeave={(e) => {
          if (e.pointerType === "mouse") setFocusIdx(null);
        }}
        onKeyDown={(e) => {
          if (cells.length === 0) return;
          const cur = focusIdx ?? (selectedIdx >= 0 ? selectedIdx : cells.length - 1);
          const clamp = (i: number) => Math.max(0, Math.min(cells.length - 1, i));
          let next: number | null = null;
          if (e.key === "ArrowRight") next = clamp(cur + 7);
          else if (e.key === "ArrowLeft") next = clamp(cur - 7);
          else if (e.key === "ArrowDown") next = clamp(cur + 1);
          else if (e.key === "ArrowUp") next = clamp(cur - 1);
          else if (e.key === "Home") next = 0;
          else if (e.key === "End") next = cells.length - 1;
          else if (e.key === "Escape") {
            e.preventDefault();
            setFocusIdx(null);
            return;
          } else if (e.key === "Enter" || e.key === " ") {
            e.preventDefault();
            const cell = cells[cur];
            if (cell) onSelectDay(cell.day);
            return;
          }
          if (next !== null) {
            e.preventDefault();
            setFocusIdx(next);
          }
        }}
      >
        {Array.from({ length: rows }, (_, b) => renderBand(b))}
      </div>

      <div className="ins-heat-readout quiet small ins-space-sm" role="status" aria-live="polite">
        <span>{activeCell ? describeCell(activeCell) : "Hover or focus a day to inspect commits."}</span>
      </div>

      <div className="ins-between ins-calendar-control ins-space-sm">
        <label htmlFor={`ins-pick-day-${uid}`}>Select a day for events</label>
        <div className="ins-actions">
          <input
            id={`ins-pick-day-${uid}`}
            aria-label="Select contribution date"
            type="date"
            min={from}
            max={to}
            value={selectedDay ?? ""}
            onChange={(e) => {
              if (e.target.validity.valid && e.target.value) onSelectDay(e.target.value);
            }}
          />
          {selectedDay ? (
            <button
              type="button"
              className="ins-link"
              onClick={() => {
                onClearDay();
                requestAnimationFrame(() => heatRef.current?.focus());
              }}
            >
              Clear day
            </button>
          ) : null}
        </div>
      </div>

      <TableDisclosure
        name="Daily contributions"
        note={
          uncoveredDays > 0
            ? uncoveredText
            : "Complete coverage"
        }
      >
        <table className="ins-table" aria-label="Daily contributions">
          <thead>
            <tr>
              <th scope="col">Date</th>
              <th scope="col">Commits</th>
            </tr>
          </thead>
          <tbody>
            {[...cells].reverse().map((cell) => (
              <tr key={cell.day}>
                <td>
                  <button type="button" className="ins-link" onClick={() => onSelectDay(cell.day)}>
                    {formatDayFull(cell.day)}
                  </button>
                </td>
                <td className="num">
                  {cell.commits === null
                    ? "Unknown"
                    : cell.state === "incomplete"
                      ? `≥ ${cell.commits}`
                      : String(cell.commits)}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </TableDisclosure>
    </div>
  );
}
