const clock = new Intl.DateTimeFormat(undefined, { hour: "2-digit", minute: "2-digit", hour12: false });
const clockSeconds = new Intl.DateTimeFormat(undefined, {
  hour: "2-digit",
  minute: "2-digit",
  second: "2-digit",
  hour12: false,
});
const day = new Intl.DateTimeFormat(undefined, { weekday: "short", hour: "2-digit", minute: "2-digit", hour12: false });

export const time = (t: number) => clock.format(t);
export const timeWithSeconds = (t: number) => clockSeconds.format(t);
export const dayAndTime = (t: number) => day.format(t);

/** "just now", "12 s ago", "4 min ago", "3 h ago". */
export function ago(t: number, now: number): string {
  const seconds = Math.max(0, Math.round((now - t) / 1000));
  if (seconds < 3) return "just now";
  if (seconds < 90) return `${seconds} s ago`;
  const minutes = Math.round(seconds / 60);
  if (minutes < 90) return `${minutes} min ago`;
  return `${Math.round(minutes / 60)} h ago`;
}

export function fixed(value: number | null | undefined, digits = 1): string {
  return value === null || value === undefined || Number.isNaN(value) ? "--" : value.toFixed(digits);
}

/** No space before %, a non-breaking space before every other unit. */
export function withUnit(text: string, unit: string | null | undefined): string {
  if (!unit) return text;
  return unit === "%" ? `${text}%` : `${text}\u00a0${unit}`;
}

export function percent(value: number, digits = 0): string {
  return `${value.toFixed(digits)}%`;
}

const DECIMAL = ["", "k", "M", "G", "T", "P"];
const BINARY = ["", "Ki", "Mi", "Gi", "Ti", "Pi"];

export interface Scale {
  /** Divide by this. */
  divisor: number;
  prefix: string;
}

export function scaleFor(value: number, binary = false): Scale {
  const base = binary ? 1024 : 1000;
  const prefixes = binary ? BINARY : DECIMAL;
  let i = 0;
  let amount = Math.abs(value);
  while (i < prefixes.length - 1 && amount >= base) {
    amount /= base;
    i++;
  }
  return { divisor: base ** i, prefix: prefixes[i]! };
}

/**
 * Bytes or bytes per second, three significant figures with the decimals fixed
 * for each prefix, so a value keeps its width between samples. The prefix is
 * chosen after rounding: 999 999 B/s is "1.00 MB/s", never "1000 kB/s".
 * Memory is binary (GiB), disks and rates decimal (GB, MB/s).
 */
export function bytes(value: number, unit = "B", binary = false): string {
  let { divisor, prefix } = scaleFor(value, binary);
  let amount = value / divisor;
  const digits = (a: number) => (divisor === 1 ? 0 : Math.abs(a) < 10 ? 2 : Math.abs(a) < 100 ? 1 : 0);
  let text = amount.toFixed(digits(amount));
  if (Math.abs(Number(text)) >= 1000 && prefix !== (binary ? BINARY : DECIMAL).at(-1)) {
    const base = binary ? 1024 : 1000;
    const prefixes = binary ? BINARY : DECIMAL;
    divisor *= base;
    prefix = prefixes[prefixes.indexOf(prefix) + 1]!;
    amount = value / divisor;
    text = amount.toFixed(digits(amount));
  }
  return `${text}\u00a0${prefix}${unit}`;
}

/** Tick labels for one byte axis: one prefix and one number of decimals for every tick. */
export function byteTicks(ticks: number[], unit = "B", binary = false): string[] {
  const top = Math.max(...ticks.map(Math.abs), 0);
  const { divisor, prefix } = scaleFor(top, binary);
  const decimals = (v: number) => [0, 1, 2].find((d) => Math.abs(Number(v.toFixed(d)) - v) < 1e-6) ?? 2;
  const digits = divisor === 1 ? 0 : Math.max(...ticks.map((t) => decimals(t / divisor)));
  return ticks.map((t) => (t === 0 ? "0" : `${(t / divisor).toFixed(digits)}\u00a0${prefix}${unit}`));
}
