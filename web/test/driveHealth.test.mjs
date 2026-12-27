// Pure unit and seeded property tests for per-drive SMART health (Penatia #12).
// Run: node --test test/driveHealth.test.mjs

import assert from "node:assert/strict";
import test from "node:test";
import {
  DRIVE_CAP,
  DRIVE_SCAN_CAP,
  DRIVE_STALE_MS,
  DRIVE_THRESHOLDS,
  driveCoverageNote,
  driveLabel,
  driveLevelWithHysteresis,
  driveRowStatus,
  driveSignals,
  driveSignature,
  driveVerdictText,
  drivesForMount,
  drivesForRoot,
  readDrives,
} from "../src/driveHealth.ts";
import {
  CPU_BUCKET_MS,
  HOST,
  consumed,
  evaluateHostHealth,
  offenders,
  signals,
  worst,
} from "../src/host.ts";

const NOW = 1_800_000_000_000;

function cap(id, value, reported_at = NOW) {
  return {
    id,
    type: typeof value === "boolean" ? "bool" : typeof value === "number" ? "float" : "text",
    unit: null,
    min: null,
    max: null,
    writable: false,
    nullable: true,
    can_set: false,
    label: null,
    choices: [],
    fidelity: "reported",
    value,
    reported: value,
    reported_at,
    desired: null,
    pending: false,
  };
}

function makeDriveCaps(id, info, metrics = {}, reportedAt = NOW, metricReportedAt = reportedAt) {
  const m = new Map();
  m.set(`x.host.drive-${id}-info`, cap(`x.host.drive-${id}-info`, JSON.stringify(info), reportedAt));
  for (const [suffix, val] of Object.entries(metrics)) {
    const cid = `x.host.drive-${id}-${suffix}`;
    m.set(cid, cap(cid, val, metricReportedAt));
  }
  return m;
}

function mergeCaps(...maps) {
  const out = new Map();
  for (const m of maps) for (const [k, v] of m) out.set(k, v);
  return out;
}

function readyCpu(mean = 15) {
  return {
    status: "ready",
    mean,
    coveredMs: 300_000,
    lastSampleAt: NOW - 10_000,
    fetchedAt: NOW - 5_000,
    samples: 30,
  };
}

test("parses_valid_info_and_rejects_malformed", () => {
  const validInfo = {
    v: 1,
    node: "nvme0n1",
    model: "Example SSD 1TB",
    sn: "4B81",
    bus: "nvme",
    kind: "ssd",
    cap: 1_000_204_886_016,
    state: "ok",
    src: "smartctl",
    age: 5,
    root: true,
    mounts: ["/boot"],
  };
  const caps = mergeCaps(
    new Map([[DRIVE_SCAN_CAP, cap(DRIVE_SCAN_CAP, JSON.stringify({ v: 1, state: "ok", n: 1, more: false }))]]),
    makeDriveCaps("76d4f8102b90", validInfo, { health: true, temperature: 42 }),
    new Map([
      ["x.host.drive-aaaaaaaaaaaa-info", cap("x.host.drive-aaaaaaaaaaaa-info", "{not-json")],
      ["x.host.drive-bbbbbbbbbbbb-info", cap("x.host.drive-bbbbbbbbbbbb-info", JSON.stringify({ ...validInfo, v: 2 }))],
      ["x.host.drive-cccccccccccc-info", cap("x.host.drive-cccccccccccc-info", null)],
      ["x.host.drive-dddddddddddd-info", cap("x.host.drive-dddddddddddd-info", JSON.stringify({ ...validInfo, flags: 1 }))],
    ]),
  );

  const { scan, drives } = readDrives(caps, NOW);
  assert.equal(scan?.state, "ok");
  assert.equal(scan?.n, 1);
  assert.equal(drives.length, 1);
  assert.equal(drives[0].id, "76d4f8102b90");
  assert.equal(drives[0].health.value, true);
  assert.equal(drives[0].temperature.value, 42);
  assert.equal(drives[0].checkedAt, NOW - 5_000);
  assert.equal(drives[0].stale, false);
  assert.equal(driveLabel("x.host.drive-76d4f8102b90-temperature"), "Drive 76d4f8 · Drive temperature");
  assert.equal(driveLabel(DRIVE_SCAN_CAP), "Disk health scan");
});

test("rejects_malformed_metadata_even_with_alarming_metrics", () => {
  const base = {
    v: 1,
    node: "sda",
    bus: "sata",
    kind: "hdd",
    state: "ok",
    src: "smartctl",
    age: 1,
    mounts: [],
  };
  const malformedInfos = [
    // Extra unknown key
    { ...base, extra: 1 },
    // Partial without required reason
    { ...base, state: "partial" },
    // Ok with forbidden reason
    { ...base, reason: "permission" },
    // Invalid mounts ("/", relative, duplicate, control char)
    { ...base, mounts: ["/"] },
    { ...base, mounts: ["bad"] },
    { ...base, mounts: ["/boot", "/boot"] },
    { ...base, mounts: ["/mnt/\u0085bad"] },
    // Non-ASCII printable model
    { ...base, model: "Bad\x07Model" },
    // Unsafe capacity (> MAX_SAFE_INTEGER)
    { ...base, cap: Number.MAX_SAFE_INTEGER + 2 },
  ];
  for (let i = 0; i < malformedInfos.length; i++) {
    const id = `00000000000${i}`;
    const caps = makeDriveCaps(id, malformedInfos[i], { health: false, temperature: 85 });
    assert.equal(readDrives(caps, NOW).drives.length, 0, `case ${i} must be rejected`);
    assert.deepEqual(driveSignals(caps, undefined, NOW), [], `case ${i} must emit no signals`);
  }

  // >700-byte info JSON rejected.
  const huge = {
    ...base,
    mounts: Array.from({ length: 8 }, (_, i) => `/mnt/v${i}/${"a".repeat(90)}`),
  };
  const hugeCaps = makeDriveCaps("111111111111", huge, { health: false });
  assert.equal(readDrives(hugeCaps, NOW).drives.length, 0);
  assert.deepEqual(driveSignals(hugeCaps, undefined, NOW), []);

  // Null, undefined, or non-finite info reported_at is treated as stale and produces NO signals.
  for (const [idx, badStamp] of [
    ["222222222222", null],
    ["333333333333", undefined],
    ["444444444444", Number.NaN],
  ]) {
    const badCaps = makeDriveCaps(idx, base, { health: false, temperature: 75 }, NOW);
    const infoCap = badCaps.get(`x.host.drive-${idx}-info`);
    if (badStamp === undefined) {
      delete infoCap.reported_at;
    } else {
      infoCap.reported_at = badStamp;
    }
    const res = readDrives(badCaps, NOW);
    assert.equal(res.drives.length, 1);
    assert.equal(res.drives[0].stale, true, `stamp ${String(badStamp)} must be stale`);
    assert.deepEqual(driveSignals(badCaps, undefined, NOW), [], `stamp ${String(badStamp)} must emit no signals`);
  }
});

test("verdict_shows_concurrent_faults_and_dates_retained_warnings", () => {
  // 1. SMART passed + NVMe temperature warning (bit 1 = 0x2)
  const cwTempCaps = makeDriveCaps(
    "aaaaaaaaaaaa",
    { v: 1, node: "nvme0n1", sn: "1111", bus: "nvme", kind: "ssd", state: "ok", src: "smartctl", age: 2, mounts: [] },
    { health: true, "critical-warning": 2 },
  );
  const cwTempDrive = readDrives(cwTempCaps, NOW).drives[0];
  const cwTempSigs = driveSignals(cwTempCaps, undefined, NOW);
  assert.equal(driveRowStatus(cwTempDrive, cwTempSigs, true), "warn");
  const cwTempVerdict = driveVerdictText(cwTempDrive, NOW);
  assert.match(cwTempVerdict, /SMART passed/);
  assert.match(cwTempVerdict, /NVMe temperature warning/);

  // 2. SMART passed + macOS Failing (concurrent OS fault)
  const osFailCaps = makeDriveCaps(
    "bbbbbbbbbbbb",
    {
      v: 1,
      node: "disk0",
      sn: "2222",
      bus: "nvme",
      kind: "ssd",
      state: "ok",
      src: "smartctl",
      os: "failing",
      age: 2,
      mounts: [],
    },
    { health: true },
  );
  const osFailDrive = readDrives(osFailCaps, NOW).drives[0];
  const osFailSigs = driveSignals(osFailCaps, undefined, NOW);
  assert.equal(driveRowStatus(osFailDrive, osFailSigs, true), "crit");
  assert.ok(osFailSigs.some((s) => s.level === "crit" && s.phrase.includes("macOS reports Failing")));
  const osFailVerdict = driveVerdictText(osFailDrive, NOW);
  assert.match(osFailVerdict, /SMART passed/);
  assert.match(osFailVerdict, /macOS reports Failing/);

  // 3. Asleep drive with fresh poll (3 s ago) and day-old NVMe critical warning 0x4
  const dayAgo = NOW - 24 * 3_600_000;
  const asleepCritCaps = makeDriveCaps(
    "cccccccccccc",
    { v: 1, node: "nvme1n1", sn: "3333", bus: "nvme", kind: "ssd", state: "asleep", src: "smartctl", age: 3, mounts: [] },
    { "critical-warning": 4 },
    NOW,
    dayAgo,
  );
  const asleepCritDrive = readDrives(asleepCritCaps, NOW).drives[0];
  const asleepCritSigs = driveSignals(asleepCritCaps, undefined, NOW);
  assert.equal(driveRowStatus(asleepCritDrive, asleepCritSigs, true), "crit");
  const asleepCritVerdict = driveVerdictText(asleepCritDrive, NOW);
  assert.match(asleepCritVerdict, /NVMe critical warning 0x4/);
  assert.match(asleepCritVerdict, /last read 24 h ago/);

  // 4. Asleep drive with expired temperature-only bit (0x2, 2 h old) must NOT show warning
  const asleepExpTempCaps = makeDriveCaps(
    "dddddddddddd",
    { v: 1, node: "nvme2n1", sn: "4444", bus: "nvme", kind: "ssd", state: "asleep", src: "smartctl", age: 3, mounts: [] },
    { health: true, "critical-warning": 2 },
    NOW,
    NOW - 2 * 3_600_000,
  );
  const asleepExpDrive = readDrives(asleepExpTempCaps, NOW).drives[0];
  const asleepExpSigs = driveSignals(asleepExpTempCaps, undefined, NOW);
  assert.equal(driveRowStatus(asleepExpDrive, asleepExpSigs, true), "asleep");
  assert.doesNotMatch(driveVerdictText(asleepExpDrive, NOW), /NVMe temperature warning/);
});

test("stale_drives_produce_no_signals", () => {
  const oldAt = NOW - DRIVE_STALE_MS - 10_000;
  const info = {
    v: 1,
    node: "sda",
    sn: "9XYZ",
    bus: "sata",
    kind: "hdd",
    state: "ok",
    src: "smartctl",
    age: 0,
    mounts: [],
  };
  const caps = makeDriveCaps("aaaaaaaaaaaa", info, { health: false, temperature: 65 }, oldAt);
  const { drives } = readDrives(caps, NOW);
  assert.equal(drives.length, 1);
  assert.equal(drives[0].stale, true);
  assert.deepEqual(driveSignals(caps, undefined, NOW), []);
});

test("asleep_drive_does_not_alert_on_old_temperature", () => {
  const info = {
    v: 1,
    node: "sda",
    sn: "9XYZ",
    bus: "sata",
    kind: "hdd",
    state: "asleep",
    src: "smartctl",
    age: 2,
    mounts: [],
  };
  // Fresh info (just polled as asleep), but metrics were last read 2 hours ago!
  const twoHoursAgo = NOW - 2 * 3_600_000;
  const capsOldTemp = makeDriveCaps(
    "aaaaaaaaaaaa",
    info,
    { health: true, temperature: 65, critical_warning: 2, reallocated: 3 },
    NOW,
    twoHoursAgo,
  );
  // Set critical-warning explicitly with hyphenated suffix (bit 1 = temp only).
  capsOldTemp.set(
    "x.host.drive-aaaaaaaaaaaa-critical-warning",
    cap("x.host.drive-aaaaaaaaaaaa-critical-warning", 2, twoHoursAgo),
  );
  const sigs = driveSignals(capsOldTemp, undefined, NOW);
  // Old temperature and NVMe temp bit are skipped; persistent reallocated sectors stay!
  assert.ok(!sigs.some((s) => s.key === "drive-aaaaaaaaaaaa-temp"), "old temp must not alert");
  assert.ok(!sigs.some((s) => s.key === "drive-aaaaaaaaaaaa-crit"), "old NVMe temp bit must not alert");
  assert.ok(
    sigs.some((s) => s.key === "drive-aaaaaaaaaaaa-reallocated" && s.level === "warn"),
    "persistent sector count must remain active",
  );

  // Signature changes when the sleeping drive's temperature metric crosses DRIVE_STALE_MS!
  const beforeExpiry = twoHoursAgo + DRIVE_STALE_MS - 1_000;
  const afterExpiry = twoHoursAgo + DRIVE_STALE_MS + 1_000;
  const capsRecentPoll = makeDriveCaps(
    "aaaaaaaaaaaa",
    info,
    { temperature: 55 },
    afterExpiry,
    twoHoursAgo,
  );
  assert.notEqual(
    driveSignature(capsRecentPoll, beforeExpiry),
    driveSignature(capsRecentPoll, afterExpiry),
  );
});

test("per_class_temperature_thresholds_and_hysteresis", () => {
  const mk = (bus, kind, temp) =>
    makeDriveCaps(
      "111111111111",
      { v: 1, node: "d0", sn: "1111", bus, kind, state: "ok", src: "smartctl", age: 0, mounts: [] },
      { temperature: temp },
    );

  // HDD & unknown: warn 50, crit 60, clear 47 / 57
  assert.equal(driveSignals(mk("sata", "hdd", 49), undefined, NOW)[0].level, "ok");
  assert.equal(driveSignals(mk("sata", "hdd", 50), undefined, NOW)[0].level, "warn");
  assert.equal(driveSignals(mk("sata", "hdd", 60), undefined, NOW)[0].level, "crit");
  assert.equal(driveSignals(mk("usb", "unknown", 50), undefined, NOW)[0].level, "warn");

  // Hysteresis sequences: 50->49 stays warn; 60->58 stays crit; wear 100->99 stays crit.
  const h1 = evaluateHostHealth(mk("sata", "hdd", 50), readyCpu(), undefined, NOW);
  assert.equal(offenders(h1.health.signals)[0].level, "warn");
  const h2 = evaluateHostHealth(mk("sata", "hdd", 49), readyCpu(), h1.nextLevels, NOW + 6000);
  assert.equal(offenders(h2.health.signals)[0].level, "warn");
  // Row status reuses evaluated signals and matches Overview (warn, not Healthy)!
  const d49 = readDrives(mk("sata", "hdd", 49), NOW + 6000).drives[0];
  assert.equal(driveRowStatus(d49, h2.health.signals, true), "warn");

  const c1 = evaluateHostHealth(mk("sata", "hdd", 60), readyCpu(), undefined, NOW);
  assert.equal(offenders(c1.health.signals)[0].level, "crit");
  const c2 = evaluateHostHealth(mk("sata", "hdd", 58), readyCpu(), c1.nextLevels, NOW + 6000);
  assert.equal(offenders(c2.health.signals)[0].level, "crit");

  const mkWear = (w) =>
    makeDriveCaps(
      "111111111111",
      { v: 1, node: "nvme0n1", sn: "1111", bus: "nvme", kind: "ssd", state: "ok", src: "smartctl", age: 0, mounts: [] },
      { wear: w },
    );
  const w1 = evaluateHostHealth(mkWear(100), readyCpu(), undefined, NOW);
  assert.equal(offenders(w1.health.signals)[0].level, "crit");
  const w2 = evaluateHostHealth(mkWear(99), readyCpu(), w1.nextLevels, NOW + 6000);
  assert.equal(offenders(w2.health.signals)[0].level, "crit");

  // SATA SSD: warn 60, crit 70
  assert.equal(driveSignals(mk("sata", "ssd", 59), undefined, NOW)[0].level, "ok");
  assert.equal(driveSignals(mk("sata", "ssd", 60), undefined, NOW)[0].level, "warn");
  assert.equal(driveSignals(mk("sata", "ssd", 70), undefined, NOW)[0].level, "crit");

  // NVMe: warn 70, crit 80 (44.9 °C idle must be ok)
  assert.equal(driveSignals(mk("nvme", "ssd", 44.9), undefined, NOW)[0].level, "ok");
  assert.equal(driveSignals(mk("nvme", "ssd", 69.9), undefined, NOW)[0].level, "ok");
  assert.equal(driveSignals(mk("nvme", "ssd", 70), undefined, NOW)[0].level, "warn");
  assert.equal(driveSignals(mk("nvme", "ssd", 80), undefined, NOW)[0].level, "crit");

  // Hysteresis memory is dropped on absent -> present transition.
  const stepAbsent = evaluateHostHealth(new Map(), readyCpu(), h2.nextLevels, NOW + 12000);
  assert.equal(stepAbsent.nextLevels["drive-111111111111-temp"], undefined);
  const stepBack = evaluateHostHealth(mk("sata", "hdd", 49), readyCpu(), stepAbsent.nextLevels, NOW + 18000);
  assert.equal(offenders(stepBack.health.signals).length, 0);
});

test("row_status_never_claims_healthy_when_offline_asleep_or_unmeasured", () => {
  const mkDrive = (info, metrics = {}) =>
    readDrives(makeDriveCaps("aaaaaaaaaaaa", info, metrics), NOW).drives[0];

  // Offline failed drive must NOT show Healthy.
  const failed = mkDrive(
    { v: 1, node: "sda", bus: "sata", kind: "hdd", state: "ok", src: "smartctl", age: 1, mounts: [] },
    { health: false },
  );
  assert.equal(driveRowStatus(failed, [], false), "offline");

  // Never-measured asleep drive is asleep, not Healthy, and not counted as "checked".
  const asleep = mkDrive(
    { v: 1, node: "sdb", bus: "sata", kind: "hdd", state: "asleep", src: "smartctl", age: 1, mounts: [] },
    {},
  );
  assert.equal(driveRowStatus(asleep, [], true), "asleep");
  assert.equal(
    driveCoverageNote({ v: 1, state: "ok", n: 1, more: false, reportedAt: NOW }, [asleep]),
    "Disk health · 1 asleep",
  );

  // Ok state with no health bool and no OS verdict is unmeasured, not Healthy.
  const noVerdict = mkDrive(
    { v: 1, node: "sdc", bus: "sata", kind: "hdd", state: "ok", src: "smartctl", age: 1, mounts: [] },
    { temperature: 34 },
  );
  assert.equal(driveRowStatus(noVerdict, [], true), "unmeasured");

  // Failed scan note takes precedence even when retained rows exist.
  assert.equal(
    driveCoverageNote({ v: 1, state: "error", n: 0, more: false, reason: "timeout", reportedAt: NOW }, [failed]),
    "Disk health scan failed",
  );
});

test("failed_smart_is_critical_even_with_partial_coverage", () => {
  const caps = mergeCaps(
    new Map([
      [HOST.cpu, cap(HOST.cpu, 10)],
      [HOST.diskFree, cap(HOST.diskFree, 900)],
      [HOST.diskTotal, cap(HOST.diskTotal, 1000)],
    ]),
    makeDriveCaps(
      "aaaaaaaaaaaa",
      { v: 1, node: "sda", sn: "9XYZ", bus: "sata", kind: "hdd", state: "ok", src: "smartctl", age: 1, mounts: [] },
      { health: false },
    ),
    makeDriveCaps(
      "bbbbbbbbbbbb",
      {
        v: 1,
        node: "sdb",
        sn: "2222",
        bus: "sata",
        kind: "hdd",
        state: "partial",
        reason: "permission",
        src: "sysfs",
        age: 1,
        mounts: [],
      },
      {},
    ),
  );

  const partialCpu = {
    status: "partial",
    mean: 10,
    coveredMs: 60_000,
    lastSampleAt: NOW - 5_000,
    fetchedAt: NOW - 1_000,
    samples: 6,
  };
  const { health } = evaluateHostHealth(caps, partialCpu, undefined, NOW);
  const bad = offenders(health.signals);
  assert.equal(bad.length, 1);
  assert.equal(bad[0].level, "crit");
  assert.match(bad[0].phrase, /Drive …9XYZ failed SMART/);
  assert.equal(health.canClaimHealthy, false);
});

test("missing_evidence_does_not_block_healthy", () => {
  const caps = mergeCaps(
    new Map([
      [HOST.cpu, cap(HOST.cpu, 12)],
      [HOST.memory, cap(HOST.memory, 35)],
      [HOST.diskFree, cap(HOST.diskFree, 500)],
      [HOST.diskTotal, cap(HOST.diskTotal, 1000)],
      [DRIVE_SCAN_CAP, cap(DRIVE_SCAN_CAP, JSON.stringify({ v: 1, state: "ok", n: 2, more: false }))],
    ]),
    makeDriveCaps("aaaaaaaaaaaa", {
      v: 1,
      node: "nvme0n1",
      bus: "nvme",
      kind: "ssd",
      state: "partial",
      reason: "tool-missing",
      src: "sysfs",
      age: 2,
      mounts: [],
    }),
    makeDriveCaps("bbbbbbbbbbbb", {
      v: 1,
      node: "sda",
      bus: "sata",
      kind: "hdd",
      state: "unavailable",
      reason: "permission",
      src: "none",
      age: 2,
      mounts: [],
    }),
  );

  const { health } = evaluateHostHealth(caps, readyCpu(12), undefined, NOW);
  assert.equal(offenders(health.signals).length, 0);
  assert.equal(health.canClaimHealthy, true);
  const { scan, drives } = readDrives(caps, NOW);
  assert.equal(driveCoverageNote(scan, drives), "SMART unavailable on 2 drives");
});

test("drive_ids_are_reserved_from_generic_panels", () => {
  const caps = mergeCaps(
    new Map([[DRIVE_SCAN_CAP, cap(DRIVE_SCAN_CAP, JSON.stringify({ v: 1, state: "ok", n: 1, more: false }))]]),
    makeDriveCaps(
      "76d4f8102b90",
      { v: 1, node: "nvme0n1", bus: "nvme", kind: "ssd", state: "ok", src: "smartctl", age: 1, mounts: [] },
      {
        health: true,
        temperature: 42,
        wear: 7,
        reallocated: 0,
        pending: 0,
        uncorrectable: 0,
        "media-errors": 0,
        "critical-warning": 0,
        "power-on-hours": 7800,
        written: 1_000_000,
      },
    ),
  );
  const reserved = consumed(caps);
  for (const id of caps.keys()) {
    assert.ok(DRIVE_CAP.test(id), `${id} should match DRIVE_CAP`);
    assert.ok(reserved.has(id), `${id} should be consumed`);
  }
});

test("signature_changes_on_scan_and_staleness", () => {
  const info = {
    v: 1,
    node: "nvme0n1",
    bus: "nvme",
    kind: "ssd",
    state: "ok",
    src: "smartctl",
    age: 0,
    mounts: [],
  };
  const base = mergeCaps(
    new Map([[DRIVE_SCAN_CAP, cap(DRIVE_SCAN_CAP, JSON.stringify({ v: 1, state: "ok", n: 1, more: false }))]]),
    makeDriveCaps("76d4f8102b90", info, { temperature: 42 }, NOW),
  );
  const sigFresh = driveSignature(base, NOW + 60_000);
  const sigStale = driveSignature(base, NOW + DRIVE_STALE_MS + 1_000);
  assert.notEqual(sigFresh, sigStale);

  const changedScan = new Map(base);
  changedScan.set(
    DRIVE_SCAN_CAP,
    cap(DRIVE_SCAN_CAP, JSON.stringify({ v: 1, state: "error", n: 0, more: false, reason: "timeout" })),
  );
  assert.notEqual(sigFresh, driveSignature(changedScan, NOW + 60_000));
});

test("joins_drives_to_root_and_mounts", () => {
  const caps = mergeCaps(
    makeDriveCaps("aaaaaaaaaaaa", {
      v: 1,
      node: "nvme0n1",
      bus: "nvme",
      kind: "ssd",
      state: "ok",
      src: "smartctl",
      age: 1,
      root: true,
      mounts: ["/boot"],
    }),
    makeDriveCaps("bbbbbbbbbbbb", {
      v: 1,
      node: "sda",
      bus: "sata",
      kind: "hdd",
      state: "ok",
      src: "smartctl",
      age: 1,
      mounts: ["/mnt/legacy"],
    }),
    makeDriveCaps("cccccccccccc", {
      v: 1,
      node: "sdb",
      bus: "sata",
      kind: "hdd",
      state: "ok",
      src: "smartctl",
      age: 1,
      mounts: ["/mnt/legacy"],
    }),
  );

  const { drives } = readDrives(caps, NOW);
  assert.deepEqual(
    drivesForRoot(drives).map((d) => d.info.node),
    ["nvme0n1"],
  );
  assert.deepEqual(
    drivesForMount(drives, "/mnt/legacy").map((d) => d.info.node),
    ["sda", "sdb"],
  );
  assert.deepEqual(drivesForMount(drives, "/nonexistent"), []);
});

test("seeded_property_thresholds_monotone_and_permutation_invariant", () => {
  let state = 0x50454e4154494112n;
  const nextU32 = () => {
    state ^= state >> 12n;
    state ^= state << 25n;
    state ^= state >> 27n;
    return Number(((state * 0x2545f4914f6cdd1dn) >> 32n) & 0xffffffffn);
  };
  const rank = { ok: 0, warn: 1, crit: 2 };

  for (const t of Object.values(DRIVE_THRESHOLDS)) {
    assert.equal(driveLevelWithHysteresis(t.warn, t, "ok"), "warn");
    assert.equal(driveLevelWithHysteresis(t.crit, t, "ok"), "crit");
    assert.equal(driveLevelWithHysteresis(t.crit, t, "warn"), "crit");
    assert.equal(driveLevelWithHysteresis(t.warnClear - 0.01, t, "warn"), "ok");
    assert.equal(driveLevelWithHysteresis(t.warnClear, t, "warn"), "warn");
    assert.equal(driveLevelWithHysteresis(t.critClear - 0.01, t, "crit"), "warn");
    assert.equal(driveLevelWithHysteresis(t.critClear, t, "crit"), "crit");

    for (const prior of ["ok", "warn", "crit"]) {
      let prevRank = -1;
      for (let v = 0; v <= 150; v += 0.5) {
        const lvl = driveLevelWithHysteresis(v, t, prior);
        assert.ok(rank[lvl] >= prevRank, `non-monotone at v=${v}, prior=${prior}`);
        prevRank = rank[lvl];
      }
    }
  }

  const buses = ["nvme", "sata", "sas"];
  const kinds = ["ssd", "hdd"];
  for (let trial = 0; trial < 50; trial++) {
    const entries = [];
    for (let i = 0; i < 4; i++) {
      const id = (trial * 16 + i).toString(16).padStart(12, "0");
      const bus = buses[nextU32() % buses.length];
      const kind = kinds[nextU32() % kinds.length];
      const temp = 25 + (nextU32() % 70);
      const wear = nextU32() % 115;
      const pass = nextU32() % 10 === 0 ? false : true;
      entries.push(
        makeDriveCaps(
          id,
          { v: 1, node: `d${i}`, sn: `S${i}00`, bus, kind, state: "ok", src: "smartctl", age: 1, mounts: [] },
          { health: pass, temperature: temp, wear },
        ),
      );
    }
    const forward = mergeCaps(...entries);
    const reversed = mergeCaps(...[...entries].reverse());
    const w1 = worst(signals(forward, null, undefined, NOW));
    const w2 = worst(signals(reversed, null, undefined, NOW));
    assert.equal(w1, w2);
  }

  const orderedCaps = mergeCaps(
    new Map([
      [HOST.diskFree, cap(HOST.diskFree, 10)],
      [HOST.diskTotal, cap(HOST.diskTotal, 100)],
      [HOST.memory, cap(HOST.memory, 85)],
    ]),
    makeDriveCaps(
      "aaaaaaaaaaaa",
      { v: 1, node: "sda", sn: "1234", bus: "sata", kind: "hdd", state: "ok", src: "smartctl", age: 1, mounts: [] },
      { temperature: 52 },
    ),
  );
  const badKeys = offenders(signals(orderedCaps, null, undefined, NOW)).map((s) => s.key);
  assert.deepEqual(badKeys, ["disk", "drive-aaaaaaaaaaaa-temp", "memory"]);
  assert.ok(CPU_BUCKET_MS > 0);
});
