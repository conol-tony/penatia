// Pure chart scale and geometry helpers for Insights SVG charts.

import { mondayIndex, parseDay } from "../dates.ts";
import type { Day, DayState } from "../types.ts";

function round2(x: number): number {
  return Math.round((x + Number.EPSILON) * 100) / 100;
}

/** Generate clean grid tick values spanning [lo, hi]. */
export function niceTicks(lo: number, hi: number, integer = false): number[] {
  if (!Number.isFinite(lo) || !Number.isFinite(hi) || hi < lo) return [0, 1];
  let low = lo;
  let high = hi;
  if (high === low) {
    low = Math.min(0, low);
    high = Math.max(high, low + 1);
  }
  const step0 = (high - low) / 4;
  const unit = 10 ** Math.floor(Math.log10(step0));
  let step = [1, 1.5, 2, 2.5, 3, 4, 5, 6, 8, 10].map((x) => x * unit).find((x) => x >= step0) ?? unit * 10;
  if (integer) step = Math.max(1, Math.ceil(step));
  const bot = Math.floor(low / step) * step;
  const count = Math.min(16, 1 + Math.ceil((high - bot) / step));
  return Array.from({ length: count }, (_, i) => round2(bot + i * step));
}

/** Fixed-duration x-axis tick picker anchored at endpoints. */
export function regularTicks(n: number, dx: number, labelWidth: (k: number) => number): number[] {
  if (n <= 0) return [];
  if (n === 1) return [0];
  const span = n - 1;
  let maxW = 0;
  for (let i = 0; i < n; i++) {
    const w = labelWidth(i);
    if (w > maxW) maxW = w;
  }
  const gap = maxW * 1.5 + 12;
  const min = Math.max(1, Math.ceil(gap / Math.max(dx, 0.01)));
  let divisor: number | undefined;
  for (let k = min; k <= Math.floor(span / 2); k++) {
    if (span % k === 0) {
      divisor = k;
      break;
    }
  }
  const stride =
    divisor ?? [1, 2, 3, 4, 5, 7, 10, 14, 15, 21, 28, 30, 45].find((k) => k >= min && k < span) ?? span;
  const count = 1 + Math.floor(span / stride);
  return Array.from({ length: count }, (_, k) => (span % stride) + k * stride);
}

/** Select month boundary tick indices for a multi-month daily series. */
export function monthTickIndices(days: readonly Day[]): number[] {
  if (days.length <= 2) return days.map((_, i) => i);
  const ticks: number[] = [0];
  let prevM = parseDay(days[0]!)?.m;
  for (let i = 1; i < days.length - 1; i++) {
    const p = parseDay(days[i]!);
    if (p && p.m !== prevM) {
      ticks.push(i);
      prevM = p.m;
    }
  }
  if (ticks[ticks.length - 1] !== days.length - 1) ticks.push(days.length - 1);
  return ticks;
}

/** Heatmap commit intensity bucket: 0, 1–2, 3–6, 7–11, 12+; null for unknown/missing. */
export function heatmapIntensity(commits: number | null): 0 | 1 | 2 | 3 | 4 | null {
  if (commits === null) return null;
  if (commits >= 12) return 4;
  if (commits >= 7) return 3;
  if (commits >= 3) return 2;
  if (commits >= 1) return 1;
  return 0;
}

export interface HeatmapCell {
  index: number;
  day: Day;
  week: number;
  row: number; // 0 = Monday .. 6 = Sunday
  commits: number | null;
  state: DayState;
  intensity: 0 | 1 | 2 | 3 | 4 | null;
}

/** Arrange daily heatmap arrays into Monday-first week columns. */
export function buildHeatmapGrid(
  days: readonly Day[],
  commits: readonly (number | null)[],
  states: readonly DayState[],
): { cells: HeatmapCell[]; weeks: number } {
  if (days.length === 0) return { cells: [], weeks: 0 };
  const startOffset = mondayIndex(days[0]!);
  const cells: HeatmapCell[] = [];
  let maxWeek = 0;
  for (let i = 0; i < days.length; i++) {
    const pos = startOffset + i;
    const week = Math.floor(pos / 7);
    const row = pos % 7;
    if (week > maxWeek) maxWeek = week;
    const c = commits[i] ?? null;
    const state = states[i] ?? "missing";
    const missing = state === "missing" || state === "pending";
    cells.push({
      index: i,
      day: days[i]!,
      week,
      row,
      commits: missing ? null : c,
      state,
      intensity: missing ? null : heatmapIntensity(c),
    });
  }
  return { cells, weeks: maxWeek + 1 };
}
