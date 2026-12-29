// Calendar and clock formatting on explicit UTC or server-offset day bases.
// Never relies on the browser's local timezone.

import type { Day, Month } from "./types.ts";

const MONTHS_SHORT = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"] as const;
const MONTHS_LONG = [
  "January",
  "February",
  "March",
  "April",
  "May",
  "June",
  "July",
  "August",
  "September",
  "October",
  "November",
  "December",
] as const;
const WEEKDAYS_SHORT = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"] as const;
const WEEKDAYS_LONG = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"] as const;

export function parseDay(day: string): { y: number; m: number; d: number } | null {
  const match = /^(\d{4})-(\d{2})-(\d{2})$/.exec(day);
  if (!match) return null;
  const y = Number(match[1]);
  const m = Number(match[2]);
  const d = Number(match[3]);
  if (m < 1 || m > 12 || d < 1 || d > 31) return null;
  const dt = new Date(Date.UTC(y, m - 1, d));
  if (dt.getUTCFullYear() !== y || dt.getUTCMonth() !== m - 1 || dt.getUTCDate() !== d) return null;
  return { y, m, d };
}

export function isValidDay(day: string): boolean {
  return parseDay(day) !== null;
}

export function parseMonth(month: string): { y: number; m: number } | null {
  const match = /^(\d{4})-(0[1-9]|1[0-2])$/.exec(month);
  if (!match) return null;
  return { y: Number(match[1]), m: Number(match[2]) };
}

export function isValidMonth(month: string): boolean {
  return parseMonth(month) !== null;
}

export function dayToUtcMs(day: Day): number {
  const p = parseDay(day);
  if (!p) return NaN;
  return Date.UTC(p.y, p.m - 1, p.d);
}

export function addDays(day: Day, delta: number): Day {
  const ms = dayToUtcMs(day);
  if (!Number.isFinite(ms)) return day;
  const dt = new Date(ms + delta * 86_400_000);
  const y = String(dt.getUTCFullYear()).padStart(4, "0");
  const m = String(dt.getUTCMonth() + 1).padStart(2, "0");
  const d = String(dt.getUTCDate()).padStart(2, "0");
  return `${y}-${m}-${d}`;
}

export function daysBetween(from: Day, to: Day): number {
  const a = dayToUtcMs(from);
  const b = dayToUtcMs(to);
  if (!Number.isFinite(a) || !Number.isFinite(b)) return 0;
  return Math.round((b - a) / 86_400_000);
}

export function daysInMonth(month: Month): number {
  const p = parseMonth(month);
  if (!p) return 31;
  return new Date(Date.UTC(p.y, p.m, 0)).getUTCDate();
}

export function prevMonth(month: Month): Month {
  const p = parseMonth(month);
  if (!p) return month;
  const y = p.m === 1 ? p.y - 1 : p.y;
  const m = p.m === 1 ? 12 : p.m - 1;
  return `${String(y).padStart(4, "0")}-${String(m).padStart(2, "0")}`;
}

/** "28 Dec" */
export function formatDayShort(day: Day): string {
  const p = parseDay(day);
  if (!p) return day;
  return `${p.d} ${MONTHS_SHORT[p.m - 1]}`;
}

/** "28 Dec 2026" */
export function formatDayMedium(day: Day): string {
  const p = parseDay(day);
  if (!p) return day;
  return `${p.d} ${MONTHS_SHORT[p.m - 1]} ${p.y}`;
}

/** "Mon 28 Dec 2026" */
export function formatDayFull(day: Day): string {
  const p = parseDay(day);
  if (!p) return day;
  const wd = new Date(Date.UTC(p.y, p.m - 1, p.d)).getUTCDay();
  return `${WEEKDAYS_SHORT[wd]} ${p.d} ${MONTHS_SHORT[p.m - 1]} ${p.y}`;
}

/** "Monday, 28 December 2026" */
export function formatDayLong(day: Day): string {
  const p = parseDay(day);
  if (!p) return day;
  const wd = new Date(Date.UTC(p.y, p.m - 1, p.d)).getUTCDay();
  return `${WEEKDAYS_LONG[wd]}, ${p.d} ${MONTHS_LONG[p.m - 1]} ${p.y}`;
}

/** "Mon", "Tue", ... */
export function weekdayShort(day: Day): string {
  const p = parseDay(day);
  if (!p) return "";
  return WEEKDAYS_SHORT[new Date(Date.UTC(p.y, p.m - 1, p.d)).getUTCDay()]!;
}

/** Monday = 0, Tuesday = 1, ..., Sunday = 6 */
export function mondayIndex(day: Day): number {
  const p = parseDay(day);
  if (!p) return 0;
  const sun0 = new Date(Date.UTC(p.y, p.m - 1, p.d)).getUTCDay();
  return (sun0 + 6) % 7;
}

/** "December" */
export function formatMonthName(month: Month): string {
  const p = parseMonth(month);
  if (!p) return month;
  return MONTHS_LONG[p.m - 1]!;
}

/** "Dec" */
export function formatMonthShort(month: Month): string {
  const p = parseMonth(month);
  if (!p) return month;
  return MONTHS_SHORT[p.m - 1]!;
}

/** "December 2026" */
export function formatMonthYear(month: Month): string {
  const p = parseMonth(month);
  if (!p) return month;
  return `${MONTHS_LONG[p.m - 1]} ${p.y}`;
}

/** "27–28 Dec", "29 Nov – 28 Dec", or "29 Dec 2025 – 28 Dec 2026" */
export function formatDayRange(from: Day, to: Day): string {
  const a = parseDay(from);
  const b = parseDay(to);
  if (!a || !b) return `${from} – ${to}`;
  if (from === to) return `${a.d} ${MONTHS_SHORT[a.m - 1]}`;
  if (a.y === b.y && a.m === b.m) return `${a.d}–${b.d} ${MONTHS_SHORT[a.m - 1]}`;
  if (a.y === b.y) return `${a.d} ${MONTHS_SHORT[a.m - 1]} – ${b.d} ${MONTHS_SHORT[b.m - 1]}`;
  return `${a.d} ${MONTHS_SHORT[a.m - 1]} ${a.y} – ${b.d} ${MONTHS_SHORT[b.m - 1]} ${b.y}`;
}

/** The days from `from` to `to` that no range contains: before the first range, between ranges and after the last. */
export function daysOutside(
  ranges: readonly { from: Day; to: Day }[],
  from: Day,
  to: Day,
): { from: Day; to: Day }[] {
  const out: { from: Day; to: Day }[] = [];
  let next = from;
  for (const r of [...ranges].sort((x, y) => x.from.localeCompare(y.from))) {
    const before = addDays(r.from, -1);
    if (next <= before && next <= to) out.push({ from: next, to: before < to ? before : to });
    if (r.to >= next) next = addDays(r.to, 1);
  }
  if (next <= to) out.push({ from: next, to });
  return out;
}

/** Format milliseconds as HH:MM in an explicit UTC offset (minutes). */
export function formatTimeInOffset(ms: number, offsetMinutes: number): string {
  const shifted = new Date(ms + offsetMinutes * 60_000);
  const hh = String(shifted.getUTCHours()).padStart(2, "0");
  const mm = String(shifted.getUTCMinutes()).padStart(2, "0");
  return `${hh}:${mm}`;
}

/** Format milliseconds as "YYYY-MM-DD" in an explicit UTC offset (minutes). */
export function formatDayInOffset(ms: number, offsetMinutes: number): Day {
  const shifted = new Date(ms + offsetMinutes * 60_000);
  const y = String(shifted.getUTCFullYear()).padStart(4, "0");
  const m = String(shifted.getUTCMonth() + 1).padStart(2, "0");
  const d = String(shifted.getUTCDate()).padStart(2, "0");
  return `${y}-${m}-${d}`;
}

/** Format milliseconds as "28 Dec 09:12" in an explicit UTC offset (minutes). */
export function formatDayTimeInOffset(ms: number, offsetMinutes: number): string {
  const day = formatDayInOffset(ms, offsetMinutes);
  return `${formatDayShort(day)} ${formatTimeInOffset(ms, offsetMinutes)}`;
}

/** Short label for an explicit UTC offset. */
export function formatOffsetLabel(offsetMinutes: number): string {
  if (offsetMinutes === 0) return "UTC";
  if (offsetMinutes === 480) return "SGT";
  const sign = offsetMinutes >= 0 ? "+" : "−";
  const abs = Math.abs(offsetMinutes);
  const hh = String(Math.floor(abs / 60)).padStart(2, "0");
  const mm = String(abs % 60).padStart(2, "0");
  return `UTC${sign}${hh}:${mm}`;
}

/** Place name for the configured offset. */
export function formatOffsetZoneName(offsetMinutes: number): string {
  if (offsetMinutes === 480) return "Singapore";
  return formatOffsetLabel(offsetMinutes);
}

/** Format seconds as "3m 12s" or "41s", or "—" when null. */
export function formatDuration(seconds: number | null | undefined): string {
  if (seconds === null || seconds === undefined || !Number.isFinite(seconds) || seconds < 0) return "—";
  const s = Math.round(seconds);
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  const rem = s % 60;
  return `${m}m ${String(rem).padStart(2, "0")}s`;
}
