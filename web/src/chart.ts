// Chart geometry: scales, ticks and curve paths. No React in here.

import type { Point } from "./api";

export type XY = readonly [number, number];

const STEPS = [0.1, 0.2, 0.5, 1, 2, 5, 10, 20, 50, 100];

export interface Axis {
  lo: number;
  hi: number;
  step: number;
  ticks: number[];
}

/**
 * A value axis with exactly `intervals` equal steps that contains [min, max].
 * Every series gets the same number of steps, so two axes with different
 * units share one set of gridlines. `minStep` keeps a nearly flat series from
 * being stretched until sensor noise looks like weather.
 */
export function alignedAxis(min: number, max: number, minStep: number, intervals = 4): Axis {
  const mid = (min + max) / 2;
  for (const step of STEPS) {
    if (step < minStep) continue;
    const lo = Math.round((mid - (intervals * step) / 2) / step) * step;
    const hi = lo + intervals * step;
    // A little air above and below the curve.
    if (lo <= min - step * 0.15 && hi >= max + step * 0.15) return axis(lo, step, intervals);
  }
  const step = STEPS[STEPS.length - 1]!;
  return axis(Math.floor(min / step) * step, step, intervals);
}

function axis(lo: number, step: number, intervals: number): Axis {
  const clean = (value: number) => Math.round(value * 1e6) / 1e6;
  const ticks = Array.from({ length: intervals + 1 }, (_, i) => clean(lo + i * step));
  return { lo: clean(lo), hi: clean(lo + intervals * step), step, ticks };
}

export function extent(points: Point[]): [number, number] | null {
  if (points.length === 0) return null;
  let lo = Infinity;
  let hi = -Infinity;
  for (const point of points) {
    lo = Math.min(lo, point.min);
    hi = Math.max(hi, point.max);
  }
  return [lo, hi];
}

const MINUTE = 60_000;
const TIME_STEPS = [1, 2, 5, 10, 15, 30, 60, 120, 180, 360, 720].map((m) => m * MINUTE);

/** Round clock times across [from, to], about one label per `spacing` px. */
export function timeTicks(from: number, to: number, width: number, spacing = 84): number[] {
  const wanted = Math.max(2, Math.floor(width / spacing));
  const step = TIME_STEPS.find((s) => (to - from) / s <= wanted) ?? TIME_STEPS[TIME_STEPS.length - 1]!;
  // Align to the local clock, not to UTC.
  const offset = new Date(from).getTimezoneOffset() * MINUTE;
  const ticks: number[] = [];
  for (let t = Math.ceil((from - offset) / step) * step + offset; t <= to; t += step) ticks.push(t);
  return ticks;
}

/**
 * A zero-based axis with round steps that holds `max`. Byte axes step in
 * 1-2-5 multiples of their prefix, counts in whole numbers.
 */
export function zeroAxis(max: number, opts: { intervals?: number; integer?: boolean; base?: number } = {}): Axis {
  const intervals = opts.intervals ?? 4;
  const base = opts.base ?? 1000;
  let unit = 1;
  if (opts.base) while (max / unit >= base) unit *= base;
  const raw = Math.max(max / unit, opts.integer ? 1 : 1e-9) / intervals;
  const magnitude = 10 ** Math.floor(Math.log10(raw));
  // Binary sizes divide by eight more often than by ten: 0, 8, 16, 24, 32 GiB.
  const multiples = base === 1024 ? [1, 2, 4, 8, 10] : [1, 2, 2.5, 5, 10];
  let step = multiples.map((m) => m * magnitude).find((s) => s >= raw * 0.999)! * unit;
  if (opts.integer) step = Math.max(1, Math.ceil(step));
  return axis(0, step, Math.max(1, Math.ceil(max / step - 1e-9)));
}

/** Typical spacing between neighbouring readings. */
function spacing(points: Point[]): number {
  const gaps = points.slice(1).map((p, i) => p.t - points[i]!.t).sort((a, b) => a - b);
  return gaps.length ? gaps[Math.floor(gaps.length / 2)]! : 0;
}

/**
 * Runs of consecutive buckets. A missing bucket breaks the line: no data is
 * not a slope. A series whose steady cadence is slower than one bucket only
 * breaks when a sample of its own cadence is missed.
 */
export function segments(points: Point[], bucketMs: number): Point[][] {
  const runs: Point[][] = [];
  let run: Point[] = [];
  const cadence = points.length >= 4 ? spacing(points) : 0;
  const limit = Math.max(bucketMs, cadence) * 1.5;
  for (const point of points) {
    const last = run[run.length - 1];
    if (last && point.t - last.t > limit) {
      runs.push(run);
      run = [];
    }
    run.push(point);
  }
  if (run.length) runs.push(run);
  return runs;
}

/**
 * A smooth path through the points that never overshoots them (monotone cubic
 * interpolation, Fritsch and Carlson). A plain spline would invent peaks the
 * sensor did not measure.
 */
export function curve(points: XY[]): string {
  const n = points.length;
  if (n === 0) return "";
  const [x0, y0] = points[0]!;
  if (n === 1) return `M${f(x0)},${f(y0)}`;

  const dx: number[] = [];
  const slope: number[] = [];
  for (let i = 0; i < n - 1; i++) {
    const [ax, ay] = points[i]!;
    const [bx, by] = points[i + 1]!;
    dx.push(bx - ax);
    slope.push((by - ay) / (bx - ax || 1));
  }
  const tangent: number[] = [slope[0]!];
  for (let i = 1; i < n - 1; i++) {
    const a = slope[i - 1]!;
    const b = slope[i]!;
    tangent.push(a * b <= 0 ? 0 : (3 * (dx[i - 1]! + dx[i]!)) / ((2 * dx[i]! + dx[i - 1]!) / a + (dx[i]! + 2 * dx[i - 1]!) / b));
  }
  tangent.push(slope[n - 2]!);

  let path = `M${f(x0)},${f(y0)}`;
  for (let i = 0; i < n - 1; i++) {
    const [ax, ay] = points[i]!;
    const [bx, by] = points[i + 1]!;
    const third = dx[i]! / 3;
    path += `C${f(ax + third)},${f(ay + tangent[i]! * third)} ${f(bx - third)},${f(by - tangent[i + 1]! * third)} ${f(bx)},${f(by)}`;
  }
  return path;
}

/** The curve closed down to `baseline`, for the fill under it. */
export function area(points: XY[], baseline: number): string {
  if (points.length < 2) return "";
  const first = points[0]!;
  const last = points[points.length - 1]!;
  return `${curve(points)}L${f(last[0])},${f(baseline)}L${f(first[0])},${f(baseline)}Z`;
}

/** Straight segments: sampled rates have no shape between samples. */
export function polyline(points: XY[]): string {
  return points.map(([x, y], i) => `${i ? "L" : "M"}${f(x)},${f(y)}`).join("");
}

/** Flat across each bucket, for counts that change in whole steps. */
export function steps(points: XY[], half: number): string {
  return points
    .map(([x, y], i) => `${i ? "L" : "M"}${f(x - half)},${f(y)}H${f(x + half)}`)
    .join("");
}

/** The band between two edges that share their x positions (max forward, min back). */
export function band(upper: XY[], lower: XY[], stepHalf?: number): string {
  if (upper.length === 0) return "";
  const edge = (points: XY[]) => (stepHalf === undefined ? polyline(points) : steps(points, stepHalf));
  const back = [...lower].reverse();
  const backPath =
    stepHalf === undefined
      ? back.map(([x, y]) => `L${f(x)},${f(y)}`).join("")
      : back.map(([x, y]) => `L${f(x + stepHalf)},${f(y)}H${f(x - stepHalf)}`).join("");
  return `${edge(upper)}${backPath}Z`;
}

function f(value: number): string {
  return value.toFixed(1);
}

/** Align `to` to a stable clock boundary of `bucketMs` so completed buckets never drift across polls. */
export function alignedTo(now: number, bucketMs: number): number {
  return Math.ceil(now / bucketMs) * bucketMs;
}

/** The point closest in time to `t`, if one is within `reach` ms. */
export function nearest(points: Point[], t: number, reach: number): Point | null {
  let best: Point | null = null;
  for (const point of points) {
    if (!best || Math.abs(point.t - t) < Math.abs(best.t - t)) best = point;
  }
  return best && Math.abs(best.t - t) <= reach ? best : null;
}
