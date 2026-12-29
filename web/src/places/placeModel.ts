// Pure place-monitoring model: visits, moments, bucket alignment & labels,
// empty-bucket classification, unit grouping, current extremes, and peaks.
// Plain erasable TypeScript: imports only types from ../api and ../locations.

import type { Device } from "../api.ts";
import type { Catalog, Placement, Room, Site } from "../locations.ts";
import {
  DEFAULT_MAX_AGE_MS,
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

const defaultClock = new Intl.DateTimeFormat("en-GB", {
  hour: "2-digit",
  minute: "2-digit",
  hour12: false,
});

export function defaultFormatClock(ms: number): string {
  return defaultClock.format(ms);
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
  fmtTime: TimeFormatter = defaultFormatClock,
): BucketSpanDescription {
  const overlapping = visits.filter((v) => visitOverlapsBucket(v, bucketStart, bucketEnd));
  const cappedEnd = now > bucketStart && now < bucketEnd ? now : bucketEnd;

  let effectiveStart = bucketStart;
  let effectiveEnd = cappedEnd;
  if (overlapping.length > 0) {
    const earliestFrom = Math.min(...overlapping.map((v) => v.from));
    const latestTo = Math.max(...overlapping.map((v) => (v.to === null ? Infinity : v.to)));
    effectiveStart = Math.max(bucketStart, earliestFrom);
    effectiveEnd = Math.min(cappedEnd, latestTo);
    if (effectiveEnd < effectiveStart) effectiveEnd = effectiveStart;
  }

  const clippedStart = effectiveStart > bucketStart;
  const clippedEnd = effectiveEnd < bucketEnd;
  const isPartial = clippedStart || clippedEnd;

  let clipNote: string | null = null;
  if (clippedStart && clippedEnd) {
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
  peakAt: number,
  fmtTime: TimeFormatter = defaultFormatClock,
): string {
  return `Maximum during ${span.spanLabel} at ${fmtTime(peakAt)}`;
}

/** Group items by unit; largest distinct-device group wins, tie-breaking by lowest deviceId. */
export interface UnitGroupItem {
  deviceId: number;
  unit: string;
}

export interface UnitGroupResult<T extends UnitGroupItem> {
  primaryUnit: string | null;
  comparable: T[];
  incomparable: T[];
  groups: Map<string, T[]>;
}

export function groupByComparableUnit<T extends UnitGroupItem>(items: readonly T[]): UnitGroupResult<T> {
  const groups = new Map<string, T[]>();
  const deviceSets = new Map<string, Set<number>>();
  const minDeviceId = new Map<string, number>();

  for (const item of items) {
    const u = item.unit;
    let list = groups.get(u);
    if (!list) {
      list = [];
      groups.set(u, list);
      deviceSets.set(u, new Set());
      minDeviceId.set(u, item.deviceId);
    }
    list.push(item);
    deviceSets.get(u)!.add(item.deviceId);
    if (item.deviceId < minDeviceId.get(u)!) {
      minDeviceId.set(u, item.deviceId);
    }
  }

  let primaryUnit: string | null = null;
  let bestCount = -1;
  let bestMinId = Infinity;
  for (const [u, set] of deviceSets.entries()) {
    const count = set.size;
    const lowId = minDeviceId.get(u) ?? Infinity;
    if (count > bestCount || (count === bestCount && lowId < bestMinId)) {
      primaryUnit = u;
      bestCount = count;
      bestMinId = lowId;
    }
  }

  const comparable: T[] = [];
  const incomparable: T[] = [];
  for (const item of items) {
    if (primaryUnit !== null && item.unit === primaryUnit) comparable.push(item);
    else incomparable.push(item);
  }
  return { primaryUnit, comparable, incomparable, groups };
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
  unit: string;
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
  outsideCount: number;
  primaryUnit: string | null;
  rows: MomentReadingSummary[];
  ranked: MomentReadingSummary[];
  leaders: MomentReadingSummary[];
}

export function formatReadingWithAge(
  reading: Pick<PlacePointReading, "kind" | "unit" | "value" | "sample_at" | "age_ms" | "fresh" | "reason">,
  fmtTime: TimeFormatter = defaultFormatClock,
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
  fmtTime: TimeFormatter = defaultFormatClock,
): MomentMetricSummary {
  const insideSet = new Set<number>();
  const freshSet = new Set<number>();
  const unknownSet = new Set<number>();
  const outsideSet = new Set<number>();

  const rawRows: Omit<MomentReadingSummary, "comparable" | "note">[] = [];

  for (const dev of moment.devices) {
    if (dev.inside === true) insideSet.add(dev.device);
    else if (dev.inside === null) unknownSet.add(dev.device);
    else outsideSet.add(dev.device);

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
    const comparable = !hasMixedUnits || !isOk || !r.fresh || primaryUnit === null || r.unit === primaryUnit;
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
    outsideCount: outsideSet.size,
    primaryUnit,
    rows,
    ranked,
    leaders,
  };
}

export interface PeakEntry {
  deviceId: number;
  endpoint: number;
  current: boolean;
  retired: boolean;
  kind: "capability" | "ratio";
  capability: string;
  unit: string;
  rawValue: number;
  scaledValue: number;
  peakAt: number;
  bucketIndex: number;
  bucketStart: number;
  bucketEnd: number;
  comparable: boolean;
  note: string;
}

/**
 * Compute ranked peaks from C2 bucket mode for a capability or ratio.
 * Tie within one series: the latest maximum wins (`>=` across ascending points).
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
      let bestPeakAt = 0;
      let bestBucketIdx = 0;
      for (let i = 0; i < s.points.length; i++) {
        const pt = s.points[i]!;
        const maxVal = pt[3];
        const peakAt = s.peak_at[i] ?? (response.from + Math.round((pt[0] + 0.5) * response.bucket_ms));
        if (bestIdx === -1 || maxVal > bestMax || (maxVal === bestMax && peakAt >= bestPeakAt)) {
          bestIdx = i;
          bestMax = maxVal;
          bestPeakAt = peakAt;
          bestBucketIdx = pt[0];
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
        });
      }
    }
  }

  const unitGroup = groupByComparableUnit(candidates);
  const hasMixed = unitGroup.groups.size > 1;
  const all: PeakEntry[] = candidates.map((c) => {
    const comparable = !hasMixed || unitGroup.primaryUnit === null || c.unit === unitGroup.primaryUnit;
    return { ...c, comparable, note: comparable ? "" : "different unit, not compared" };
  });

  const ranked = all
    .filter((p) => p.comparable)
    .sort((a, b) => (b.scaledValue - a.scaledValue) || (b.peakAt - a.peakAt) || (a.deviceId - b.deviceId));
  const incomparable = all.filter((p) => !p.comparable);

  return { primaryUnit: unitGroup.primaryUnit, ranked, incomparable, all };
}

export interface ExtremeLeader {
  deviceId: number;
  name: string;
  value: number;
  unit: string;
}

export interface ExtremeSummary {
  value: number | null;
  unit: string;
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

function readCurrentHostMetric(device: Device, metric: HostMetricKey): { value: number; unit: string } | null {
  if (device.availability !== "available") return null;
  const caps = device.endpoints.flatMap((e) => e.capabilities);
  if (metric === "CPU") {
    const c = caps.find((x) => x.id === HOST_METRIC_SPECS.CPU.capability);
    if (!c || typeof c.value !== "number" || !Number.isFinite(c.value) || c.reported_at === null) return null;
    return { value: c.value, unit: c.unit ?? "%" };
  }
  if (metric === "RAM") {
    const c = caps.find((x) => x.id === HOST_METRIC_SPECS.RAM.capability);
    if (!c || typeof c.value !== "number" || !Number.isFinite(c.value) || c.reported_at === null) return null;
    return { value: c.value, unit: c.unit ?? "%" };
  }
  // Disk: prefer disk-used / disk-total; fall back to (total - free) / total.
  const total = caps.find((x) => x.id === "x.host.disk-total");
  const used = caps.find((x) => x.id === "x.host.disk-used");
  const free = caps.find((x) => x.id === "x.host.disk-free");
  if (!total || typeof total.value !== "number" || total.value <= 0 || total.reported_at === null) return null;
  if (used && typeof used.value === "number" && used.reported_at !== null) {
    if (used.unit !== total.unit) return null;
    return { value: (used.value / total.value) * 100, unit: "%" };
  }
  if (free && typeof free.value === "number" && free.reported_at !== null) {
    if (free.unit !== total.unit) return null;
    return { value: ((total.value - free.value) / total.value) * 100, unit: "%" };
  }
  return null;
}

export function readCurrentDeviceMetric(device: Device, metric: HostMetricKey): { value: number; unit: string } | null {
  return readCurrentHostMetric(device, metric);
}

/**
 * Compute "Highest CPU now", "Fullest disk", and coverage counts for a place's current devices.
 * Ties name EVERY leader. Offline or unreporting devices never compete and lower the reporting count.
 */
export function computeCurrentExtremes(devices: readonly Device[]): CurrentPlaceExtremes {
  const cpuReadings: ExtremeLeader[] = [];
  const diskReadings: ExtremeLeader[] = [];

  for (const d of devices) {
    const cpu = readCurrentHostMetric(d, "CPU");
    if (cpu) cpuReadings.push({ deviceId: d.id, name: d.name, value: cpu.value, unit: cpu.unit });
    const disk = readCurrentHostMetric(d, "Disk");
    if (disk) diskReadings.push({ deviceId: d.id, name: d.name, value: disk.value, unit: disk.unit });
  }

  const buildExtreme = (list: ExtremeLeader[]): ExtremeSummary => {
    const grouped = groupByComparableUnit(list);
    if (grouped.comparable.length === 0) {
      return { value: null, unit: grouped.primaryUnit ?? "%", leaders: [], incomparable: grouped.incomparable };
    }
    const maxVal = Math.max(...grouped.comparable.map((x) => x.value));
    const leaders = grouped.comparable
      .filter((x) => Math.abs(x.value - maxVal) < 1e-6)
      .sort((a, b) => a.deviceId - b.deviceId);
    return {
      value: maxVal,
      unit: grouped.primaryUnit ?? "%",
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

/** Check if a climate device has a fresh current temperature or humidity reading at `now`. */
export function climateSensorState(
  device: Device,
  now: number,
  maxAgeMs = DEFAULT_MAX_AGE_MS,
): { hasClimate: boolean; fresh: boolean; latestAt: number | null; endpoints: { endpoint: number; label: string; temp: { value: number; unit: string; reportedAt: number | null } | null; humidity: { value: number; unit: string; reportedAt: number | null } | null }[] } {
  const endpoints: {
    endpoint: number;
    label: string;
    temp: { value: number; unit: string; reportedAt: number | null } | null;
    humidity: { value: number; unit: string; reportedAt: number | null } | null;
  }[] = [];
  let latestAt: number | null = null;
  let hasClimate = false;
  let anyFresh = false;

  for (const ep of device.endpoints) {
    const tCap = ep.capabilities.find((c) => c.id === "0x0402/0x0000");
    const hCap = ep.capabilities.find((c) => c.id === "0x0405/0x0000");
    if (!tCap && !hCap) continue;
    hasClimate = true;
    const tVal = tCap && typeof tCap.value === "number" && Number.isFinite(tCap.value) ? { value: tCap.value, unit: tCap.unit ?? "°C", reportedAt: tCap.reported_at } : null;
    const hVal = hCap && typeof hCap.value === "number" && Number.isFinite(hCap.value) ? { value: hCap.value, unit: hCap.unit ?? "%", reportedAt: hCap.reported_at } : null;
    for (const r of [tCap?.reported_at ?? null, hCap?.reported_at ?? null]) {
      if (r !== null && (latestAt === null || r > latestAt)) latestAt = r;
      if (r !== null && now - r <= maxAgeMs && device.availability === "available") anyFresh = true;
    }
    endpoints.push({ endpoint: ep.number, label: ep.label, temp: tVal, humidity: hVal });
  }

  return { hasClimate, fresh: hasClimate && anyFresh, latestAt, endpoints };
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

export function placementPathOf(p: Placement | undefined): string {
  if (!p || p.site_id === null) return "unassigned";
  return p.room_id === null ? `${p.site_id}/direct` : `${p.site_id}/${p.room_id}`;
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
 * Find ranking: direct vs indirect matches, with exact device names and device prefixes
 * ranking first for Enter action (matching mockup D7).
 */
export interface FindResult {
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

  const labelForDevice = (d: Device): { path: string; label: string } => {
    const p = placementByDevice.get(d.id);
    const path = placementPathOf(p);
    const resolved = placeByPath.get(path) ?? resolvePlace(catalog, path, visibleIds);
    return { path, label: resolved?.label ?? "Unassigned" };
  };

  const matchStr = (s: string) => !query || s.toLowerCase().includes(query);

  const matchedDevices = devices
    .map((d) => {
      const loc = labelForDevice(d);
      const nameHit = matchStr(d.name);
      const placeHit = matchStr(loc.label);
      if (!nameHit && !placeHit) return null;
      return { device: d, placeLabel: loc.label, placePath: loc.path, direct: nameHit };
    })
    .filter((x): x is NonNullable<typeof x> => x !== null)
    .sort((a, b) => Number(b.direct) - Number(a.direct) || a.device.name.localeCompare(b.device.name));

  const matchedDevicePaths = new Set(matchedDevices.map((d) => d.placePath));
  const matchedPlaces = placesAll.filter((p) => {
    const selfHit = p.unassigned ? (!query || "unassigned".startsWith(query)) : matchStr(p.label);
    return selfHit || matchedDevicePaths.has(p.path);
  });

  // Enter priority: exact device name -> device prefix (unless exact place name matches) -> first place -> first device
  let enterHref: string | null = null;
  if (query) {
    const exactDevice = matchedDevices.find((d) => d.device.name.toLowerCase() === query);
    const exactPlace = matchedPlaces.find((p) => p.name.toLowerCase() === query || p.label.toLowerCase() === query);
    const prefixDevice = !exactPlace
      ? matchedDevices.find((d) => d.device.name.toLowerCase().startsWith(query))
      : undefined;
    if (exactDevice) enterHref = deviceHref(exactDevice.device.id);
    else if (prefixDevice) enterHref = deviceHref(prefixDevice.device.id);
    else if (matchedPlaces[0]) enterHref = placeHref(matchedPlaces[0].path);
    else if (matchedDevices[0]) enterHref = deviceHref(matchedDevices[0].device.id);
  } else {
    if (matchedPlaces[0]) enterHref = placeHref(matchedPlaces[0].path);
    else if (matchedDevices[0]) enterHref = deviceHref(matchedDevices[0].device.id);
  }

  return {
    places: matchedPlaces,
    devices: matchedDevices.map(({ device, placeLabel, direct }) => ({ device, placeLabel, direct })),
    enterHref,
  };
}
