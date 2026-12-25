// Pure telemetry wire decoding, tail-poll planning, validation, and merge logic.
// Framework-free so Node tests can import and verify it directly.

import type { Point, Series, Telemetry } from "./api";

/** Full resync period in milliseconds (5 minutes from the last successful full's dispatch). */
export const RESYNC_MS = 300_000;

export interface ExpectedTelemetry {
  device?: number;
  from: number;
  to: number;
  buckets: number;
  bucketMs: number;
}

export interface TelemetryWindowConfig {
  buckets: number;
  bucketMs: number;
  resyncMs?: number;
  /**
   * For the 15-minute range (bucketMs === 10s === poll cadence), a two-bucket jump
   * due to timer jitter near a boundary may fetch 3 buckets instead of forcing a full resync.
   */
  allowThreeBucketTail?: boolean;
}

export interface TelemetryWindowMachine {
  base: Telemetry | null;
  lastFullDispatchAt: number | null;
  lastFailed: boolean;
  forceFull: boolean;
}

export interface TelemetryFetchPlan {
  kind: "full" | "tail";
  /** Single clock sample A taken at dispatch. */
  dispatchAt: number;
  /** Published full-window start F = T - N * B. */
  windowFrom: number;
  /** Published full-window end T = alignedTo(A, B). */
  windowTo: number;
  /** Requested query `from`. */
  from: number;
  /** Requested query `to`. */
  to: number;
  /** Requested query `buckets`. */
  buckets: number;
  /** Integer bucket duration B in milliseconds. */
  bucketMs: number;
  /** Total published window bucket count N. */
  windowBuckets: number;
}

export type MergeResult =
  | { ok: true; data: Telemetry }
  | { ok: false; reason: "series_changed" | "invalid" };

export function alignToBucket(nowMs: number, bucketMs: number): number {
  return Math.ceil(nowMs / bucketMs) * bucketMs;
}

export function midpointOf(from: number, index: number, bucketMs: number): number {
  return from + Math.round((index + 0.5) * bucketMs);
}

function seriesKey(s: { endpoint: number; capability: string }): string {
  return `${s.endpoint}\0${s.capability}`;
}

function isPlainObject(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

function isFiniteNum(v: unknown): v is number {
  return typeof v === "number" && Number.isFinite(v);
}

/**
 * Decode and validate a gateway telemetry response (both `format: "compact-v1"`
 * and legacy object-point responses). Rejects unknown formats, malformed points,
 * duplicate series keys, out-of-grid midpoints, non-increasing times, non-finite
 * numbers, and non-positive or non-integral sample counts.
 */
export function decodeTelemetry(raw: unknown, expected?: ExpectedTelemetry): Telemetry {
  if (!isPlainObject(raw)) throw new Error("Telemetry payload must be an object");

  const format = raw.format;
  if (format !== undefined && format !== "compact-v1") {
    throw new Error(`Unsupported telemetry format: ${String(format)}`);
  }

  const from = raw.from;
  const to = raw.to;
  const bucketMs = raw.bucket_ms;
  if (!isFiniteNum(from) || !isFiniteNum(to) || !isFiniteNum(bucketMs) || to <= from || bucketMs <= 0) {
    throw new Error("Invalid telemetry time bounds");
  }

  let device: number | undefined;
  if (raw.device !== undefined) {
    if (!isFiniteNum(raw.device) || !Number.isInteger(raw.device)) {
      throw new Error("Invalid telemetry device id");
    }
    device = raw.device;
  }

  if (expected) {
    if (expected.device !== undefined && device !== undefined && device !== expected.device) {
      throw new Error("Telemetry device mismatch");
    }
    if (from !== expected.from || to !== expected.to) {
      throw new Error("Telemetry bounds mismatch");
    }
    if (Math.abs(bucketMs - expected.bucketMs) > 1e-6) {
      throw new Error("Telemetry bucket_ms mismatch");
    }
  }

  if (!Array.isArray(raw.series)) throw new Error("Telemetry series must be an array");

  const bucketCount = expected ? expected.buckets : Math.round((to - from) / bucketMs);
  if (!Number.isInteger(bucketCount) || bucketCount < 1) {
    throw new Error("Invalid telemetry bucket count");
  }

  const seenSeries = new Set<string>();
  const series: Series[] = [];

  for (const item of raw.series) {
    if (!isPlainObject(item)) throw new Error("Telemetry series entry must be an object");
    const endpoint = item.endpoint;
    const capability = item.capability;
    const unit = item.unit;
    const fidelity = item.fidelity;
    const rawPoints = item.points;

    if (!isFiniteNum(endpoint) || !Number.isInteger(endpoint) || endpoint < 0) {
      throw new Error("Invalid series endpoint");
    }
    if (typeof capability !== "string" || capability.length === 0) {
      throw new Error("Invalid series capability");
    }
    if (unit !== null && unit !== undefined && typeof unit !== "string") {
      throw new Error("Invalid series unit");
    }
    if (fidelity !== undefined && fidelity !== "reported" && fidelity !== "assumed") {
      throw new Error("Invalid series fidelity");
    }
    if (!Array.isArray(rawPoints)) throw new Error("Series points must be an array");

    const key = seriesKey({ endpoint, capability });
    if (seenSeries.has(key)) throw new Error(`Duplicate telemetry series key: ${endpoint}:${capability}`);
    seenSeries.add(key);

    const points: Point[] = [];
    let prevT = -Infinity;

    if (format === "compact-v1") {
      let prevIdx = -1;
      for (const tuple of rawPoints) {
        if (!Array.isArray(tuple) || tuple.length !== 5) {
          throw new Error("Compact point must be a 5-tuple");
        }
        const [idx, v, min, max, n] = tuple as unknown[];
        if (!isFiniteNum(idx) || !Number.isInteger(idx) || idx < 0 || idx >= bucketCount) {
          throw new Error("Compact point bucket index out of range");
        }
        if (idx <= prevIdx) throw new Error("Compact point indices must be strictly increasing");
        if (!isFiniteNum(v) || !isFiniteNum(min) || !isFiniteNum(max)) {
          throw new Error("Non-finite telemetry value");
        }
        if (min > max + 1e-9) throw new Error("Telemetry min exceeds max");
        if (!isFiniteNum(n) || !Number.isInteger(n) || n <= 0) {
          throw new Error("Telemetry sample count must be a positive integer");
        }
        const t = midpointOf(from, idx, bucketMs);
        if (t <= prevT) throw new Error("Telemetry timestamps must be strictly increasing");
        prevIdx = idx;
        prevT = t;
        points.push({ t, v, min, max, n });
      }
    } else {
      for (const pt of rawPoints) {
        if (!isPlainObject(pt)) throw new Error("Legacy point must be an object");
        const { t, v, min, max, n } = pt;
        if (!isFiniteNum(t) || !isFiniteNum(v) || !isFiniteNum(min) || !isFiniteNum(max)) {
          throw new Error("Non-finite telemetry point");
        }
        if (min > max + 1e-9) throw new Error("Telemetry min exceeds max");
        if (!isFiniteNum(n) || !Number.isInteger(n) || n <= 0) {
          throw new Error("Telemetry sample count must be a positive integer");
        }
        const idx = Math.round((t - from) / bucketMs - 0.5);
        if (idx < 0 || idx >= bucketCount) {
          throw new Error("Telemetry point outside requested window");
        }
        const expectedT = midpointOf(from, idx, bucketMs);
        if (t !== expectedT) {
          throw new Error("Telemetry point timestamp off requested grid");
        }
        if (t <= prevT) throw new Error("Telemetry timestamps must be strictly increasing");
        prevT = t;
        points.push({ t, v, min, max, n });
      }
    }

    const decodedSeries: Series = {
      endpoint,
      capability,
      unit: (unit ?? null) as string | null,
      points,
    };
    if (fidelity !== undefined) decodedSeries.fidelity = fidelity;
    series.push(decodedSeries);
  }

  const result: Telemetry = { from, to, bucket_ms: bucketMs, series };
  if (device !== undefined) result.device = device;
  return result;
}

/**
 * Decide whether the next dispatch is a full-window fetch or a 2-bucket
 * (or 3-bucket on 15m two-bucket jitter) tail fetch using one clock sample `A`.
 */
export function planTelemetryFetch(
  state: TelemetryWindowMachine,
  config: TelemetryWindowConfig,
  nowMs: number,
): TelemetryFetchPlan {
  const N = config.buckets;
  const B = config.bucketMs;
  const resyncMs = config.resyncMs ?? RESYNC_MS;
  const A = nowMs;
  const T = alignToBucket(A, B);
  const F = T - N * B;

  const full = (): TelemetryFetchPlan => ({
    kind: "full",
    dispatchAt: A,
    windowFrom: F,
    windowTo: T,
    from: F,
    to: T,
    buckets: N,
    bucketMs: B,
    windowBuckets: N,
  });

  if (
    state.forceFull ||
    state.lastFailed ||
    !state.base ||
    state.lastFullDispatchAt === null ||
    A - state.lastFullDispatchAt >= resyncMs ||
    T < state.base.to ||
    state.base.bucket_ms !== B
  ) {
    return full();
  }

  const delta = T - state.base.to;
  if (delta % B !== 0) return full();
  const stepBuckets = delta / B;

  if ((stepBuckets === 0 || stepBuckets === 1) && N >= 2) {
    const tailBuckets = 2;
    return {
      kind: "tail",
      dispatchAt: A,
      windowFrom: F,
      windowTo: T,
      from: T - tailBuckets * B,
      to: T,
      buckets: tailBuckets,
      bucketMs: B,
      windowBuckets: N,
    };
  }

  if (config.allowThreeBucketTail && stepBuckets === 2 && N >= 3) {
    const tailBuckets = 3;
    return {
      kind: "tail",
      dispatchAt: A,
      windowFrom: F,
      windowTo: T,
      from: T - tailBuckets * B,
      to: T,
      buckets: tailBuckets,
      bucketMs: B,
      windowBuckets: N,
    };
  }

  return full();
}

/**
 * Pure merge of a validated tail response onto `base`.
 * Never mutates `base`, its series arrays, or any `Point` object (safe for frozen pins).
 * Returns `{ ok: false, reason: "series_changed" }` if series membership or metadata changed.
 */
export function mergeTelemetryTail(
  base: Telemetry,
  tail: Telemetry,
  plan: TelemetryFetchPlan,
): MergeResult {
  if (
    plan.kind !== "tail" ||
    tail.from !== plan.from ||
    tail.to !== plan.to ||
    tail.bucket_ms !== plan.bucketMs ||
    base.bucket_ms !== plan.bucketMs
  ) {
    return { ok: false, reason: "invalid" };
  }

  if (tail.series.length !== base.series.length) {
    return { ok: false, reason: "series_changed" };
  }

  const tailByKey = new Map<string, Series>();
  for (const s of tail.series) {
    tailByKey.set(seriesKey(s), s);
  }

  const cutoff = tail.from;
  const mergedSeries: Series[] = [];

  for (const bs of base.series) {
    const ts = tailByKey.get(seriesKey(bs));
    if (!ts || ts.unit !== bs.unit || ts.fidelity !== bs.fidelity) {
      return { ok: false, reason: "series_changed" };
    }

    const kept = bs.points.filter((p) => p.t >= plan.windowFrom && p.t < cutoff);
    const mergedPoints = kept.length === 0 ? [...ts.points] : [...kept, ...ts.points];
    if (mergedPoints.length > plan.windowBuckets) {
      return { ok: false, reason: "invalid" };
    }

    const nextSeries: Series = {
      endpoint: bs.endpoint,
      capability: bs.capability,
      unit: bs.unit,
      points: mergedPoints,
    };
    if (bs.fidelity !== undefined) nextSeries.fidelity = bs.fidelity;
    mergedSeries.push(nextSeries);
  }

  const data: Telemetry = {
    from: plan.windowFrom,
    to: plan.windowTo,
    bucket_ms: plan.bucketMs,
    series: mergedSeries,
  };
  if (base.device !== undefined) data.device = base.device;
  else if (tail.device !== undefined) data.device = tail.device;

  return { ok: true, data };
}
