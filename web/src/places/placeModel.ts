// Pure place-monitoring model: visits, moments, bucket alignment & labels,
// empty-bucket classification, unit grouping, current extremes, and peaks.
// Plain erasable TypeScript: imports only types from ../api and ../locations.

import type { Device } from "../api.ts";
import type { Catalog, Placement, Room, Site } from "../locations.ts";
import {
  DEFAULT_MAX_AGE_MS,
  HOST_LIVE_MAX_AGE_MS,
  HOST_METRIC_SPECS,
  type HostMetricKey,
  type PlaceHours,
  displayUnitOf,
  formatAgeDuration,
  formatMetricNumber,
  scaleMetricValue,
} from "./metrics.ts";

export interface TimeSpan {
  from: number;
  to: number | null;
}

export interface ClosedTimeSpan {
  from: number;
  to: number;
}

export interface PlacePlacementSpan {
  device_id: number;
  retired: boolean;
  kind: "placed" | "unassigned" | "unknown";
  site_id: number | null;
  room_id: number | null;
  from: number;
  to: number | null;
  since_at_least: boolean;
  from_revision?: number | null;
  to_revision?: number | null;
}

export interface PlacePlacementsResponse {
  known_since: number;
  from: number;
  to: number;
  spans: PlacePlacementSpan[];
  place: { ever_occupied: boolean } | null;
  truncated: boolean;
}

export interface PlaceBucketSeries {
  kind: "capability" | "ratio";
  endpoint: number;
  capability: string;
  unit: string | null;
  samples: number;
  last_at: number | null;
  points: [index: number, avg: number, min: number, max: number, n: number][];
  peak_at: number[];
}

export interface PlaceBucketDevice {
  device: number;
  current: boolean;
  retired: boolean;
  visits: TimeSpan[];
  unknown: ClosedTimeSpan[];
  series: PlaceBucketSeries[];
}

export interface PlaceTelemetryBucketsResponse {
  mode: "buckets";
  format: "compact-v1";
  place: string;
  from: number;
  to: number;
  bucket_ms: number;
  devices: PlaceBucketDevice[];
  next_after_device: number | null;
}

export type PointReadingReason = "ok" | "outside" | "missing" | "unknown" | "unsupported";

export interface PlacePointReading {
  kind: "capability" | "ratio";
  endpoint: number | null;
  capability: string;
  unit: string | null;
  value: number | null;
  sample_at: number | null;
  age_ms: number | null;
  fresh: boolean;
  reason: PointReadingReason;
}

export interface PlacePointDevice {
  device: number;
  retired: boolean;
  inside: boolean | null;
  visit: TimeSpan | null;
  readings: PlacePointReading[];
}

export interface PlacePointMoment {
  at: number;
  devices: PlacePointDevice[];
}

export interface PlaceTelemetryPointsResponse {
  mode: "points";
  place: string;
  max_age_ms: number;
  moments: PlacePointMoment[];
  next_after_device: number | null;
}

export interface DeviceMeasurementEntry {
  endpoint: number;
  capability: string;
  label: string | null;
  unit: string | null;
  type: "bool" | "int" | "float" | "text";
  fidelity: "reported" | "assumed";
  reported_at: number | null;
  first_at: number | null;
  last_at: number | null;
  samples: number;
}

export interface DeviceMeasurementsResponse {
  device: number;
  from: number;
  to: number;
  measurements: DeviceMeasurementEntry[];
}

export interface PlaceManyEntry {
  device_id: number;
  site_id: number | null;
  room_id: number | null;
}

export interface PlaceManyMoved {
  device_id: number;
  from: { site_id: number | null; room_id: number | null };
}

export interface PlaceManyResponse {
  revision: number;
  changed: boolean;
  id: number;
  moved: PlaceManyMoved[];
  unchanged: number[];
}

/** Inclusive start, exclusive end: from <= ts < to (or to === null). */
export function isInsideVisit(visit: TimeSpan, ts: number): boolean {
  return ts >= visit.from && (visit.to === null || ts < visit.to);
}

/** Any overlap between half-open [bucketStart, bucketEnd) and visit [from, to). */
export function visitOverlapsBucket(visit: TimeSpan, bucketStart: number, bucketEnd: number): boolean {
  return visit.from < bucketEnd && (visit.to === null || visit.to > bucketStart);
}

/** Any overlap between half-open [bucketStart, bucketEnd) and closed-bound unknown [from, to). */
export function unknownOverlapsBucket(span: ClosedTimeSpan, bucketStart: number, bucketEnd: number): boolean {
  return span.from < bucketEnd && span.to > bucketStart;
}

/** Build the 25 (24h) or 13 (1h) inspection instants in strictly ascending order (oldest first, now last). */
export function buildMoments(now: number, hours: PlaceHours): number[] {
  const stepMs = hours === 1 ? 300_000 : 3_600_000;
  const count = hours === 1 ? 13 : 25;
  const moments: number[] = [];
  for (let k = count - 1; k >= 0; k--) {
    moments.push(now - k * stepMs);
  }
  return moments;
}

/** Match returned point-mode moments to requested slider positions strictly by timestamp `at`. */
export function matchMomentsByTimestamp(
  requestedInstants: readonly number[],
  responseMoments: readonly PlacePointMoment[],
): (PlacePointMoment | undefined)[] {
  const byAt = new Map<number, PlacePointMoment>();
  for (const m of responseMoments) {
    byAt.set(m.at, m);
  }
  return requestedInstants.map((at) => byAt.get(at));
}

/**
 * Step from an arbitrary timestamp (on-grid or off-grid) to the closest strictly earlier (-1)
 * or strictly later (+1) instant in an ascending `moments` array.
 */
export function stepMomentIndex(
  moments: readonly number[],
  currentAt: number,
  delta: -1 | 1,
): number {
  if (moments.length === 0) return 0;
  if (delta < 0) {
    for (let i = moments.length - 1; i >= 0; i--) {
      if (moments[i]! < currentAt) return i;
    }
    return 0;
  }
  for (let i = 0; i < moments.length; i++) {
    if (moments[i]! > currentAt) return i;
  }
  return moments.length - 1;
}

export interface AlignedBucketWindow {
  from: number;
  to: number;
  buckets: number;
  bucketMs: number;
  lastBucketPartial: boolean;
}

/** Aligned trend window matching contract §4.3: 24 hourly buckets or 12 five-minute buckets. */
export function buildBucketWindow(now: number, hours: PlaceHours): AlignedBucketWindow {
  const bucketMs = hours === 1 ? 300_000 : 3_600_000;
  const buckets = hours === 1 ? 12 : 24;
  const to = Math.ceil(now / bucketMs) * bucketMs;
  const from = to - buckets * bucketMs;
  const lastBucketPartial = now < to;
  return { from, to, buckets, bucketMs, lastBucketPartial };
}

export type EmptyBucketKind = "no_reading" | "not_known" | "outside_placement";

export const EMPTY_BUCKET_LABELS: Record<EmptyBucketKind, string> = {
  no_reading: "No reading",
  not_known: "Not known",
  outside_placement: "Outside placement",
};

/** Classify an empty bucket per contract §4.2: visit -> No reading; unknown -> Not known; else Outside placement. */
export function classifyEmptyBucket(
  bucketStart: number,
  bucketEnd: number,
  visits: readonly TimeSpan[],
  unknown: readonly ClosedTimeSpan[],
): EmptyBucketKind {
  if (visits.some((v) => visitOverlapsBucket(v, bucketStart, bucketEnd))) {
    return "no_reading";
  }
  if (unknown.some((u) => unknownOverlapsBucket(u, bucketStart, bucketEnd))) {
    return "not_known";
  }
  return "outside_placement";
}

export function emptyBucketLabel(
  bucketStart: number,
  bucketEnd: number,
  visits: readonly TimeSpan[],
  unknown: readonly ClosedTimeSpan[],
): string {
  return EMPTY_BUCKET_LABELS[classifyEmptyBucket(bucketStart, bucketEnd, visits, unknown)];
}

export interface BucketSpanDescription {
  bucketStart: number;
  bucketEnd: number;
  effectiveStart: number;
  effectiveEnd: number;
  clippedStart: boolean;
  clippedEnd: boolean;
  isPartial: boolean;
  clipNote: string | null;
  spanLabel: string;
}

export type TimeFormatter = (ms: number) => string;

const clockFmt = new Intl.DateTimeFormat("en-GB", {
  hour: "2-digit",
  minute: "2-digit",
  hour12: false,
});

export function formatClock(ms: number): string {
  return clockFmt.format(ms);
}

/**
 * Describe a bucket's span including any clipping from the visit's real start/end or from `now`.
 * Uses the visit's boundary (e.g. "from 20:14"), never the first sample's timestamp.
 */
export function describeBucketSpan(
  bucketStart: number,
  bucketEnd: number,
  now: number,
  visits: readonly TimeSpan[],
  fmtTime: TimeFormatter = formatClock,
): BucketSpanDescription {
  const overlapping = visits.filter((v) => visitOverlapsBucket(v, bucketStart, bucketEnd));
  const cappedEnd = now > bucketStart && now < bucketEnd ? now : bucketEnd;

  // Clip each overlapping visit individually and merge only contiguous/overlapping segments so
  // disjoint visits inside one bucket stay separate instead of pretending to be continuous (A8).
  const clippedSegments: { start: number; end: number }[] = [];
  if (overlapping.length > 0) {
    const raw = overlapping
      .map((v) => {
        const s = Math.max(bucketStart, v.from);
        const e = Math.min(cappedEnd, v.to === null ? cappedEnd : v.to);
        return { start: s, end: Math.max(s, e) };
      })
      .sort((a, b) => a.start - b.start);
    for (const seg of raw) {
      const prev = clippedSegments[clippedSegments.length - 1];
      if (prev && seg.start <= prev.end) {
        prev.end = Math.max(prev.end, seg.end);
      } else {
        clippedSegments.push({ ...seg });
      }
    }
  }

  let effectiveStart = bucketStart;
  let effectiveEnd = cappedEnd;
  if (clippedSegments.length > 0) {
    effectiveStart = clippedSegments[0]!.start;
    effectiveEnd = clippedSegments[clippedSegments.length - 1]!.end;
  }

  const clippedStart = effectiveStart > bucketStart;
  const clippedEnd = effectiveEnd < bucketEnd;
  const hasDisjointVisits = clippedSegments.length > 1;
  const isPartial = clippedStart || clippedEnd || hasDisjointVisits;

  let clipNote: string | null = null;
  if (hasDisjointVisits) {
    clipNote = clippedSegments.map((s) => `${fmtTime(s.start)}–${fmtTime(s.end)}`).join(", ");
  } else if (clippedStart && clippedEnd) {
    clipNote = `from ${fmtTime(effectiveStart)} until ${fmtTime(effectiveEnd)}`;
  } else if (clippedStart) {
    clipNote = `from ${fmtTime(effectiveStart)}`;
  } else if (clippedEnd) {
    clipNote = `until ${fmtTime(effectiveEnd)}`;
  }

  const baseSpan = `${fmtTime(bucketStart)}–${fmtTime(bucketEnd)}`;
  const spanLabel = clipNote ? `${baseSpan} (${clipNote})` : baseSpan;

  return {
    bucketStart,
    bucketEnd,
    effectiveStart,
    effectiveEnd,
    clippedStart,
    clippedEnd,
    isPartial,
    clipNote,
    spanLabel,
  };
}

export function formatBucketAverageLabel(
  span: BucketSpanDescription,
  n: number,
): string {
  const countWord = n === 1 ? "1 reading" : `${n} readings`;
  return `Average during ${span.spanLabel} · ${countWord}`;
}

export function formatBucketMaximumLabel(
  span: BucketSpanDescription,
  peakAt: number | null,
  fmtTime: TimeFormatter = formatClock,
): string {
  return peakAt !== null
    ? `Maximum during ${span.spanLabel} at ${fmtTime(peakAt)}`
    : `Maximum during ${span.spanLabel}`;
}

/** Group items by unit (preserving null as its own unit key); largest distinct-device group wins, tie-breaking by lowest deviceId. */
export interface UnitGroupItem {
  deviceId: number;
  unit: string | null;
}

export interface UnitGroupResult<T extends UnitGroupItem> {
  primaryUnit: string | null;
  hasPrimary: boolean;
  comparable: T[];
  incomparable: T[];
  groups: Map<string, T[]>;
}

const NULL_UNIT_KEY = "\0null";
function unitGroupKey(u: string | null): string {
  return u === null ? NULL_UNIT_KEY : u;
}

export function groupByComparableUnit<T extends UnitGroupItem>(items: readonly T[]): UnitGroupResult<T> {
  const groups = new Map<string, T[]>();
  const rawUnits = new Map<string, string | null>();
  const deviceSets = new Map<string, Set<number>>();
  const minDeviceId = new Map<string, number>();

  for (const item of items) {
    const k = unitGroupKey(item.unit);
    let list = groups.get(k);
    if (!list) {
      list = [];
      groups.set(k, list);
      rawUnits.set(k, item.unit);
      deviceSets.set(k, new Set());
      minDeviceId.set(k, item.deviceId);
    }
    list.push(item);
    deviceSets.get(k)!.add(item.deviceId);
    if (item.deviceId < minDeviceId.get(k)!) {
      minDeviceId.set(k, item.deviceId);
    }
  }

  let primaryKey: string | null = null;
  let bestCount = -1;
  let bestMinId = Infinity;
  for (const [k, set] of deviceSets.entries()) {
    const count = set.size;
    const lowId = minDeviceId.get(k) ?? Infinity;
    if (count > bestCount || (count === bestCount && lowId < bestMinId)) {
      primaryKey = k;
      bestCount = count;
      bestMinId = lowId;
    }
  }

  const hasPrimary = primaryKey !== null;
  const primaryUnit = primaryKey !== null ? (rawUnits.get(primaryKey) ?? null) : null;
  const comparable: T[] = [];
  const incomparable: T[] = [];
  for (const item of items) {
    if (hasPrimary && unitGroupKey(item.unit) === primaryKey) comparable.push(item);
    else incomparable.push(item);
  }
  return { primaryUnit, hasPrimary, comparable, incomparable, groups };
}

export const POINT_NON_READING_LABELS: Record<Exclude<PointReadingReason, "ok">, string> = {
  outside: "Not here then",
  missing: "No reading",
  unsupported: "Not measured by this device",
  unknown: "Not known",
};

export interface MomentReadingSummary {
  deviceId: number;
  retired: boolean;
  inside: boolean | null;
  endpoint: number | null;
  kind: "capability" | "ratio";
  capability: string;
  unit: string | null;
  value: number | null;
  scaledValue: number | null;
  sampleAt: number | null;
  ageMs: number | null;
  fresh: boolean;
  reason: PointReadingReason;
  comparable: boolean;
  note: string;
  displayText: string;
}

export interface MomentMetricSummary {
  at: number;
  insideCount: number;
  freshCount: number;
  unknownCount: number;
  primaryUnit: string | null;
  rows: MomentReadingSummary[];
  leaders: MomentReadingSummary[];
}

export function formatReadingWithAge(
  reading: Pick<PlacePointReading, "kind" | "unit" | "value" | "sample_at" | "age_ms" | "fresh" | "reason">,
  fmtTime: TimeFormatter = formatClock,
): string {
  if (reading.reason !== "ok" || reading.value === null) {
    return POINT_NON_READING_LABELS[reading.reason === "ok" ? "missing" : reading.reason];
  }
  const formattedVal = formatMetricNumber(reading.value, reading.unit, reading.kind);
  const sampleTime = reading.sample_at !== null ? fmtTime(reading.sample_at) : "";
  const ageText = reading.age_ms !== null ? formatAgeDuration(reading.age_ms) : "";
  if (reading.fresh) {
    if (reading.age_ms === 0) return `${formattedVal} · ${sampleTime}, 0 min before`;
    return sampleTime ? `${formattedVal} · ${sampleTime}, ${ageText} before` : formattedVal;
  }
  return sampleTime
    ? `${formattedVal} · last reading ${sampleTime}, ${ageText} before`
    : `${formattedVal} · stale`;
}

/**
 * Summarize one metric across all devices at a single moment from C2 point mode.
 * - `inside: true` devices are in the denominator (even when `unsupported` or `missing` or stale).
 * - `freshCount` (numerator) counts distinct inside devices with `reason: "ok" && fresh: true`.
 * - `inside: null` devices are in NO denominator and NO ranking; counted in `unknownCount`.
 * - Stale (`fresh: false`) readings are shown with their time and age and excluded from rankings.
 * - Mixed units are grouped; only `primaryUnit` participates in ranking.
 */
export function summarizeMomentMetric(
  moment: PlacePointMoment,
  capability: string,
  fmtTime: TimeFormatter = formatClock,
): MomentMetricSummary {
  const insideSet = new Set<number>();
  const freshSet = new Set<number>();
  const unknownSet = new Set<number>();

  const rawRows: Omit<MomentReadingSummary, "comparable" | "note">[] = [];

  for (const dev of moment.devices) {
    if (dev.inside === true) insideSet.add(dev.device);
    else if (dev.inside === null) unknownSet.add(dev.device);

    const matching = dev.readings.filter((r) => r.capability === capability);
    for (const r of matching) {
      const unit = displayUnitOf(r.kind, r.unit);
      const scaledValue = r.value !== null ? scaleMetricValue(r.value, r.kind) : null;
      if (dev.inside === true && r.reason === "ok" && r.fresh && r.value !== null) {
        freshSet.add(dev.device);
      }
      rawRows.push({
        deviceId: dev.device,
        retired: dev.retired,
        inside: dev.inside,
        endpoint: r.endpoint,
        kind: r.kind,
        capability: r.capability,
        unit,
        value: r.value,
        scaledValue,
        sampleAt: r.sample_at,
        ageMs: r.age_ms,
        fresh: r.fresh,
        reason: r.reason,
        displayText: formatReadingWithAge(r, fmtTime),
      });
    }
  }

  const freshOkRows = rawRows.filter((r) => r.inside === true && r.reason === "ok" && r.fresh && r.scaledValue !== null);
  const unitGroup = groupByComparableUnit(freshOkRows);
  const primaryUnit = unitGroup.primaryUnit;
  const hasMixedUnits = unitGroup.groups.size > 1;

  const rows: MomentReadingSummary[] = rawRows.map((r) => {
    const isOk = r.inside === true && r.reason === "ok" && r.scaledValue !== null;
    const comparable = !hasMixedUnits || !isOk || !r.fresh || !unitGroup.hasPrimary || r.unit === primaryUnit;
    let note = "";
    if (r.reason !== "ok") {
      note = POINT_NON_READING_LABELS[r.reason];
    } else if (!r.fresh) {
      note = r.sampleAt !== null
        ? `last reading ${fmtTime(r.sampleAt)}, ${formatAgeDuration(r.ageMs ?? 0)} before`
        : "stale";
    } else if (!comparable) {
      note = "different unit, not compared";
    }
    return { ...r, comparable, note };
  });

  const ranked = rows
    .filter((r) => r.inside === true && r.reason === "ok" && r.fresh && r.comparable && r.scaledValue !== null)
    .sort((a, b) => (b.scaledValue! - a.scaledValue!) || (a.deviceId - b.deviceId));

  const topVal = ranked[0]?.scaledValue ?? null;
  const leaders = topVal === null ? [] : ranked.filter((r) => Math.abs(r.scaledValue! - topVal) < 1e-9);

  return {
    at: moment.at,
    insideCount: insideSet.size,
    freshCount: freshSet.size,
    unknownCount: unknownSet.size,
    primaryUnit,
    rows,
    leaders,
  };
}

export interface BucketPointEntry {
  avg: number;
  min: number;
  max: number;
  n: number;
  peakAt: number | null;
}

export interface BuiltBucketSeries {
  key: string;
  deviceId: number;
  endpoint: number;
  deviceName: string;
  label: string;
  current: boolean;
  retired: boolean;
  kind: "capability" | "ratio";
  unit: string | null;
  comparable: boolean;
  dev: PlaceBucketDevice;
  byBucket: Map<number, BucketPointEntry>;
}

/**
 * Extract bucket series for one capability/ratio across all devices in a C2 bucket response.
 * Preserves null units without inventing a default unit, and never invents a timestamp
 * when `peak_at[i]` is absent (keeps `peakAt: null`).
 */
export function buildBucketSeries(
  response: PlaceTelemetryBucketsResponse | null,
  capability: string,
  deviceById: ReadonlyMap<number, Device>,
): { primaryUnit: string | null; hasPrimary: boolean; series: BuiltBucketSeries[] } {
  if (!response) return { primaryUnit: null, hasPrimary: false, series: [] };
  const raw: Omit<BuiltBucketSeries, "comparable">[] = [];
  for (const dev of response.devices) {
    const info = deviceById.get(dev.device);
    const deviceName = info?.name ?? `Device #${dev.device}`;
    const matching = dev.series.filter((s) => s.capability === capability);
    // Derive multi-endpoint labelling from ALL declared endpoints on the device so a silent probe
    // never strips the probe name from the remaining reporting probe (A7).
    const declaredEpCount = info
      ? info.endpoints.filter((ep) => ep.capabilities.some((c) => c.id === capability)).length
      : 0;
    const multiEp = declaredEpCount > 1 || matching.length > 1;
    for (const s of matching) {
      const epLabel = info?.endpoints.find((e) => e.number === s.endpoint)?.label;
      const label = multiEp ? `${deviceName} · ${epLabel ?? `EP ${s.endpoint}`}` : deviceName;
      const byBucket = new Map<number, BucketPointEntry>();
      for (let i = 0; i < s.points.length; i++) {
        const [idx, avg, min, max, n] = s.points[i]!;
        const rawPeakAt = s.peak_at[i];
        const peakAt = typeof rawPeakAt === "number" && Number.isFinite(rawPeakAt) ? rawPeakAt : null;
        byBucket.set(idx, {
          avg: scaleMetricValue(avg, s.kind),
          min: scaleMetricValue(min, s.kind),
          max: scaleMetricValue(max, s.kind),
          n,
          peakAt,
        });
      }
      raw.push({
        key: `${dev.device}:${s.endpoint}`,
        deviceId: dev.device,
        endpoint: s.endpoint,
        deviceName,
        label,
        current: dev.current,
        retired: dev.retired,
        kind: s.kind,
        unit: displayUnitOf(s.kind, s.unit),
        dev,
        byBucket,
      });
    }
  }
  const unitGroup = groupByComparableUnit(raw);
  const hasMixed = unitGroup.groups.size > 1;
  const series: BuiltBucketSeries[] = raw.map((s) => ({
    ...s,
    comparable: !hasMixed || !unitGroup.hasPrimary || s.unit === unitGroup.primaryUnit,
  }));
  return { primaryUnit: unitGroup.primaryUnit, hasPrimary: unitGroup.hasPrimary, series };
}

export interface PeakEntry {
  deviceId: number;
  endpoint: number;
  current: boolean;
  retired: boolean;
  kind: "capability" | "ratio";
  capability: string;
  unit: string | null;
  rawValue: number;
  scaledValue: number;
  peakAt: number | null;
  bucketIndex: number;
  bucketStart: number;
  bucketEnd: number;
  bucketSamples: number;
  visits: readonly TimeSpan[];
  comparable: boolean;
  note: string;
}

/**
 * Compute ranked peaks from C2 bucket mode for a capability or ratio.
 * Tie within one series: the latest maximum wins (`>=` across ascending points).
 * Never invents a timestamp when `peak_at[i]` is missing (`peakAt: null`).
 * Mixed units across devices: largest unit group ranks; others are flagged "different unit, not compared".
 */
export function computePeaks(
  response: PlaceTelemetryBucketsResponse,
  capability: string,
): { primaryUnit: string | null; ranked: PeakEntry[]; incomparable: PeakEntry[]; all: PeakEntry[] } {
  const candidates: Omit<PeakEntry, "comparable" | "note">[] = [];

  for (const dev of response.devices) {
    for (const s of dev.series) {
      if (s.capability !== capability || s.points.length === 0) continue;
      let bestIdx = -1;
      let bestMax = -Infinity;
      let bestPeakAt: number | null = null;
      let bestBucketIdx = -1;
      let bestSamples = 0;
      for (let i = 0; i < s.points.length; i++) {
        const pt = s.points[i]!;
        const maxVal = pt[3];
        const rawPeakAt = s.peak_at[i];
        const peakAt = typeof rawPeakAt === "number" && Number.isFinite(rawPeakAt) ? rawPeakAt : null;
        const isLaterTie =
          maxVal === bestMax &&
          (peakAt !== null && bestPeakAt !== null ? peakAt >= bestPeakAt : pt[0] >= bestBucketIdx);
        if (bestIdx === -1 || maxVal > bestMax || isLaterTie) {
          bestIdx = i;
          bestMax = maxVal;
          bestPeakAt = peakAt;
          bestBucketIdx = pt[0];
          bestSamples = pt[4];
        }
      }
      if (bestIdx >= 0) {
        const unit = displayUnitOf(s.kind, s.unit);
        const bucketStart = response.from + bestBucketIdx * response.bucket_ms;
        candidates.push({
          deviceId: dev.device,
          endpoint: s.endpoint,
          current: dev.current,
          retired: dev.retired,
          kind: s.kind,
          capability: s.capability,
          unit,
          rawValue: bestMax,
          scaledValue: scaleMetricValue(bestMax, s.kind),
          peakAt: bestPeakAt,
          bucketIndex: bestBucketIdx,
          bucketStart,
          bucketEnd: bucketStart + response.bucket_ms,
          bucketSamples: bestSamples,
          visits: dev.visits,
        });
      }
    }
  }

  const unitGroup = groupByComparableUnit(candidates);
  const hasMixed = unitGroup.groups.size > 1;
  const all: PeakEntry[] = candidates.map((c) => {
    const comparable = !hasMixed || !unitGroup.hasPrimary || c.unit === unitGroup.primaryUnit;
    return { ...c, comparable, note: comparable ? "" : "different unit, not compared" };
  });

  const ranked = all
    .filter((p) => p.comparable)
    .sort(
      (a, b) =>
        b.scaledValue - a.scaledValue ||
        (b.peakAt ?? b.bucketEnd) - (a.peakAt ?? a.bucketEnd) ||
        a.deviceId - b.deviceId,
    );
  const incomparable = all.filter((p) => !p.comparable);

  return { primaryUnit: unitGroup.primaryUnit, ranked, incomparable, all };
}

export interface ExtremeLeader {
  deviceId: number;
  name: string;
  value: number;
  unit: string | null;
}

export interface ExtremeSummary {
  value: number | null;
  unit: string | null;
  leaders: ExtremeLeader[];
  incomparable: ExtremeLeader[];
}

export interface CurrentPlaceExtremes {
  totalDevices: number;
  reportingCpuCount: number;
  reportingDiskCount: number;
  highestCpu: ExtremeSummary;
  fullestDisk: ExtremeSummary;
}

export interface CurrentMetricOptions {
  now: number;
  connected?: boolean;
  maxAgeMs?: number;
}

/**
 * Single current-reading model for host metrics (CPU, RAM, Disk).
 * Requires connected gateway, confirmed `available` device, `reported` fidelity,
 * finite numeric value, and per-reading freshness (<= maxAgeMs).
 * Disk requires `x.host.disk-used` and `x.host.disk-total` on the SAME endpoint,
 * at the SAME `reported_at`, with the SAME unit and positive total (never substitutes disk-free).
 * Preserves `null` units without inventing "%".
 */
export function readCurrentHostMetric(
  device: Device,
  metric: HostMetricKey,
  opts: CurrentMetricOptions,
): { value: number; unit: string | null; reportedAt: number } | null {
  const connected = opts.connected ?? true;
  // Live host eligibility uses HOST_LIVE_MAX_AGE_MS (90 s, matching host.ts:CPU_SAMPLE_TTL_MS, A2).
  const maxAgeMs = opts.maxAgeMs ?? HOST_LIVE_MAX_AGE_MS;
  if (!connected || device.availability !== "available") return null;

  const isFreshReported = (c: { fidelity?: string; value: unknown; reported_at: number | null }) =>
    c.fidelity === "reported" &&
    typeof c.value === "number" &&
    Number.isFinite(c.value) &&
    c.reported_at !== null &&
    opts.now - c.reported_at <= maxAgeMs;

  if (metric === "CPU" || metric === "RAM") {
    const capId = HOST_METRIC_SPECS[metric].capability;
    for (const ep of device.endpoints) {
      const c = ep.capabilities.find((x) => x.id === capId);
      if (c && isFreshReported(c)) {
        return { value: c.value as number, unit: c.unit ?? null, reportedAt: c.reported_at! };
      }
    }
    return null;
  }

  // Disk: strict same-endpoint, same-timestamp, same-unit pair with positive total.
  for (const ep of device.endpoints) {
    const used = ep.capabilities.find((x) => x.id === "x.host.disk-used");
    const total = ep.capabilities.find((x) => x.id === "x.host.disk-total");
    if (!used || !total) continue;
    if (!isFreshReported(used) || !isFreshReported(total)) continue;
    const totalVal = total.value as number;
    const usedVal = used.value as number;
    if (totalVal <= 0 || usedVal < 0) continue;
    if (used.reported_at !== total.reported_at) continue;
    if (used.unit !== total.unit) continue;
    return { value: (usedVal / totalVal) * 100, unit: "%", reportedAt: used.reported_at! };
  }
  return null;
}

/**
 * Compute "Highest CPU now", "Fullest disk", and coverage counts for a place's current devices.
 * Ties name EVERY leader. Stale, offline, unconfirmed or unreporting devices never compete and lower coverage.
 */
export function computeCurrentExtremes(
  devices: readonly Device[],
  opts: CurrentMetricOptions,
): CurrentPlaceExtremes {
  const cpuReadings: ExtremeLeader[] = [];
  const diskReadings: ExtremeLeader[] = [];

  for (const d of devices) {
    const cpu = readCurrentHostMetric(d, "CPU", opts);
    if (cpu) cpuReadings.push({ deviceId: d.id, name: d.name, value: cpu.value, unit: cpu.unit });
    const disk = readCurrentHostMetric(d, "Disk", opts);
    if (disk) diskReadings.push({ deviceId: d.id, name: d.name, value: disk.value, unit: disk.unit });
  }

  const buildExtreme = (list: ExtremeLeader[]): ExtremeSummary => {
    const grouped = groupByComparableUnit(list);
    if (grouped.comparable.length === 0) {
      return { value: null, unit: grouped.primaryUnit, leaders: [], incomparable: grouped.incomparable };
    }
    const maxVal = Math.max(...grouped.comparable.map((x) => x.value));
    const leaders = grouped.comparable
      .filter((x) => Math.abs(x.value - maxVal) < 1e-6)
      .sort((a, b) => a.deviceId - b.deviceId);
    return {
      value: maxVal,
      unit: grouped.primaryUnit,
      leaders,
      incomparable: grouped.incomparable,
    };
  };

  return {
    totalDevices: devices.length,
    reportingCpuCount: cpuReadings.length,
    reportingDiskCount: diskReadings.length,
    highestCpu: buildExtreme(cpuReadings),
    fullestDisk: buildExtreme(diskReadings),
  };
}

function sentenceStart(text: string): string {
  return text.charAt(0).toUpperCase() + text.slice(1);
}

export interface ClimateReadingValue {
  value: number;
  unit: string | null;
  reportedAt: number | null;
  fresh: boolean;
}

export interface ClimateEndpointState {
  endpoint: number;
  label: string;
  hasTempCap: boolean;
  hasHumidityCap: boolean;
  temp: ClimateReadingValue | null;
  humidity: ClimateReadingValue | null;
  latestAt: number | null;
  fresh: boolean;
  /** A declared measurement has a value, but that value is not current. */
  anyStale: boolean;
  /** Declared measurements without any value. They have no time of their own, so none is ever shown for them. */
  missing: ("temperature" | "humidity")[];
}

/**
 * Per-endpoint, per-capability climate sensor state.
 * A reading is fresh ONLY when gateway is connected, device is `available`, fidelity is `reported`,
 * value is a finite number (never null), and `now - reported_at <= maxAgeMs`.
 * Stale and missing are separate: `anyStale` / `staleAt` come only from a measurement that has an old value,
 * `missing` / `missingText` name the measurements the device declares but does not report.
 */
export function climateSensorState(
  device: Device,
  now: number,
  maxAgeMs = DEFAULT_MAX_AGE_MS,
  connected = true,
): {
  hasClimate: boolean;
  fresh: boolean;
  anyStale: boolean;
  latestAt: number | null;
  staleAt: number | null;
  missingText: string | null;
  endpoints: ClimateEndpointState[];
} {
  const endpoints: ClimateEndpointState[] = [];
  let latestAt: number | null = null;
  let staleAt: number | null = null;
  let hasClimate = false;
  let anyFresh = false;
  let anyStale = false;
  const deviceLive = connected && device.availability === "available";

  const readCap = (
    cap: { fidelity?: string; value: unknown; unit: string | null; reported_at: number | null } | undefined,
  ): ClimateReadingValue | null => {
    if (!cap) return null;
    if (typeof cap.value !== "number" || !Number.isFinite(cap.value)) return null;
    const isReported = cap.fidelity === undefined || cap.fidelity === "reported";
    const isFresh =
      deviceLive &&
      isReported &&
      cap.reported_at !== null &&
      now - cap.reported_at <= maxAgeMs;
    return {
      value: cap.value,
      unit: cap.unit ?? null,
      reportedAt: cap.reported_at,
      fresh: isFresh,
    };
  };

  for (const ep of device.endpoints) {
    const tCap = ep.capabilities.find((c) => c.id === "0x0402/0x0000");
    const hCap = ep.capabilities.find((c) => c.id === "0x0405/0x0000");
    if (!tCap && !hCap) continue;
    hasClimate = true;
    const temp = readCap(tCap);
    const humidity = readCap(hCap);
    let epLatest: number | null = null;
    for (const r of [temp?.reportedAt ?? null, humidity?.reportedAt ?? null]) {
      if (r !== null && (epLatest === null || r > epLatest)) epLatest = r;
      if (r !== null && (latestAt === null || r > latestAt)) latestAt = r;
    }
    const stale = [temp, humidity].filter((r): r is ClimateReadingValue => r !== null && !r.fresh);
    const epAnyStale = stale.length > 0;
    for (const r of stale) {
      if (r.reportedAt !== null && (staleAt === null || r.reportedAt < staleAt)) staleAt = r.reportedAt;
    }
    const missing: ClimateEndpointState["missing"] = [];
    if (tCap && !temp) missing.push("temperature");
    if (hCap && !humidity) missing.push("humidity");
    const epFresh = Boolean(temp?.fresh || humidity?.fresh);
    if (epFresh) anyFresh = true;
    if (epAnyStale) anyStale = true;
    endpoints.push({
      endpoint: ep.number,
      label: ep.label,
      hasTempCap: Boolean(tCap),
      hasHumidityCap: Boolean(hCap),
      temp,
      humidity,
      latestAt: epLatest,
      fresh: epFresh,
      anyStale: epAnyStale,
      missing,
    });
  }

  const missingParts = endpoints
    .filter((ep) => ep.missing.length > 0)
    .map((ep) => `${endpoints.length > 1 ? `${ep.label} ` : ""}${ep.missing.join(" and ")}`);
  const missingText = missingParts.length > 0 ? sentenceStart(`${missingParts.join(", ")} not reported`) : null;

  return {
    hasClimate,
    fresh: hasClimate && anyFresh,
    anyStale: hasClimate && anyStale,
    latestAt,
    staleAt,
    missingText,
    endpoints,
  };
}

/** Placement lookup helpers for catalog places. */
export interface ResolvedPlace {
  path: string;
  site: Site | null;
  room: Room | null;
  direct: boolean;
  unassigned: boolean;
  name: string;
  label: string;
  deviceIds: number[];
}

/**
 * Returns the canonical place path for a placement row, or `null` when placement is pending
 * (device has no row in `catalog.placements` yet). Never misclassifies pending as `"unassigned"`.
 */
export function placementPathOf(p: Placement | undefined): string | null {
  if (!p) return null;
  if (p.site_id === null) return "unassigned";
  return p.room_id === null ? `${p.site_id}/direct` : `${p.site_id}/${p.room_id}`;
}

/** Stable version signature for both admin (revision) and reader (placements/structure) catalogs. */
export function catalogVersionKey(catalog: Catalog | undefined): string {
  if (!catalog) return "";
  if (catalog.can_manage) return `a:${catalog.revision}`;
  const places = catalog.placements
    .map((p) => `${p.device_id}=${p.site_id ?? ""}/${p.room_id ?? ""}`)
    .sort()
    .join(",");
  const rooms = catalog.rooms.map((r) => `${r.id}:${r.name}`).join(",");
  return `r:${catalog.sites.map((s) => `${s.id}:${s.name}`).join(",")}|${rooms}|${places}`;
}

/** Shared delete-eligibility lock reason used by both ManageDialog and #/locations?manage=1. */
export function placeDeleteLockReason(
  target: { siteId: number; roomId: number | null },
  catalog: Catalog,
): string {
  const isRoom = target.roomId !== null;
  const deviceCount = isRoom
    ? catalog.placements.filter((p) => p.room_id === target.roomId).length
    : catalog.placements.filter((p) => p.site_id === target.siteId).length;
  const roomCount = isRoom ? 0 : catalog.rooms.filter((r) => r.site_id === target.siteId).length;
  if (deviceCount > 0 && roomCount > 0) return "Move devices and remove any rooms first.";
  if (deviceCount > 0) return "Move assigned devices first.";
  if (roomCount > 0) return "Remove the rooms first.";
  return "";
}

export function resolvePlace(catalog: Catalog, placePath: string, visibleDeviceIds?: ReadonlySet<number>): ResolvedPlace | null {
  const placements = visibleDeviceIds
    ? catalog.placements.filter((p) => visibleDeviceIds.has(p.device_id))
    : catalog.placements;

  if (placePath === "unassigned") {
    return {
      path: "unassigned",
      site: null,
      room: null,
      direct: false,
      unassigned: true,
      name: "Unassigned",
      label: "Unassigned",
      deviceIds: placements.filter((p) => p.site_id === null).map((p) => p.device_id),
    };
  }
  const parts = placePath.split("/");
  const siteId = Number(parts[0]);
  const site = catalog.sites.find((s) => s.id === siteId);
  if (!site) return null;

  if (parts.length === 1) {
    return {
      path: String(site.id),
      site,
      room: null,
      direct: false,
      unassigned: false,
      name: site.name,
      label: site.name,
      deviceIds: placements.filter((p) => p.site_id === site.id).map((p) => p.device_id),
    };
  }
  if (parts[1] === "direct") {
    return {
      path: `${site.id}/direct`,
      site,
      room: null,
      direct: true,
      unassigned: false,
      name: "Site only",
      label: `${site.name} › Site only`,
      deviceIds: placements.filter((p) => p.site_id === site.id && p.room_id === null).map((p) => p.device_id),
    };
  }
  const roomId = Number(parts[1]);
  const room = catalog.rooms.find((r) => r.id === roomId && r.site_id === site.id);
  if (!room) return null;
  return {
    path: `${site.id}/${room.id}`,
    site,
    room,
    direct: false,
    unassigned: false,
    name: room.name,
    label: `${site.name} › ${room.name}`,
    deviceIds: placements.filter((p) => p.site_id === site.id && p.room_id === room.id).map((p) => p.device_id),
  };
}

export function allCatalogPlaces(catalog: Catalog, visibleDeviceIds?: ReadonlySet<number>): ResolvedPlace[] {
  const out: ResolvedPlace[] = [];
  for (const site of catalog.sites) {
    const s = resolvePlace(catalog, String(site.id), visibleDeviceIds);
    if (s) out.push(s);
    for (const room of catalog.rooms.filter((r) => r.site_id === site.id)) {
      const r = resolvePlace(catalog, `${site.id}/${room.id}`, visibleDeviceIds);
      if (r) out.push(r);
    }
    const d = resolvePlace(catalog, `${site.id}/direct`, visibleDeviceIds);
    if (d) out.push(d);
  }
  const u = resolvePlace(catalog, "unassigned", visibleDeviceIds);
  if (u) out.push(u);
  return out;
}

/**
 * Find ranking: direct matches first (exact device, exact place, device prefix, place prefix,
 * direct substring), then indirect matches (places via matched device, devices via matched place).
 * `enterHref` ALWAYS equals the first displayed item's href.
 */
export type FindEntry =
  | { kind: "place"; place: ResolvedPlace; href: string; direct: boolean; rank: number }
  | { kind: "device"; device: Device; placeLabel: string; href: string; direct: boolean; rank: number };

export interface FindResult {
  direct: FindEntry[];
  indirect: FindEntry[];
  places: ResolvedPlace[];
  devices: { device: Device; placeLabel: string; direct: boolean }[];
  enterHref: string | null;
}

export function searchPlacesAndDevices(
  queryRaw: string,
  catalog: Catalog,
  devices: readonly Device[],
  deviceHref: (id: number) => string,
  placeHref: (path: string) => string,
): FindResult {
  const query = queryRaw.trim().toLowerCase();
  const visibleIds = new Set(devices.map((d) => d.id));
  const placesAll = allCatalogPlaces(catalog, visibleIds).filter((p) => !p.direct || p.deviceIds.length > 0);
  const placementByDevice = new Map(catalog.placements.map((p) => [p.device_id, p]));
  const placeByPath = new Map(placesAll.map((p) => [p.path, p]));

  const labelForDevice = (d: Device): { path: string | null; label: string } => {
    const p = placementByDevice.get(d.id);
    const path = placementPathOf(p);
    if (path === null) return { path: null, label: "Location pending" };
    const resolved = placeByPath.get(path) ?? resolvePlace(catalog, path, visibleIds);
    return { path, label: resolved?.label ?? "Unassigned" };
  };

  const matchStr = (s: string) => !query || s.toLowerCase().includes(query);

  const directEntries: FindEntry[] = [];
  const indirectEntries: FindEntry[] = [];
  const matchedDevicePaths = new Set<string>();

  for (const d of devices) {
    const loc = labelForDevice(d);
    const lowerName = d.name.toLowerCase();
    const nameHit = matchStr(d.name);
    const placeHit = loc.path !== null && matchStr(loc.label);
    if (!nameHit && !placeHit) continue;
    if (nameHit && loc.path !== null) matchedDevicePaths.add(loc.path);

    if (nameHit) {
      let rank = 4;
      if (query) {
        if (lowerName === query) rank = 0;
        else if (lowerName.startsWith(query)) rank = 2;
        else rank = 4;
      } else {
        rank = 5;
      }
      directEntries.push({
        kind: "device",
        device: d,
        placeLabel: loc.label,
        href: deviceHref(d.id),
        direct: true,
        rank,
      });
    } else if (placeHit) {
      indirectEntries.push({
        kind: "device",
        device: d,
        placeLabel: loc.label,
        href: deviceHref(d.id),
        direct: false,
        rank: 11,
      });
    }
  }

  for (const p of placesAll) {
    const lowerName = p.name.toLowerCase();
    const lowerLabel = p.label.toLowerCase();
    const selfHit = p.unassigned ? (!query || "unassigned".includes(query)) : matchStr(p.label);
    const indirectHit = !selfHit && matchedDevicePaths.has(p.path);
    if (!selfHit && !indirectHit) continue;

    if (selfHit) {
      let rank = 5;
      if (query) {
        if (lowerName === query || lowerLabel === query) rank = 1;
        else if (lowerName.startsWith(query) || lowerLabel.startsWith(query)) rank = 3;
        else rank = 5;
      } else {
        rank = 1;
      }
      directEntries.push({
        kind: "place",
        place: p,
        href: placeHref(p.path),
        direct: true,
        rank,
      });
    } else {
      indirectEntries.push({
        kind: "place",
        place: p,
        href: placeHref(p.path),
        direct: false,
        rank: 10,
      });
    }
  }

  const labelOf = (e: FindEntry) => (e.kind === "place" ? e.place.label : e.device.name);
  const sortEntries = (a: FindEntry, b: FindEntry) =>
    a.rank - b.rank || labelOf(a).localeCompare(labelOf(b));

  directEntries.sort(sortEntries);
  indirectEntries.sort(sortEntries);

  const ordered = [...directEntries, ...indirectEntries];
  const places = ordered.filter((e): e is Extract<FindEntry, { kind: "place" }> => e.kind === "place").map((e) => e.place);
  const devicesOut = ordered
    .filter((e): e is Extract<FindEntry, { kind: "device" }> => e.kind === "device")
    .map((e) => ({ device: e.device, placeLabel: e.placeLabel, direct: e.direct }));

  return {
    direct: directEntries,
    indirect: indirectEntries,
    places,
    devices: devicesOut,
    enterHref: ordered[0]?.href ?? null,
  };
}
