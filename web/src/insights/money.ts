// Exact decimal arithmetic in bigint minor units (CONTRACT.md §2.1 & §5.2).
// Money never passes through JavaScript Number.

export const MASK = "••••";
export const TRUE_MINUS = "−";

const CURRENCY_SYMBOL: Record<string, string> = {
  SGD: "S$",
  USD: "US$",
};

export function currencySymbol(ccy: string): string {
  return CURRENCY_SYMBOL[ccy] ?? `${ccy} `;
}

/** Parse a decimal money string (at most 2 fraction digits) into signed bigint cents. */
export function parseMoneyCents(value: string | null | undefined): bigint | null {
  if (value === null || value === undefined) return null;
  const trimmed = value.trim();
  const match = /^([+−-])?(\d+)(?:\.(\d{1,2}))?$/.exec(trimmed);
  if (!match) return null;
  const sign = match[1] === "-" || match[1] === TRUE_MINUS ? -1n : 1n;
  const whole = BigInt(match[2]!);
  const fracRaw = match[3] ?? "";
  const frac = BigInt(fracRaw.padEnd(2, "0"));
  const cents = whole * 100n + frac;
  return cents === 0n ? 0n : sign * cents;
}

/** Convert signed bigint cents to canonical ASCII decimal string with 2 fraction digits. */
export function centsToMoney(cents: bigint): string {
  const neg = cents < 0n;
  const abs = neg ? -cents : cents;
  const whole = abs / 100n;
  const frac = (abs % 100n).toString().padStart(2, "0");
  return `${neg ? "-" : ""}${whole.toString()}.${frac}`;
}

/** Exact sum of nullable Money values. Returns null when every input is null/invalid. */
export function sumMoneyCents(values: readonly (string | bigint | null | undefined)[]): bigint | null {
  let acc = 0n;
  let count = 0;
  for (const v of values) {
    if (v === null || v === undefined) continue;
    const c = typeof v === "bigint" ? v : parseMoneyCents(v);
    if (c === null) continue;
    acc += c;
    count++;
  }
  return count > 0 ? acc : null;
}

function groupThousands(digits: string): string {
  if (digits.length <= 3) return digits;
  let out = "";
  const rem = digits.length % 3;
  if (rem > 0) out += digits.slice(0, rem);
  for (let i = rem; i < digits.length; i += 3) {
    if (out.length > 0) out += ",";
    out += digits.slice(i, i + 3);
  }
  return out;
}

export interface FormatMoneyOptions {
  decimals?: 0 | 2;
  signed?: boolean;
  hide?: boolean;
}

/**
 * Format a Money string or bigint cents with currency symbol, thousands grouping
 * and a true minus sign. Null never becomes zero.
 */
export function formatMoney(
  value: string | bigint | null | undefined,
  ccy: string,
  opts: FormatMoneyOptions = {},
): string {
  if (value === null || value === undefined) return "—";
  const cents = typeof value === "bigint" ? value : parseMoneyCents(value);
  if (cents === null) return "—";
  const sym = currencySymbol(ccy);
  if (opts.hide) return `${sym}${MASK}`;

  const decimals = opts.decimals ?? 2;
  const neg = cents < 0n;
  const abs = neg ? -cents : cents;

  if (decimals === 0) {
    const rounded = (abs + 50n) / 100n;
    const prefix = rounded === 0n ? "" : neg ? TRUE_MINUS : opts.signed ? "+" : "";
    return `${prefix}${sym}${groupThousands(rounded.toString())}`;
  }

  const whole = abs / 100n;
  const frac = (abs % 100n).toString().padStart(2, "0");
  const prefix = abs === 0n ? "" : neg ? TRUE_MINUS : opts.signed ? "+" : "";
  return `${prefix}${sym}${groupThousands(whole.toString())}.${frac}`;
}

/** Format chart axis tick money values. Masked when hide is active. */
export function formatMoneyAxis(cents: bigint, ccy: string, hide = false, compact = false): string {
  const sym = currencySymbol(ccy);
  if (hide) return `${sym}${MASK}`;
  const neg = cents < 0n;
  const abs = neg ? -cents : cents;
  const prefix = abs === 0n ? "" : neg ? TRUE_MINUS : "";
  if (compact && abs >= 100_000n) {
    // >= 1,000.00 major units: show e.g. S$120k or S$1.5k
    const tenthsK = (abs + 5_000n) / 10_000n;
    const wholeK = tenthsK / 10n;
    const remK = tenthsK % 10n;
    const num = remK === 0n ? groupThousands(wholeK.toString()) : `${groupThousands(wholeK.toString())}.${remK.toString()}`;
    return `${prefix}${sym}${num}k`;
  }
  const whole = (abs + 50n) / 100n;
  return `${prefix}${sym}${groupThousands(whole.toString())}`;
}

/** Validate and normalize user money input to canonical decimal string (2 fraction digits). */
export function parseUserMoneyInput(
  input: string,
  opts: { allowZero?: boolean; maxMajor?: bigint } = {},
): string | null {
  const trimmed = input.trim();
  if (!/^(?:\d{1,3}(?:,\d{3})+|\d+)(?:\.\d{1,2})?$/.test(trimmed)) return null;
  const clean = trimmed.replaceAll(",", "");
  const cents = parseMoneyCents(clean);
  if (cents === null) return null;
  const min = opts.allowZero ? 0n : 1n;
  const maxCents = (opts.maxMajor ?? 9_999_999n) * 100n;
  if (cents < min || cents > maxCents) return null;
  return centsToMoney(cents);
}

/** Validate user price input: positive decimal Rate, up to 8 fraction digits, <= 99,999,999. */
export function parseUserPriceInput(input: string): string | null {
  const trimmed = input.trim();
  if (!/^(?:\d{1,3}(?:,\d{3})+|\d+)(?:\.\d{1,8})?$/.test(trimmed)) return null;
  const clean = trimmed.replaceAll(",", "");
  const [wholeRaw, fracRaw = ""] = clean.split(".");
  const whole = BigInt(wholeRaw!);
  const scaled = whole * 100_000_000n + BigInt(fracRaw.padEnd(8, "0"));
  if (scaled <= 0n || scaled > 99_999_999n * 100_000_000n) return null;
  // Preserve normalized decimal text without leading zeros (keep at least 1 digit before dot).
  const normWhole = whole.toString();
  return fracRaw.length > 0 ? `${normWhole}.${fracRaw}` : normWhole;
}

/** Format a server Percent integer. Passes value through; masks when hide=true. */
export function formatPercent(
  value: number | null | undefined,
  opts: { signed?: boolean; hide?: boolean; suffix?: string } = {},
): string {
  if (value === null || value === undefined || !Number.isFinite(value)) return "—";
  if (opts.hide) return MASK;
  const suffix = opts.suffix ?? "%";
  if (value < 0) return `${TRUE_MINUS}${Math.abs(value)}${suffix}`;
  if (value > 0 && opts.signed) return `+${value}${suffix}`;
  return `${value}${suffix}`;
}

/** Pass server Share string ("58.0") through untouched with %. */
export function formatShare(share: string | null | undefined, hide = false): string {
  if (share === null || share === undefined || share === "") return "—";
  if (hide) return MASK;
  return `${share}%`;
}

/** Pass server signed percent string ("+47.7", "-16.0") through with true minus. */
export function formatSignedPercentString(pctStr: string | null | undefined, hide = false): string {
  if (pctStr === null || pctStr === undefined || pctStr === "") return "—";
  if (hide) return MASK;
  const trimmed = pctStr.trim();
  const display = trimmed.startsWith("-") ? `${TRUE_MINUS}${trimmed.slice(1)}` : trimmed;
  return display.endsWith("%") ? display : `${display}%`;
}

/** Format a Rate string (FX, unit price). */
export function formatRate(rate: string | null | undefined, hide = false): string {
  if (rate === null || rate === undefined || rate === "") return "—";
  if (hide) return MASK;
  return rate.trim().replace(/^-/, TRUE_MINUS);
}

/** Format a unit price Rate with currency symbol (keeps precision up to 8 decimals, at least 2). */
export function formatUnitPrice(rate: string | null | undefined, ccy: string, hide = false): string {
  if (rate === null || rate === undefined || rate === "") return "—";
  const sym = currencySymbol(ccy);
  if (hide) return `${sym}${MASK}`;
  const trimmed = rate.trim();
  const match = /^(-)?(\d+)(?:\.(\d+))?$/.exec(trimmed);
  if (!match) return `${sym}${trimmed}`;
  const neg = Boolean(match[1]);
  const whole = groupThousands(match[2]!);
  const rawFrac = match[3] ?? "";
  // Trim trailing zeros beyond 2 decimals, pad to at least 2 decimals.
  let frac = rawFrac.replace(/0+$/, "");
  if (frac.length < 2) frac = frac.padEnd(2, "0");
  return `${neg ? TRUE_MINUS : ""}${sym}${whole}.${frac}`;
}

/** Format a holding quantity string cleanly without losing decimals. */
export function formatQuantity(qty: string | null | undefined, hide = false): string {
  if (qty === null || qty === undefined || qty === "") return "—";
  if (hide) return MASK;
  const trimmed = qty.trim();
  const match = /^(-)?(\d+)(?:\.(\d+))?$/.exec(trimmed);
  if (!match) return trimmed;
  const neg = Boolean(match[1]);
  const whole = groupThousands(match[2]!);
  const frac = (match[3] ?? "").replace(/0+$/, "");
  return `${neg ? TRUE_MINUS : ""}${whole}${frac ? `.${frac}` : ""}`;
}

/** Format integer counts with thousands grouping and true minus. */
export function formatInteger(value: number | null | undefined, signed = false): string {
  if (value === null || value === undefined || !Number.isFinite(value)) return "—";
  const rounded = Math.trunc(value);
  const neg = rounded < 0;
  const abs = Math.abs(rounded);
  const prefix = abs === 0 ? "" : neg ? TRUE_MINUS : signed ? "+" : "";
  return `${prefix}${groupThousands(String(abs))}`;
}

/** Format provider part usage; never turns null into zero. */
export function formatUsage(
  usage: { value: string; unit: string; kind: "sum" | "level" } | null | undefined,
): string {
  if (!usage) return "—";
  const trimmed = usage.value.trim();
  const unitLower = usage.unit.toLowerCase();
  const intMatch = /^(\d+)(?:\.(\d+))?$/.exec(trimmed);
  if (unitLower === "tokens" && intMatch) {
    const whole = BigInt(intMatch[1]!);
    if (whole >= 1_000_000n) {
      const tenthsM = (whole + 50_000n) / 100_000n;
      const m = tenthsM / 10n;
      const r = tenthsM % 10n;
      return `${groupThousands(m.toString())}${m >= 100n || r === 0n ? "" : `.${r.toString()}`} M`;
    }
    if (whole >= 1_000n) {
      const tenthsK = (whole + 50n) / 100n;
      const k = tenthsK / 10n;
      const r = tenthsK % 10n;
      return `${groupThousands(k.toString())}${r === 0n ? "" : `.${r.toString()}`} k`;
    }
    return `${groupThousands(whole.toString())} tokens`;
  }
  const numPart = intMatch
    ? `${groupThousands(intMatch[1]!)}${intMatch[2] && !/^0+$/.test(intMatch[2]) ? `.${intMatch[2].replace(/0+$/, "")}` : ""}`
    : trimmed;
  if (unitLower === "hours") return `${numPart} h`;
  if (unitLower === "gb") return `${numPart} GB`;
  if (unitLower === "zones") return `${numPart} ${numPart === "1" ? "zone" : "zones"}`;
  return `${numPart} ${usage.unit}`;
}

/** Convert masked characters into screen-reader friendly spoken text. */
export function spokenText(text: string): string {
  return text.replaceAll(MASK, "amount hidden");
}

/** Format bigint cents scaled into a safe chart plotting number (display still uses bigint). */
export function centsToPlotNumber(cents: bigint): number {
  return Number(cents) / 100;
}

const CCY_TOKEN = "(?:S\\$|US\\$|[$€£¥]|SGD|USD|EUR|GBP|JPY)";
/**
 * Text that reads as an amount: digits next to a currency, any decimal or grouped number, "1.2k",
 * or a whole number standing on its own. Digits that belong to a name ("7-Eleven", "3M") do not count.
 */
const AMOUNT_TEXT = new RegExp(
  [
    `[+−-]?${CCY_TOKEN}\\s*[+−-]?\\p{Nd}[\\p{Nd}.,' ]*k?`,
    `[+−-]?\\p{Nd}[\\p{Nd}.,']*\\s*${CCY_TOKEN}(?!\\p{L})`,
    `[+−-]?\\p{Nd}*[.,]\\p{Nd}[\\p{Nd}.,']*k?`,
    `[+−-]?\\p{Nd}+k(?![\\p{L}\\p{Nd}])`,
    `(?<![\\p{L}\\p{Nd}])\\p{Nd}+(?![\\p{L}\\p{Nd}]|-\\p{L})`,
  ].join("|"),
  "giu",
);

/** Remove everything that reads as an amount, so hidden figures cannot be matched by a search. */
export function stripAmountText(text: string): string {
  return text.normalize("NFKC").replace(AMOUNT_TEXT, " ");
}

/** True when search text looks like an amount and must be masked while amounts are hidden (§5.2). */
export function looksLikeAmount(text: string): boolean {
  const normal = text.normalize("NFKC");
  return stripAmountText(normal) !== normal;
}

export interface SearchableRow {
  merchant: string;
  note: string;
  label: string;
  amount: string;
}

/**
 * Match one ledger row against search text. While amounts are hidden the amount is not searchable, amounts
 * inside merchants are removed first, and text with digits never reaches the note, so results reveal no figure.
 */
export function matchesSearch(row: SearchableRow, query: string, hide: boolean): boolean {
  if (!hide) {
    const q = query.trim().toLowerCase();
    return q === "" || `${row.merchant} ${row.note} ${row.label} ${row.amount}`.toLowerCase().includes(q);
  }
  const q = query.normalize("NFKC").trim().toLowerCase();
  if (q === "") return true;
  if (looksLikeAmount(q)) return false;
  const parts = [stripAmountText(row.merchant), row.label];
  if (!/\p{Nd}/u.test(q)) parts.push(stripAmountText(row.note));
  return parts.join(" ").toLowerCase().includes(q);
}
