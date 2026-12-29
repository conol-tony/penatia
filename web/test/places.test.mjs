import { test } from "node:test";
import assert from "node:assert/strict";
import {
  clearLegacyOverviewPrefs,
  deviceHash,
  locationsIndexHash,
  overviewHash,
  parseHashRoute,
  placeHash,
  readOverviewResume,
  resolveOverviewScope,
  resolvePlaceHostParam,
  writeOverviewResume,
} from "../src/places/routes.ts";
import {
  buildBucketSeries,
  buildBucketWindow,
  buildMoments,
  classifyEmptyBucket,
  climateSensorState,
  computeCurrentExtremes,
  computePeaks,
  describeBucketSpan,
  emptyBucketLabel,
  formatBucketAverageLabel,
  formatBucketMaximumLabel,
  groupByComparableUnit,
  isInsideVisit,
  matchMomentsByTimestamp,
  placeDeleteLockReason,
  placementPathOf,
  readCurrentHostMetric,
  searchPlacesAndDevices,
  stepMomentIndex,
  summarizeMomentMetric,
} from "../src/places/placeModel.ts";

// Fixed clock T = Mon 28 Dec 2026 09:12 SGT = 2026-12-28T01:12:00Z
const T = Date.parse("2026-12-28T01:12:00Z");
const SGT_FMT = (ms) => {
  const d = new Date(ms + 8 * 3_600_000);
  return `${String(d.getUTCHours()).padStart(2, "0")}:${String(d.getUTCMinutes()).padStart(2, "0")}`;
};

const sampleCatalog = {
  can_manage: true,
  revision: 12,
  sites: [{ id: 1, name: "Home" }],
  rooms: [
    { id: 1, site_id: 1, name: "Study" },
    { id: 2, site_id: 1, name: "Studio" },
    { id: 3, site_id: 1, name: "Living room" },
    { id: 4, site_id: 1, name: "Bedroom" },
  ],
  placements: [
    { device_id: 1, site_id: 1, room_id: 1 },
    { device_id: 2, site_id: 1, room_id: 2 },
    { device_id: 3, site_id: null, room_id: null },
    { device_id: 4, site_id: 1, room_id: 2 },
    { device_id: 5, site_id: 1, room_id: 2 },
    { device_id: 6, site_id: 1, room_id: 1 },
    { device_id: 7, site_id: 1, room_id: 3 },
  ],
};

function makeHostDevice(id, name, cpu, mem, diskUsedPct, opts = {}) {
  const available = opts.availability ?? "available";
  const reportedAt = opts.reportedAt !== undefined ? opts.reportedAt : T;
  const cpuUnit = opts.cpuUnit !== undefined ? opts.cpuUnit : "%";
  const caps = [];
  if (cpu !== null) {
    caps.push({
      id: "x.host.cpu-percent",
      type: "float",
      unit: cpuUnit,
      min: 0,
      max: 100,
      writable: false,
      can_set: false,
      nullable: false,
      label: "CPU",
      choices: [],
      fidelity: "reported",
      value: cpu,
      reported_at: reportedAt,
      pending: false,
    });
  }
  if (mem !== null) {
    caps.push({
      id: "x.host.memory-percent",
      type: "float",
      unit: "%",
      min: 0,
      max: 100,
      writable: false,
      can_set: false,
      nullable: false,
      label: "Memory",
      choices: [],
      fidelity: "reported",
      value: mem,
      reported_at: reportedAt,
      pending: false,
    });
  }
  if (diskUsedPct !== null) {
    caps.push(
      {
        id: "x.host.disk-total",
        type: "int",
        unit: "B",
        min: 0,
        max: null,
        writable: false,
        can_set: false,
        nullable: false,
        label: "Disk total",
        choices: [],
        fidelity: "reported",
        value: 1_000_000_000_000,
        reported_at: reportedAt,
        pending: false,
      },
      {
        id: "x.host.disk-used",
        type: "int",
        unit: "B",
        min: 0,
        max: null,
        writable: false,
        can_set: false,
        nullable: false,
        label: "Disk used",
        choices: [],
        fidelity: "reported",
        value: diskUsedPct * 10_000_000_000,
        reported_at: reportedAt,
        pending: false,
      },
    );
  }
  return {
    id,
    name,
    model: null,
    vendor: null,
    plugin: "host",
    lifecycle: "ready",
    availability: available,
    endpoints: [{ number: 1, device_type: null, label: "Host", capabilities: caps }],
  };
}

test("visit predicate is inclusive at start and exclusive at end", () => {
  const closed = { from: 1000, to: 2000 };
  assert.equal(isInsideVisit(closed, 999), false);
  assert.equal(isInsideVisit(closed, 1000), true);
  assert.equal(isInsideVisit(closed, 1999), true);
  assert.equal(isInsideVisit(closed, 2000), false);

  const open = { from: 1000, to: null };
  assert.equal(isInsideVisit(open, 999), false);
  assert.equal(isInsideVisit(open, 1000), true);
  assert.equal(isInsideVisit(open, 999_999_999), true);
});

test("moments for 24h and 1h at 09:12 are ascending and matched by timestamp regardless of response order", () => {
  const m24 = buildMoments(T, 24);
  assert.equal(m24.length, 25);
  assert.equal(m24[0], T - 24 * 3_600_000);
  assert.equal(m24[24], T);
  for (let i = 1; i < m24.length; i++) {
    assert.equal(m24[i] - m24[i - 1], 3_600_000);
  }

  const m1 = buildMoments(T, 1);
  assert.equal(m1.length, 13);
  assert.equal(m1[0], T - 60 * 60_000);
  assert.equal(m1[12], T);
  for (let i = 1; i < m1.length; i++) {
    assert.equal(m1[i] - m1[i - 1], 300_000);
  }

  // Response returned in reverse order still maps to slider indices by `at`.
  const shuffled = [...m1].reverse().map((at) => ({ at, devices: [] }));
  const matched = matchMomentsByTimestamp(m1, shuffled);
  assert.equal(matched.length, 13);
  assert.equal(matched[0]?.at, m1[0]);
  assert.equal(matched[12]?.at, m1[12]);

  // Off-grid stepping: from 11:00 (between 10:12 and 11:12), Earlier -> 10:12, Later -> 11:12 (A1).
  const at1012 = m24[2]; // 11:12? Wait: m24[0] is yesterday 09:12, m24[1] is 10:12, m24[2] is 11:12.
  const at1100 = m24[1] + 48 * 60_000;
  assert.equal(stepMomentIndex(m24, at1100, -1), 1);
  assert.equal(stepMomentIndex(m24, at1100, 1), 2);
  assert.equal(m24[stepMomentIndex(m24, at1100, 1)], at1012);
  assert.equal(stepMomentIndex(m24, m24[0], -1), 0);
  assert.equal(stepMomentIndex(m24, m24[24], 1), 24);
});

test("aligned bucket windows and clipped bucket labels use visit bounds and mark partial last bucket", () => {
  const w24 = buildBucketWindow(T, 24);
  assert.equal(w24.buckets, 24);
  assert.equal(w24.bucketMs, 3_600_000);
  assert.equal(w24.from, Date.parse("2026-12-27T02:00:00Z")); // 10:00 SGT yesterday
  assert.equal(w24.to, Date.parse("2026-12-28T02:00:00Z"));   // 10:00 SGT today
  assert.equal(w24.lastBucketPartial, true);

  const w1 = buildBucketWindow(T, 1);
  assert.equal(w1.buckets, 12);
  assert.equal(w1.bucketMs, 300_000);
  assert.equal(w1.from, Date.parse("2026-12-28T00:15:00Z")); // 08:15 SGT
  assert.equal(w1.to, Date.parse("2026-12-28T01:15:00Z"));   // 09:15 SGT
  assert.equal(w1.lastBucketPartial, true);

  // Living room sensor arrived at 20:14 SGT (12:14Z); first sample is at 20:17.
  // Label MUST say "from 20:14", taken from the visit, not the sample.
  const arrivedAt = Date.parse("2026-12-27T12:14:00Z");
  const bStart = Date.parse("2026-12-27T12:00:00Z"); // 20:00 SGT
  const bEnd = Date.parse("2026-12-27T13:00:00Z");   // 21:00 SGT
  const clipped = describeBucketSpan(bStart, bEnd, T, [{ from: arrivedAt, to: null }], SGT_FMT);
  assert.equal(clipped.clippedStart, true);
  assert.equal(clipped.clippedEnd, false);
  assert.equal(clipped.clipNote, "from 20:14");
  assert.equal(formatBucketAverageLabel(clipped, 9), "Average during 20:00–21:00 (from 20:14) · 9 readings");

  // Last bucket at 09:12 SGT is partial until 09:12.
  const lastStart = Date.parse("2026-12-28T01:00:00Z"); // 09:00 SGT
  const lastEnd = Date.parse("2026-12-28T02:00:00Z");   // 10:00 SGT
  const lastSpan = describeBucketSpan(lastStart, lastEnd, T, [{ from: arrivedAt, to: null }], SGT_FMT);
  assert.equal(lastSpan.clippedEnd, true);
  assert.equal(lastSpan.clipNote, "until 09:12");
  assert.equal(
    formatBucketMaximumLabel(lastSpan, Date.parse("2026-12-28T01:05:00Z"), SGT_FMT),
    "Maximum during 09:00–10:00 (until 09:12) at 09:05",
  );

  // Disjoint visits within the same bucket MUST stay separate, never merged into one continuous span (A8).
  const v1From = Date.parse("2026-12-27T12:05:00Z"); // 20:05
  const v1To = Date.parse("2026-12-27T12:20:00Z");   // 20:20
  const v2From = Date.parse("2026-12-27T12:40:00Z"); // 20:40
  const v2To = Date.parse("2026-12-27T12:55:00Z");   // 20:55
  const disjoint = describeBucketSpan(bStart, bEnd, T, [{ from: v1From, to: v1To }, { from: v2From, to: v2To }], SGT_FMT);
  assert.equal(disjoint.clipNote, "20:05–20:20, 20:40–20:55");
  assert.equal(formatBucketAverageLabel(disjoint, 4), "Average during 20:00–21:00 (20:05–20:20, 20:40–20:55) · 4 readings");
});

test("empty bucket classification distinguishes No reading, Not known, and Outside placement", () => {
  const visits = [{ from: 2000, to: 3000 }];
  const unknown = [{ from: 0, to: 1000 }];

  // Overlaps unknown and no visit -> Not known
  assert.equal(classifyEmptyBucket(0, 500, visits, unknown), "not_known");
  assert.equal(emptyBucketLabel(0, 500, visits, unknown), "Not known");

  // Proven elsewhere (neither visit nor unknown) -> Outside placement
  assert.equal(classifyEmptyBucket(1000, 2000, visits, unknown), "outside_placement");
  assert.equal(emptyBucketLabel(1000, 2000, visits, unknown), "Outside placement");

  // Inside visit -> No reading (takes precedence even if unknown also overlaps part of the bucket)
  assert.equal(classifyEmptyBucket(2000, 2500, visits, [{ from: 1500, to: 2100 }]), "no_reading");
  assert.equal(emptyBucketLabel(2000, 2500, visits, [{ from: 1500, to: 2100 }]), "No reading");
});

test("moment summary handles fresh, stale, unsupported, missing, outside, unknown, ties and mixed units", () => {
  const moment = {
    at: T,
    devices: [
      // Device 1: inside, fresh 24%
      {
        device: 1,
        retired: false,
        inside: true,
        visit: { from: T - 3_600_000, to: null },
        readings: [
          {
            kind: "capability",
            endpoint: 1,
            capability: "x.host.cpu-percent",
            unit: "%",
            value: 24,
            sample_at: T - 120_000,
            age_ms: 120_000,
            fresh: true,
            reason: "ok",
          },
        ],
      },
      // Device 2: inside, fresh 24% (tied leader!)
      {
        device: 2,
        retired: false,
        inside: true,
        visit: { from: T - 3_600_000, to: null },
        readings: [
          {
            kind: "capability",
            endpoint: 1,
            capability: "x.host.cpu-percent",
            unit: "%",
            value: 24,
            sample_at: T,
            age_ms: 0,
            fresh: true,
            reason: "ok",
          },
        ],
      },
      // Device 3: inside, stale reading (06:42, 150 min ago) -> shown with age, excluded from ranking and fresh numerator
      {
        device: 3,
        retired: false,
        inside: true,
        visit: { from: T - 14_400_000, to: null },
        readings: [
          {
            kind: "capability",
            endpoint: 1,
            capability: "x.host.cpu-percent",
            unit: "%",
            value: 99,
            sample_at: T - 150 * 60_000,
            age_ms: 150 * 60_000,
            fresh: false,
            reason: "ok",
          },
        ],
      },
      // Device 4: inside, unsupported (sensor has no CPU) -> counts in inside denominator, not numerator, never ranks
      {
        device: 4,
        retired: false,
        inside: true,
        visit: { from: T - 3_600_000, to: null },
        readings: [
          {
            kind: "capability",
            endpoint: null,
            capability: "x.host.cpu-percent",
            unit: null,
            value: null,
            sample_at: null,
            age_ms: null,
            fresh: false,
            reason: "unsupported",
          },
        ],
      },
      // Device 5: outside -> not in denominator
      {
        device: 5,
        retired: false,
        inside: false,
        visit: null,
        readings: [
          {
            kind: "capability",
            endpoint: null,
            capability: "x.host.cpu-percent",
            unit: null,
            value: null,
            sample_at: null,
            age_ms: null,
            fresh: false,
            reason: "outside",
          },
        ],
      },
      // Device 6: unknown membership (inside: null) -> in NO denominator, counted in unknownCount
      {
        device: 6,
        retired: false,
        inside: null,
        visit: null,
        readings: [
          {
            kind: "capability",
            endpoint: null,
            capability: "x.host.cpu-percent",
            unit: null,
            value: null,
            sample_at: null,
            age_ms: null,
            fresh: false,
            reason: "unknown",
          },
        ],
      },
      // Device 7: inside, fresh but different unit ("load") -> not compared in ranking
      {
        device: 7,
        retired: false,
        inside: true,
        visit: { from: T - 3_600_000, to: null },
        readings: [
          {
            kind: "capability",
            endpoint: 1,
            capability: "x.host.cpu-percent",
            unit: "load",
            value: 500,
            sample_at: T,
            age_ms: 0,
            fresh: true,
            reason: "ok",
          },
        ],
      },
    ],
  };

  const summary = summarizeMomentMetric(moment, "x.host.cpu-percent", SGT_FMT);
  assert.equal(summary.insideCount, 5);   // devices 1, 2, 3, 4, 7
  assert.equal(summary.freshCount, 3);    // devices 1, 2, 7 (3 is stale, 4 is unsupported)
  assert.equal(summary.unknownCount, 1);  // device 6
  assert.equal(summary.primaryUnit, "%");
  assert.deepEqual(summary.leaders.map((l) => l.deviceId), [1, 2]);

  const staleRow = summary.rows.find((r) => r.deviceId === 3);
  assert.match(staleRow.note, /last reading 06:42, 2 h 30 min before/);

  const unsupportedRow = summary.rows.find((r) => r.deviceId === 4);
  assert.equal(unsupportedRow.note, "Not measured by this device");

  const outsideRow = summary.rows.find((r) => r.deviceId === 5);
  assert.equal(outsideRow.note, "Not here then");

  const unknownRow = summary.rows.find((r) => r.deviceId === 6);
  assert.equal(unknownRow.note, "Not known");

  const diffUnitRow = summary.rows.find((r) => r.deviceId === 7);
  assert.equal(diffUnitRow.comparable, false);
  assert.equal(diffUnitRow.note, "different unit, not compared");
});

test("unit grouping picks largest distinct-device group and breaks ties by lowest device id", () => {
  const tie = groupByComparableUnit([
    { deviceId: 5, unit: "°F" },
    { deviceId: 2, unit: "°C" },
  ]);
  assert.equal(tie.primaryUnit, "°C");
  assert.deepEqual(tie.comparable.map((x) => x.deviceId), [2]);
  assert.deepEqual(tie.incomparable.map((x) => x.deviceId), [5]);
});

test("peaks use latest-wins on equal maxima, preserve former occupants, and keep peak_at", () => {
  const bucketMs = 3_600_000;
  const from = T - 24 * bucketMs;
  const resp = {
    mode: "buckets",
    format: "compact-v1",
    place: "1/2",
    from,
    to: T,
    bucket_ms: bucketMs,
    next_after_device: null,
    devices: [
      {
        device: 5,
        current: false, // left Studio, still appears with past readings!
        retired: false,
        visits: [{ from, to: T - bucketMs }],
        unknown: [],
        series: [
          {
            kind: "capability",
            endpoint: 1,
            capability: "x.host.cpu-percent",
            unit: "%",
            samples: 2,
            last_at: from + 10 * bucketMs + 12 * 60_000,
            points: [
              [2, 20, 10, 34.1, 12],
              [10, 22, 11, 34.1, 12],
            ],
            peak_at: [from + 2 * bucketMs + 12 * 60_000, from + 10 * bucketMs + 12 * 60_000],
          },
        ],
      },
      {
        device: 2,
        current: true,
        retired: false,
        visits: [{ from, to: null }],
        unknown: [],
        series: [
          {
            kind: "capability",
            endpoint: 1,
            capability: "x.host.cpu-percent",
            unit: "%",
            samples: 1,
            last_at: from + 5 * bucketMs,
            points: [[5, 30, 20, 35.6, 12]],
            peak_at: [from + 5 * bucketMs + 12 * 60_000],
          },
        ],
      },
    ],
  };

  const peaks = computePeaks(resp, "x.host.cpu-percent");
  assert.equal(peaks.ranked.length, 2);
  assert.equal(peaks.ranked[0].deviceId, 2);
  assert.equal(peaks.ranked[0].scaledValue, 35.6);
  assert.equal(peaks.ranked[1].deviceId, 5);
  assert.equal(peaks.ranked[1].current, false);
  // Equal maxima (34.1 at idx 2 and idx 10) picks the LATER one (idx 10).
  assert.equal(peaks.ranked[1].bucketIndex, 10);
  assert.equal(peaks.ranked[1].peakAt, from + 10 * bucketMs + 12 * 60_000);

  // Missing peak_at must stay null and never invent a midpoint clock time.
  const noTimeResp = {
    ...resp,
    devices: [
      {
        ...resp.devices[0],
        series: [{ ...resp.devices[0].series[0], peak_at: [] }],
      },
    ],
  };
  const noTimePeaks = computePeaks(noTimeResp, "x.host.cpu-percent");
  assert.equal(noTimePeaks.ranked[0].peakAt, null);
  const built = buildBucketSeries(noTimeResp, "x.host.cpu-percent", new Map());
  assert.equal(built.series[0].byBucket.get(2).peakAt, null);
  const span = describeBucketSpan(from + 2 * bucketMs, from + 3 * bucketMs, T, [{ from, to: null }], SGT_FMT);
  assert.equal(formatBucketMaximumLabel(span, null, SGT_FMT), `Maximum during ${span.spanLabel}`);
});

test("current extremes name every tied leader, exclude stale/offline/mismatched-disk/null-climate, and preserve units", () => {
  const d1 = makeHostDevice(1, "alpha", 24, 50, 60);
  const d2 = makeHostDevice(2, "beta", 24, 40, 67);
  const d3 = makeHostDevice(3, "gamma", 90, 50, 95, { availability: "unavailable" });
  const staleHost = makeHostDevice(4, "stale-host", 99, 50, 80, { reportedAt: T - 10 * 60_000 }); // 10 min > 90s CPU_SAMPLE_TTL_MS (A2)
  // Mismatched disk pair on different endpoints / timestamps must NOT count as Disk reading (A2).
  const mismatchedDiskHost = {
    id: 5,
    name: "bad-disk",
    model: null,
    vendor: null,
    plugin: "host",
    lifecycle: "ready",
    availability: "available",
    endpoints: [
      {
        number: 1,
        device_type: null,
        label: "EP1",
        capabilities: [
          { id: "x.host.disk-used", type: "int", unit: "B", min: 0, max: null, writable: false, can_set: false, nullable: false, label: "Used", choices: [], fidelity: "reported", value: 100, reported_at: T, pending: false },
        ],
      },
      {
        number: 2,
        device_type: null,
        label: "EP2",
        capabilities: [
          { id: "x.host.disk-total", type: "int", unit: "B", min: 0, max: null, writable: false, can_set: false, nullable: false, label: "Total", choices: [], fidelity: "reported", value: 100, reported_at: T - 10_000, pending: false },
        ],
      },
    ],
  };
  // Null climate value with recent timestamp must NOT count as fresh climate data (A2).
  const nullClimate = {
    id: 7,
    name: "Daikin remote",
    model: null,
    vendor: null,
    plugin: "daikin",
    lifecycle: "ready",
    availability: "available",
    endpoints: [
      {
        number: 1,
        device_type: 0x0302,
        label: "Climate",
        capabilities: [
          { id: "0x0402/0x0000", type: "float", unit: "°C", min: null, max: null, writable: false, can_set: false, nullable: true, label: "Temp", choices: [], fidelity: "reported", value: null, reported_at: T, pending: false },
        ],
      },
    ],
  };

  assert.equal(readCurrentHostMetric(staleHost, "CPU", { now: T, connected: true }), null);
  assert.equal(readCurrentHostMetric(mismatchedDiskHost, "Disk", { now: T, connected: true }), null);
  assert.equal(climateSensorState(nullClimate, T, 900_000, true).fresh, false);

  // Missing and stale are different things, and a time always belongs to the measurement it is shown for.
  const cap = (id, value, reported_at) => ({ ...nullClimate.endpoints[0].capabilities[0], id, value, reported_at });
  const climate = (...capabilities) =>
    climateSensorState({ ...nullClimate, endpoints: [{ ...nullClimate.endpoints[0], capabilities }] }, T, 900_000, true);
  const OLD = T - 120 * 60_000;
  const TEMP = "0x0402/0x0000";
  const HUM = "0x0405/0x0000";
  const pick = ({ fresh, anyStale, staleAt, missingText }) => ({ fresh, anyStale, staleAt, missingText });
  assert.deepEqual(pick(climate(cap(TEMP, null, null), cap(HUM, 56, T))), { fresh: true, anyStale: false, staleAt: null, missingText: "Temperature not reported" });
  assert.deepEqual(pick(climate(cap(TEMP, 24.6, T), cap(HUM, null, T))), { fresh: true, anyStale: false, staleAt: null, missingText: "Humidity not reported" });
  assert.deepEqual(pick(climate(cap(TEMP, null, T), cap(HUM, null, T))), { fresh: false, anyStale: false, staleAt: null, missingText: "Temperature and humidity not reported" });
  assert.deepEqual(pick(climate(cap(TEMP, null, T), cap(HUM, 56, OLD))), { fresh: false, anyStale: true, staleAt: OLD, missingText: "Temperature not reported" });
  assert.deepEqual(pick(climate(cap(TEMP, 24.6, null), cap(HUM, 56, T))), { fresh: true, anyStale: true, staleAt: null, missingText: null });
  assert.deepEqual(pick(climate(cap(HUM, 56, T))), { fresh: true, anyStale: false, staleAt: null, missingText: null }, "An undeclared measurement is not missing");

  // Mixed-age Daikin (temp 07:12 stale, humidity 09:12 fresh) tracks per-capability freshness (A7).
  const mixedAgeClimate = {
    id: 9,
    name: "Mixed Daikin",
    model: null,
    vendor: null,
    plugin: "daikin",
    lifecycle: "ready",
    availability: "available",
    endpoints: [
      {
        number: 1,
        device_type: 0x0302,
        label: "Climate",
        capabilities: [
          { id: "0x0402/0x0000", type: "float", unit: "°C", min: null, max: null, writable: false, can_set: false, nullable: false, label: "Temp", choices: [], fidelity: "reported", value: 24.6, reported_at: T - 120 * 60_000, pending: false },
          { id: "0x0405/0x0000", type: "float", unit: "%", min: null, max: null, writable: false, can_set: false, nullable: false, label: "Hum", choices: [], fidelity: "reported", value: 56, reported_at: T, pending: false },
        ],
      },
    ],
  };
  const mixedCs = climateSensorState(mixedAgeClimate, T, 900_000, true);
  assert.equal(mixedCs.anyStale, true);
  assert.equal(mixedCs.endpoints[0].temp.fresh, false);
  assert.equal(mixedCs.endpoints[0].humidity.fresh, true);

  // Silent second probe preserves probe label on reporting first probe (A7).
  const dualProbe = {
    id: 2,
    name: "zspace-t2",
    model: null,
    vendor: null,
    plugin: "host",
    lifecycle: "ready",
    availability: "available",
    endpoints: [
      { number: 2, device_type: 0x0302, label: "Desk probe", capabilities: [{ id: "0x0402/0x0000", type: "float", unit: "°C", min: null, max: null, writable: false, can_set: false, nullable: false, label: "Temp", choices: [], fidelity: "reported", value: 23.4, reported_at: T, pending: false }] },
      { number: 3, device_type: 0x0302, label: "Rack probe", capabilities: [{ id: "0x0402/0x0000", type: "float", unit: "°C", min: null, max: null, writable: false, can_set: false, nullable: false, label: "Temp", choices: [], fidelity: "reported", value: 25.1, reported_at: T, pending: false }] },
    ],
  };
  const oneProbeResp = {
    mode: "buckets", format: "compact-v1", place: "1/2", from: T - 3_600_000, to: T, bucket_ms: 300_000, next_after_device: null,
    devices: [{
      device: 2, current: true, retired: false, visits: [{ from: T - 3_600_000, to: null }], unknown: [],
      series: [{ kind: "capability", endpoint: 2, capability: "0x0402/0x0000", unit: "°C", samples: 1, last_at: T, points: [[11, 23.4, 23.4, 23.4, 1]], peak_at: [T] }],
    }],
  };
  const builtDual = buildBucketSeries(oneProbeResp, "0x0402/0x0000", new Map([[2, dualProbe]]));
  assert.equal(builtDual.series[0].label, "zspace-t2 · Desk probe");

  const ext = computeCurrentExtremes([d1, d2, d3, staleHost, mismatchedDiskHost, nullClimate], { now: T, connected: true });
  assert.equal(ext.totalDevices, 6);
  assert.equal(ext.reportingCpuCount, 2); // d1 and d2 only
  assert.equal(ext.highestCpu.value, 24);
  assert.equal(ext.highestCpu.unit, "%");
  assert.deepEqual(ext.highestCpu.leaders.map((l) => l.name), ["alpha", "beta"]);
  assert.equal(ext.fullestDisk.value, 67);
  assert.deepEqual(ext.fullestDisk.leaders.map((l) => l.name), ["beta"]);

  // Null unit is preserved without inventing "%" (A6).
  const unitless = makeHostDevice(8, "unitless", 12, null, null, { cpuUnit: null });
  const unitlessRead = readCurrentHostMetric(unitless, "CPU", { now: T, connected: true });
  assert.equal(unitlessRead.unit, null);

  // Pending placement (no row in catalog.placements) returns null, not "unassigned" (A9).
  assert.equal(placementPathOf(undefined), null);
  assert.equal(placementPathOf({ device_id: 3, site_id: null, room_id: null }), "unassigned");
  assert.equal(placeDeleteLockReason({ siteId: 1, roomId: 2 }, sampleCatalog), "Move assigned devices first.");
  assert.equal(placeDeleteLockReason({ siteId: 1, roomId: 4 }, sampleCatalog), "");
});

test("route round-trips validate hours, metric, climate, host, and scope, dropping invalid or stale params", () => {
  // Map round-trip
  const mapHash = locationsIndexHash({ hours: 1, metric: "RAM", climate: "humidity" });
  assert.equal(mapHash, "#/locations?hours=1&metric=RAM&climate=humidity");
  const parsedMap = parseHashRoute(mapHash);
  assert.equal(parsedMap.kind, "locations_index");
  assert.deepEqual(parsedMap.view, { hours: 1, metric: "RAM", climate: "humidity" });
  assert.equal(parsedMap.needsReplace, false);

  // Place page with host
  const pHash = placeHash("1/2", { hours: 1, metric: "Disk", climate: "temperature" }, 5);
  assert.equal(pHash, "#/locations/1/2?hours=1&metric=Disk&host=5");
  const parsedPlace = parseHashRoute(pHash);
  assert.equal(parsedPlace.kind, "place");
  assert.equal(parsedPlace.hostId, 5);
  assert.equal(parsedPlace.needsReplace, false);

  // Stale host dropped against current hosts in place
  assert.equal(resolvePlaceHostParam(5, new Set([2, 4])), null);
  assert.equal(resolvePlaceHostParam(4, new Set([2, 4])), 4);

  // Device hash carries hours, metric, climate AND drops host
  const dHash = deviceHash(4, { hours: 1, metric: "RAM", climate: "humidity" });
  assert.equal(dHash, "#/devices/4?hours=1&metric=RAM&climate=humidity");
  const parsedDev = parseHashRoute("#/devices/4?hours=1&metric=RAM&host=5");
  assert.equal(parsedDev.kind, "device");
  assert.equal(parsedDev.deviceId, 4);
  assert.deepEqual(parsedDev.view, { hours: 1, metric: "RAM", climate: "temperature" });
  assert.equal(parsedDev.canonical, "#/devices/4?hours=1&metric=RAM");
  assert.equal(parsedDev.needsReplace, true);

  // Invalid values on map are dropped
  const badMap = parseHashRoute("#/locations?hours=99&metric=Foo&climate=bar&host=2");
  assert.equal(badMap.kind, "locations_index");
  assert.deepEqual(badMap.view, { hours: 24, metric: "CPU", climate: "temperature" });
  assert.equal(badMap.canonical, "#/locations");
  assert.equal(badMap.needsReplace, true);

  // Overview scope rejects unknown or malformed places
  assert.equal(parseHashRoute("#/devices?at=1/2").at, "1/2");
  assert.equal(parseHashRoute("#/devices?at=bad/place").at, null);
  assert.equal(parseHashRoute("#/devices?at=bad/place").needsReplace, true);
  assert.equal(resolveOverviewScope("1/2", sampleCatalog), "1/2");
  assert.equal(resolveOverviewScope("1/999", sampleCatalog), null);
  assert.equal(resolveOverviewScope("99/direct", sampleCatalog), null);
  assert.equal(resolveOverviewScope("unassigned", sampleCatalog), "unassigned");
  assert.equal(overviewHash("1/direct"), "#/devices?at=1/direct");
  assert.equal(parseHashRoute("#/devices?at=1%2Fdirect").at, "1/direct");
  assert.equal(parseHashRoute("#/devices?at=1%2Fdirect").canonical, "#/devices?at=1/direct");

  // Overview resume storage validation & legacy key removal
  const bag = new Map([
    ["penatia.locations.filter", "room-2"],
    ["penatia.locations.grouped", "1"],
    ["unrelated.key", "keep-me"],
  ]);
  const storage = {
    getItem: (k) => bag.get(k) ?? null,
    setItem: (k, v) => bag.set(k, v),
    removeItem: (k) => bag.delete(k),
  };
  clearLegacyOverviewPrefs(storage);
  assert.equal(bag.has("penatia.locations.filter"), false);
  assert.equal(bag.has("penatia.locations.grouped"), false);
  assert.equal(bag.get("unrelated.key"), "keep-me");

  writeOverviewResume(storage, "1/2");
  assert.equal(readOverviewResume(storage), "1/2");
  bag.set("penatia.overview.at", "invalid-place");
  assert.equal(readOverviewResume(storage), null);
  writeOverviewResume(storage, null);
  assert.equal(bag.has("penatia.overview.at"), false);
});

test("Find ranks exact device names and device prefixes first for Enter", () => {
  const devices = [
    makeHostDevice(1, "tony-minipc", 12, 42, 36),
    makeHostDevice(2, "zspace-t2", 24, 61, 49),
    makeHostDevice(3, "MacBook Pro", 17, 63, 90),
    makeHostDevice(4, "Mac mini", 8, 51, 54),
    makeHostDevice(5, "NAS", 6, 38, 67),
  ];
  const nasRes = searchPlacesAndDevices("nas", sampleCatalog, devices, (id) => `#/devices/${id}`, (p) => `#/locations/${p}`);
  assert.equal(nasRes.enterHref, "#/devices/5");
  assert.ok(nasRes.places.some((p) => p.path === "1/2")); // Studio indirectly matched via NAS

  const macRes = searchPlacesAndDevices("mac", sampleCatalog, devices, (id) => `#/devices/${id}`, (p) => `#/locations/${p}`);
  assert.ok(macRes.enterHref === "#/devices/4" || macRes.enterHref === "#/devices/3");

  const roomRes = searchPlacesAndDevices("living", sampleCatalog, devices, (id) => `#/devices/${id}`, (p) => `#/locations/${p}`);
  assert.equal(roomRes.enterHref, "#/locations/1/3");

  // Exact room name "Studio" MUST outrank prefix room "Studio Annex" and match first displayed item (A13).
  const renamedCatalog = {
    ...sampleCatalog,
    rooms: sampleCatalog.rooms.map((r) => (r.id === 1 ? { ...r, name: "Studio Annex" } : r)),
  };
  const studioRes = searchPlacesAndDevices("Studio", renamedCatalog, devices, (id) => `#/devices/${id}`, (p) => `#/locations/${p}`);
  assert.equal(studioRes.enterHref, "#/locations/1/2");
  assert.equal(studioRes.direct[0].href, "#/locations/1/2");
});
