// Generates web/test/fixtures/places/manifest.json and bodies/ per Contract §§8.1, 8.8, 8.9
// and asserts all mathematical expectations from Contract §8.8.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { createWorld, T, KNOWN_SINCE, SGT } = require("./engine.cjs");
const { entryFileName, materializeDefaults, requestQuery, sortEntries, verifyContractCheckValues } = require("./manifest.cjs");

verifyContractCheckValues();

const DIR = __dirname;
const BODIES_DIR = path.join(DIR, "bodies");
fs.rmSync(BODIES_DIR, { recursive: true, force: true });
fs.mkdirSync(BODIES_DIR, { recursive: true });

const W24_TO = Math.ceil(T / 3_600_000) * 3_600_000;
const W24_FROM = W24_TO - 24 * 3_600_000;
const W1_TO = Math.ceil(T / 300_000) * 300_000;
const W1_FROM = W1_TO - 12 * 300_000;

const M24 = Array.from({ length: 25 }, (_, i) => T - (24 - i) * 3_600_000);
const M1 = Array.from({ length: 13 }, (_, i) => T - (12 - i) * 300_000);

const ALL_POINT_CAPS = "x.host.cpu-percent,x.host.memory-percent,0x0402/0x0000,0x0405/0x0000";
const ALL_POINT_RATIOS = "x.host.disk-used:x.host.disk-total";
const PLACE_CPU_CLIM_CAPS = "x.host.cpu-percent,0x0402/0x0000,0x0405/0x0000";

const entries = [];
const seenFiles = new Set();

function record({ overlay, role, method, path: reqPath, queryObj = {}, step = "", requestBody = null, status, json }) {
  const query = requestQuery(reqPath, queryObj);
  const file = entryFileName({ overlay, role, method, path: reqPath, query, step });
  assert.ok(!seenFiles.has(file), `Duplicate manifest key: ${overlay}/${role}/${method}/${reqPath}?${query}#${step}`);
  seenFiles.add(file);
  fs.writeFileSync(path.join(BODIES_DIR, file), JSON.stringify(json, null, 2) + "\n", "utf8");
  entries.push({
    overlay,
    role,
    method,
    path: reqPath,
    query,
    step,
    request: {
      content_type: requestBody !== null ? "application/json" : null,
      body: requestBody,
      body_file: null,
    },
    status,
    file,
  });
}

/** One read of a world, answered for its full query with every default written out. */
function readOf(w, role, reqPath, queryObj = {}) {
  const full = Object.fromEntries(materializeDefaults(reqPath, queryObj));
  const measurements = /^\/api\/v1\/devices\/(\d+)\/measurements$/.exec(reqPath);
  const res = measurements
    ? w.handleMeasurements(Number(measurements[1]), full)
    : {
        "/api/v1/devices": () => w.getDevices(),
        "/api/v1/locations": () => w.getLocations(role),
        "/api/v1/locations/placements": () => w.handlePlacements(full, role),
        "/api/v1/locations/telemetry": () => w.handleTelemetry(full, role),
        "/api/v1/locations/audit": () => w.handleAudit(full, role),
      }[reqPath]();
  return { path: reqPath, queryObj: full, status: res.status, json: res.json };
}

function placeSnapshotReads(w, { role, places, include1h = false, includePoints = false, deviceIds = [] }) {
  const reads = [];
  for (const place of places) {
    const windows = include1h
      ? [
          [W24_FROM, W24_TO, 24],
          [W1_FROM, W1_TO, 12],
        ]
      : [[W24_FROM, W24_TO, 24]];
    for (const [from, to, buckets] of windows) {
      reads.push(readOf(w, role, "/api/v1/locations/placements", { place, from, to }));
      reads.push(readOf(w, role, "/api/v1/locations/telemetry", { place, capabilities: PLACE_CPU_CLIM_CAPS, from, to, buckets }));
    }
    if (includePoints) {
      for (const grid of include1h ? [M24, M1] : [M24]) {
        const q = { place, capabilities: ALL_POINT_CAPS, ratios: ALL_POINT_RATIOS, at: grid.join(",") };
        reads.push(readOf(w, role, "/api/v1/locations/telemetry", q));
      }
    }
    if (role === "admin") reads.push(readOf(w, role, "/api/v1/locations/audit", { limit: 4, place }));
  }
  for (const id of deviceIds) reads.push(readOf(w, role, `/api/v1/devices/${id}/measurements`));
  return reads;
}

function recordPlaceSnapshot(w, { overlay, ...opts }) {
  for (const read of placeSnapshotReads(w, opts)) record({ overlay, role: opts.role, method: "GET", ...read });
}

/**
 * One script: a slug whose operations are numbered 001, 002, … before anything is dispatched.
 * Reads of one state are ordered by path, then canonical query (§8.1); every operation has its own number.
 */
function scriptRecorder(overlay, role, slug) {
  let n = 0;
  const next = () => `${slug}/${String(++n).padStart(3, "0")}`;
  return {
    write(body, res) {
      record({ overlay, role, method: "POST", path: "/api/v1/locations", step: next(), requestBody: body, ...res });
    },
    reads(list) {
      const keyed = list.map((read) => ({ read, query: requestQuery(read.path, read.queryObj) }));
      keyed.sort((a, b) => (a.read.path < b.read.path ? -1 : a.read.path > b.read.path ? 1 : a.query < b.query ? -1 : 1));
      keyed.forEach((k, i) => {
        const prev = keyed[i - 1];
        assert.ok(!prev || prev.read.path !== k.read.path || prev.query !== k.query, `${slug} reads ${k.read.path}?${k.query} twice in one state`);
        record({ overlay, role, method: "GET", step: next(), ...k.read });
      });
    },
  };
}

// 1. Base standalone GETs for admin and reader (replayed by #22 against live.sql!)
for (const role of ["admin", "reader"]) {
  const w = createWorld("base", role);
  const devRes = w.getDevices();
  record({ overlay: "base", role, method: "GET", path: "/api/v1/devices", status: devRes.status, json: devRes.json });

  const locRes = w.getLocations(role);
  record({ overlay: "base", role, method: "GET", path: "/api/v1/locations", status: locRes.status, json: locRes.json });

  const places = role === "admin"
    ? ["1", "1/1", "1/2", "1/3", "1/4", "1/direct", "unassigned"]
    : ["1", "1/1", "1/2", "1/3", "unassigned"]; // reader projection hides empty Bedroom (1/4)

  // C1 placements by place (24h and 1h windows) & by device (materialize default once!)
  for (const place of places) {
    for (const [from, to] of [
      [W24_FROM, W24_TO],
      [W1_FROM, W1_TO],
    ]) {
      const q = { place, from, to };
      const res = w.handlePlacements(q, role);
      record({ overlay: "base", role, method: "GET", path: "/api/v1/locations/placements", queryObj: q, status: res.status, json: res.json });
    }
  }
  for (let id = 1; id <= 7; id++) {
    record({ overlay: "base", role, method: "GET", ...readOf(w, role, "/api/v1/locations/placements", { device_id: id }) });
  }
  // Pre-history window starting 25 Dec (before history began) -> unknown span!
  const dec25 = SGT(25, 0, 0);
  const preHistQ = { device_id: 4, from: dec25, to: T };
  const preHistRes = w.handlePlacements(preHistQ, role);
  record({ overlay: "base", role, method: "GET", path: "/api/v1/locations/placements", queryObj: preHistQ, status: preHistRes.status, json: preHistRes.json });

  // Natural 24h pre-history window when clock is at SGT(26, 15, 12) (no harness window rewriting!)
  if (role === "admin") {
    const preTo = SGT(26, 16, 0);
    const preFrom = preTo - 24 * 3_600_000;
    record({ overlay: "base", role, method: "GET", path: "/api/v1/locations/placements", queryObj: { place: "1/2", from: preFrom, to: preTo }, ...w.handlePlacements({ place: "1/2", from: preFrom, to: preTo }, role) });
    record({ overlay: "base", role, method: "GET", path: "/api/v1/locations/telemetry", queryObj: { place: "1/2", capabilities: PLACE_CPU_CLIM_CAPS, from: preFrom, to: preTo, buckets: 24 }, ...w.handleTelemetry({ place: "1/2", capabilities: PLACE_CPU_CLIM_CAPS, from: preFrom, to: preTo, buckets: 24 }, role) });
    // The moments the comparison shows at that clock: 20 of the 25 lie before history began.
    const preAt = Array.from({ length: 25 }, (_, i) => SGT(26, 15, 12) - (24 - i) * 3_600_000).join(",");
    record({ overlay: "base", role, method: "GET", ...readOf(w, role, "/api/v1/locations/telemetry", { place: "1/2", capabilities: ALL_POINT_CAPS, ratios: ALL_POINT_RATIOS, at: preAt }) });
  }

  // C2 bucket mode (24h and 1h, CPU / RAM / Disk / Host-only / Climate-only tile calls)
  for (const place of places) {
    for (const [from, to, buckets] of [
      [W24_FROM, W24_TO, 24],
      [W1_FROM, W1_TO, 12],
    ]) {
      const qCpu = { place, capabilities: PLACE_CPU_CLIM_CAPS, from, to, buckets };
      record({ overlay: "base", role, method: "GET", path: "/api/v1/locations/telemetry", queryObj: qCpu, ...w.handleTelemetry(qCpu, role) });

      const qCpuOnly = { place, capabilities: "x.host.cpu-percent", from, to, buckets };
      record({ overlay: "base", role, method: "GET", path: "/api/v1/locations/telemetry", queryObj: qCpuOnly, ...w.handleTelemetry(qCpuOnly, role) });

      const qClimOnly = { place, capabilities: "0x0402/0x0000,0x0405/0x0000", from, to, buckets };
      record({ overlay: "base", role, method: "GET", path: "/api/v1/locations/telemetry", queryObj: qClimOnly, ...w.handleTelemetry(qClimOnly, role) });

      const qRam = { place, capabilities: "x.host.memory-percent,0x0402/0x0000,0x0405/0x0000", from, to, buckets };
      record({ overlay: "base", role, method: "GET", path: "/api/v1/locations/telemetry", queryObj: qRam, ...w.handleTelemetry(qRam, role) });

      const qRamOnly = { place, capabilities: "x.host.memory-percent", from, to, buckets };
      record({ overlay: "base", role, method: "GET", path: "/api/v1/locations/telemetry", queryObj: qRamOnly, ...w.handleTelemetry(qRamOnly, role) });

      const qDisk = { place, capabilities: "0x0402/0x0000,0x0405/0x0000", ratios: ALL_POINT_RATIOS, from, to, buckets };
      record({ overlay: "base", role, method: "GET", path: "/api/v1/locations/telemetry", queryObj: qDisk, ...w.handleTelemetry(qDisk, role) });

      const qDiskOnly = { place, ratios: ALL_POINT_RATIOS, from, to, buckets };
      record({ overlay: "base", role, method: "GET", path: "/api/v1/locations/telemetry", queryObj: qDiskOnly, ...w.handleTelemetry(qDiskOnly, role) });
    }

    // C2 point mode: 25 moments (24h) and 13 moments (1h)
    const p24 = { place, capabilities: ALL_POINT_CAPS, ratios: ALL_POINT_RATIOS, at: M24.join(","), max_age_ms: 900_000 };
    record({ overlay: "base", role, method: "GET", path: "/api/v1/locations/telemetry", queryObj: p24, ...w.handleTelemetry(p24, role) });

    const p1 = { place, capabilities: ALL_POINT_CAPS, ratios: ALL_POINT_RATIOS, at: M1.join(","), max_age_ms: 900_000 };
    record({ overlay: "base", role, method: "GET", path: "/api/v1/locations/telemetry", queryObj: p1, ...w.handleTelemetry(p1, role) });
  }

  // Exact peak point requests for Home (00:12 and 16:12) and Studio (16:12)
  for (const [place, peakAt] of [
    ["1", T - 540 * 60_000],
    ["1", T - 1020 * 60_000],
    ["1/2", T - 1020 * 60_000],
  ]) {
    const pq = { place, capabilities: ALL_POINT_CAPS, ratios: ALL_POINT_RATIOS, at: String(peakAt), max_age_ms: 900_000 };
    record({ overlay: "base", role, method: "GET", path: "/api/v1/locations/telemetry", queryObj: pq, ...w.handleTelemetry(pq, role) });
  }

  // C3 device measurements (default representation materialized once per device, A15)
  for (let id = 1; id <= 7; id++) {
    record({ overlay: "base", role, method: "GET", ...readOf(w, role, `/api/v1/devices/${id}/measurements`) });
  }

  // C5 audit (admin only for standalone base GETs)
  if (role === "admin") {
    const qAll = { limit: 50, after: 0 };
    record({ overlay: "base", role, method: "GET", path: "/api/v1/locations/audit", queryObj: qAll, ...w.handleAudit(qAll, role) });
    for (const place of places) {
      const qp = { limit: 4, place };
      const auditRes = w.handleAudit(qp, role);
      if (place === "1/direct") {
        assert.equal(auditRes.json.events.some((ev) => ev.op === "create_site"), false, "1/direct audit must not contain create_site");
      }
      record({ overlay: "base", role, method: "GET", path: "/api/v1/locations/audit", queryObj: qp, ...auditRes });
    }
  }
}

// Self-assertions against Contract §8.8 & A15 exact numbers!
{
  const w = createWorld("base", "admin");
  // Living room 24h temperature: 14 of 24 buckets, 156 samples
  const lr = w.handleTelemetry({ place: "1/3", capabilities: "0x0402/0x0000", from: W24_FROM, to: W24_TO, buckets: 24 }).json;
  const lrSeries = lr.devices[0].series[0];
  assert.equal(lrSeries.points.length, 14, "Living room 24h must have 14 populated buckets");
  assert.equal(lrSeries.samples, 156, "Living room 24h must have 156 samples");

  // Living room 24h moments: sensor inside at 13 of 25
  const lrPts = w.handleTelemetry({ place: "1/3", capabilities: "x.host.cpu-percent,0x0402/0x0000", at: M24.join(","), max_age_ms: 900_000 }).json;
  const insideMoments = lrPts.moments.filter((m) => m.devices[0].inside === true);
  assert.equal(insideMoments.length, 13, "Living room sensor must be inside at 13 of 25 moments");
  assert.equal(insideMoments[0].devices[0].readings[0].reason, "unsupported", "Daikin remote CPU must be unsupported");

  // Mac mini not listed in Study 24h buckets OR in Study point mode at [25 Dec noon, T] (A15)
  const study24 = w.handleTelemetry({ place: "1/1", capabilities: "x.host.cpu-percent", from: W24_FROM, to: W24_TO, buckets: 24 }).json;
  assert.equal(study24.devices.some((d) => d.device === 4), false, "Mac mini must not appear in Study 24h");
  const studyPreNoon = w.handleTelemetry({ place: "1/1", capabilities: "x.host.cpu-percent", at: `${SGT(25, 12, 0)},${T}`, max_age_ms: 900_000 }).json;
  assert.equal(studyPreNoon.moments[0].devices.some((d) => d.device === 4), false, "Study at [25 Dec noon, T] must NOT return non-current Mac mini (A15)");
  assert.equal(studyPreNoon.moments[1].devices.some((d) => d.device === 4), false, "Study at [25 Dec noon, T] must NOT return non-current Mac mini (A15)");
}

// 2. Scripted move-nas scenario. Its own script is exactly move, C1, Undo, C1 = 001–004 (§8.1).
// Everything else a page reads in each of the three states has its own script beside it.
{
  const w = createWorld("move-nas", "admin");
  const script = scriptRecorder("move-nas", "admin", "move-nas");
  const nasC1 = () => readOf(w, "admin", "/api/v1/locations/placements", { device_id: 5 });
  const pageReads = (slug, places) =>
    scriptRecorder("move-nas", "admin", slug).reads([
      readOf(w, "admin", "/api/v1/devices"),
      readOf(w, "admin", "/api/v1/locations"),
      ...placeSnapshotReads(w, { role: "admin", places, includePoints: true, deviceIds: [1, 2, 4, 5, 6] }),
    ]);
  pageReads("move-nas-before", ["1/2"]);

  // Step move-nas/001: Move NAS Studio (1/2) -> Study (1/1)
  const moveReq = { op: "place_many", revision: 12, placements: [{ device_id: 5, site_id: 1, room_id: 1 }] };
  const moveRes = w.handleCatalogWrite(moveReq, "admin");
  assert.equal(moveRes.status, 200);
  assert.equal(moveRes.json.revision, 13);
  script.write(moveReq, moveRes);

  // Step move-nas/002: C1 of the moved device. The page reads of this state are the script move-nas-moved.
  script.reads([nasC1()]);
  pageReads("move-nas-moved", ["1/2", "1/1", "1"]);

  // Verify §8.8 move-nas exact numbers!
  const studioPts = w.handleTelemetry({ place: "1/2", capabilities: "x.host.cpu-percent", at: M24.join(","), max_age_ms: 900_000 }).json;
  const studyPts = w.handleTelemetry({ place: "1/1", capabilities: "x.host.cpu-percent", at: M24.join(","), max_age_ms: 900_000 }).json;
  const homePts = w.handleTelemetry({ place: "1", capabilities: "x.host.cpu-percent", at: M24.join(","), max_age_ms: 900_000 }).json;
  const countNasInside = (resp) => resp.moments.filter((m) => m.devices.find((d) => d.device === 5)?.inside === true).length;
  assert.equal(countNasInside(studioPts), 24, "move-nas: Studio NAS moments must be 24");
  assert.equal(countNasInside(studyPts), 1, "move-nas: Study NAS moments must be 1");
  assert.equal(countNasInside(homePts), 25, "move-nas: Home NAS moments must be 25");

  const studyLatest = studyPts.moments[24].devices.find((d) => d.device === 5).readings[0];
  assert.equal(studyLatest.value, 6);
  assert.equal(studyLatest.sample_at, T);
  assert.equal(studyLatest.age_ms, 0);

  const studioBuckets = w.handleTelemetry({ place: "1/2", capabilities: "x.host.cpu-percent", from: W24_FROM, to: W24_TO, buckets: 24 }).json;
  const studyBuckets = w.handleTelemetry({ place: "1/1", capabilities: "x.host.cpu-percent", from: W24_FROM, to: W24_TO, buckets: 24 }).json;
  const homeBuckets = w.handleTelemetry({ place: "1", capabilities: "x.host.cpu-percent", from: W24_FROM, to: W24_TO, buckets: 24 }).json;
  assert.equal(studioBuckets.devices.find((d) => d.device === 5).series[0].samples, 278);
  assert.equal(studyBuckets.devices.find((d) => d.device === 5).series[0].samples, 1);
  assert.equal(homeBuckets.devices.find((d) => d.device === 5).series[0].samples, 279);

  // Step move-nas/003: Undo POST (Study -> Studio, rev 13 -> 14)
  const undoReq = { op: "place_many", revision: 13, placements: [{ device_id: 5, site_id: 1, room_id: 2 }] };
  const undoRes = w.handleCatalogWrite(undoReq, "admin");
  assert.equal(undoRes.status, 200);
  assert.equal(undoRes.json.revision, 14);
  script.write(undoReq, undoRes);

  // Step move-nas/004: C1 of the moved device. The page reads of this state are the script move-nas-undone.
  script.reads([nasC1()]);
  pageReads("move-nas-undone", ["1/2", "1/1", "1"]);

  // After Undo, the 09:12 reading stays in Study!
  const studyBucketsAfterUndo = w.handleTelemetry({ place: "1/1", capabilities: "x.host.cpu-percent", from: W24_FROM, to: W24_TO, buckets: 24 }).json;
  assert.equal(studyBucketsAfterUndo.devices.find((d) => d.device === 5).series[0].samples, 1);
  const studyPtsAfterUndo = w.handleTelemetry({ place: "1/1", capabilities: "x.host.cpu-percent", at: M24.join(","), max_age_ms: 900_000 }).json;
  const studyLatestAfterUndo = studyPtsAfterUndo.moments[24].devices.find((d) => d.device === 5).readings[0];
  assert.equal(studyLatestAfterUndo.value, 6);
  assert.equal(studyLatestAfterUndo.sample_at, T);
  assert.equal(studyLatestAfterUndo.age_ms, 0);
}

// 2a. Scripted conflict: another client renames Bedroom, so the first move is stale (409); the retry carries the new
// revision and succeeds; the same body sent again is refused with a different status. C2 is read in both modes.
{
  const w = createWorld("move-nas", "admin");
  const script = scriptRecorder("move-nas", "admin", "conflict");
  const pageReads = () =>
    script.reads([
      readOf(w, "admin", "/api/v1/devices"),
      readOf(w, "admin", "/api/v1/locations"),
      ...placeSnapshotReads(w, { role: "admin", places: ["1/2"], includePoints: true, deviceIds: [2, 4, 5] }),
    ]);
  const send = (revision, status, code) => {
    const body = { op: "place_many", revision, placements: [{ device_id: 5, site_id: 1, room_id: 1 }] };
    const res = w.handleCatalogWrite(body, "admin");
    assert.equal(res.status, status);
    if (code) assert.equal(res.json.code, code);
    script.write(body, res);
  };
  pageReads();
  const other = w.handleCatalogWrite({ op: "rename_room", revision: 12, room_id: 4, name: "Guest room" }, "admin");
  assert.equal(other.json.revision, 13);
  send(12, 409, "stale_revision");
  pageReads();
  send(13, 200);
  pageReads();
  send(13, 409, "stale_revision");
}

// 2b. Scripted manage-flow scenario: every bulk move, Undo, rename and delete the browser suite performs.
// One script: each write is followed by the reads of the state it leaves behind, every operation with its own number.
{
  const overlay = "manage-flow";
  const role = "admin";
  const w = createWorld(overlay, role);
  const many = (revision, ...rows) => ({
    op: "place_many",
    revision,
    placements: rows.map(([device_id, site_id, room_id]) => ({ device_id, site_id, room_id })),
  });
  const script = [
    { places: ["1/4"] },
    { write: many(12, [3, 1, 4]), places: ["1/4"] },
    { write: many(13, [3, null, null]), places: ["1/4", "1"] },
    { write: many(14, [3, 1, null]), places: ["1"] },
    { write: many(15, [3, null, null]), places: ["1", "1/2"] },
    { write: many(16, [4, 1, 4], [5, 1, 4]), places: ["1/2"] },
    { write: many(18, [4, 1, 2], [5, 1, 2]), places: ["1/2", "1/1"] },
    { write: { op: "rename_room", revision: 20, room_id: 1, name: "Studio Annex" }, places: ["1/1", "1/2"], deletePlace: "1/4" },
    { write: { op: "delete_room", revision: 21, room_id: 4 }, places: [] },
  ];
  const recorder = scriptRecorder(overlay, role, "manage-flow");
  script.forEach(({ write, places, deletePlace }, i) => {
    if (write) {
      const res = w.handleCatalogWrite(write, role);
      assert.equal(res.status, 200, `manage-flow write ${i} must succeed: ${JSON.stringify(res.json)}`);
      recorder.write(write, res);
    }
    recorder.reads([
      readOf(w, role, "/api/v1/devices"),
      readOf(w, role, "/api/v1/locations"),
      ...placeSnapshotReads(w, { role, places, deviceIds: [1, 2, 3, 4, 5, 6] }),
      ...(deletePlace ? [readOf(w, role, "/api/v1/locations/placements", { place: deletePlace })] : []),
    ]);
  });
}

// 3. Overlays from §8.8 and §8.9 (all recorded completely for strict §8.1 manifest replay!)
for (const [overlay, role] of [
  ["offline-nas", "admin"],
  ["nodata-nas", "admin"],
  ["stale-daikin", "admin"],
  ["readonly", "reader"],
  ["reader-hidden", "reader"],
  ["catalog-fail", "admin"],
  ["empty-catalog", "admin"],
  ["same-name", "admin"],
  ["two-climate-endpoints", "admin"],
  ["mixed-units", "admin"],
  ["combined-devices", "admin"],
]) {
  const w = createWorld(overlay, role);
  record({ overlay, role, method: "GET", path: "/api/v1/devices", ...w.getDevices() });
  if (overlay === "catalog-fail") {
    // Explicit step for catalogue failure (A15)
    record({ overlay, role, method: "GET", path: "/api/v1/locations", step: "catalog-fail/001", ...w.getLocations(role) });
    continue;
  }
  record({ overlay, role, method: "GET", path: "/api/v1/locations", ...w.getLocations(role) });

  if (overlay === "offline-nas") {
    // Map tiles + Studio 24h & 1h buckets & points
    for (const mapPlace of ["1/1", "1/2", "1/3", "unassigned"]) {
      const qTile = mapPlace === "1/3"
        ? { place: mapPlace, capabilities: "0x0402/0x0000,0x0405/0x0000", from: W24_FROM, to: W24_TO, buckets: 24 }
        : { place: mapPlace, capabilities: "x.host.cpu-percent", from: W24_FROM, to: W24_TO, buckets: 24 };
      record({ overlay, role, method: "GET", path: "/api/v1/locations/telemetry", queryObj: qTile, ...w.handleTelemetry(qTile, role) });
    }
    recordPlaceSnapshot(w, {
      overlay,
      role,
      places: ["1/2"],
      include1h: true,
      includePoints: true,
      deviceIds: [2, 4, 5],
    });
    const b24 = w.handleTelemetry({ place: "1/2", capabilities: PLACE_CPU_CLIM_CAPS, from: W24_FROM, to: W24_TO, buckets: 24 }, role);
    assert.equal(b24.json.devices.find((d) => d.device === 5).series[0].points.length, 21, "offline-nas must have 21 of 24 buckets");
    const p24 = w.handleTelemetry({ place: "1/2", capabilities: ALL_POINT_CAPS, ratios: ALL_POINT_RATIOS, at: M24.join(","), max_age_ms: 900_000 }, role);
    assert.equal(p24.json.moments.filter((m) => m.devices.find((d) => d.device === 5).readings[0].fresh).length, 22, "offline-nas must have 22 of 25 fresh moments");
    const p1 = w.handleTelemetry({ place: "1/2", capabilities: ALL_POINT_CAPS, ratios: ALL_POINT_RATIOS, at: M1.join(","), max_age_ms: 900_000 }, role);
    assert.equal(p1.json.moments.filter((m) => m.devices.find((d) => d.device === 5).readings[0].fresh).length, 0, "offline-nas must have 0 of 13 fresh moments in 1h");
  }

  if (overlay === "nodata-nas" || overlay === "readonly" || overlay === "same-name" || overlay === "two-climate-endpoints" || overlay === "mixed-units") {
    recordPlaceSnapshot(w, {
      overlay,
      role,
      places: ["1/2"],
      includePoints: overlay === "two-climate-endpoints" || overlay === "mixed-units",
      deviceIds: [2, 4, 5],
    });
  }

  if (overlay === "stale-daikin") {
    recordPlaceSnapshot(w, {
      overlay,
      role,
      places: ["1/3"],
      include1h: true,
      includePoints: false,
      deviceIds: [],
    });
  }

  if (overlay === "combined-devices") {
    recordPlaceSnapshot(w, {
      overlay,
      role,
      places: ["1/1"],
      includePoints: false,
      deviceIds: [1, 5, 6],
    });
  }

  if (overlay === "empty-catalog") {
    // Map only shows Unassigned tile (7 devices: 6 hosts + 1 climate sensor)
    const qUn = { place: "unassigned", capabilities: PLACE_CPU_CLIM_CAPS, from: W24_FROM, to: W24_TO, buckets: 24 };
    record({ overlay, role, method: "GET", path: "/api/v1/locations/telemetry", queryObj: qUn, ...w.handleTelemetry(qUn, role) });
  }

  if (overlay === "reader-hidden") {
    // Device 4 default C1 shows hidden 26 Dec Study visit as unknown; Studio 24h at normal T shows real time-specific unknown -> inside transitions for devices 1 & 6!
    const c1Dev4Default = w.handlePlacements({ device_id: 4 }, "reader");
    assert.ok(c1Dev4Default.json.spans.some((s) => s.kind === "unknown"), "reader-hidden device 4 default C1 must show unknown for hidden Study visit");
    record({ overlay, role, method: "GET", ...readOf(w, role, "/api/v1/locations/placements", { device_id: 4 }) });

    recordPlaceSnapshot(w, {
      overlay,
      role,
      places: ["1/2"],
      includePoints: true,
      deviceIds: [1, 2, 4, 5, 6],
    });

    // Verify real time-specific moments in Studio 24h: 09:12..20:12 (12 moments) have 2 unknown (1 & 6), 21:12..09:12 (13 moments) have 5 inside!
    const pStudio24 = w.handleTelemetry({ place: "1/2", capabilities: ALL_POINT_CAPS, ratios: ALL_POINT_RATIOS, at: M24.join(","), max_age_ms: 900_000 }, "reader").json;
    const unknownMoments = pStudio24.moments.filter((m) => m.devices.filter((d) => d.inside === null).length === 2);
    const fullInsideMoments = pStudio24.moments.filter((m) => m.devices.filter((d) => d.inside === true).length === 5);
    assert.equal(unknownMoments.length, 12, "reader-hidden Studio 24h must have 12 moments with 2 unknown devices (1 & 6 in hidden Study)");
    assert.equal(fullInsideMoments.length, 13, "reader-hidden Studio 24h must have 13 moments with all 5 devices inside");

    // Also keep §8.8 26 Dec assertions & explicit 26 Dec manifest records
    const from26 = SGT(26, 11, 0);
    const c1Dev4 = w.handlePlacements({ device_id: 4, from: from26, to: T }, "reader");
    assert.ok(c1Dev4.json.spans.some((s) => s.kind === "unknown"));
    // The window from 26 Dec 11:00 to T is C1's own default, so it is the entry recorded above.
    assert.equal(from26, KNOWN_SINCE);

    const bStudio = w.handleTelemetry({ place: "1/2", capabilities: "x.host.cpu-percent", from: from26, to: T, buckets: 46 }, "reader");
    assert.ok(bStudio.json.devices.find((d) => d.device === 4).unknown.length > 0);
    record({ overlay, role, method: "GET", path: "/api/v1/locations/telemetry", queryObj: { place: "1/2", capabilities: "x.host.cpu-percent", from: from26, to: T, buckets: 46 }, ...bStudio });

    const pNoon = w.handleTelemetry({ place: "1/2", capabilities: ALL_POINT_CAPS, ratios: ALL_POINT_RATIOS, at: String(SGT(26, 12, 0)), max_age_ms: 900_000 }, "reader");
    const dev4AtNoon = pNoon.json.moments[0].devices.find((d) => d.device === 4);
    assert.equal(dev4AtNoon.inside, null);
    assert.equal(dev4AtNoon.readings[0].reason, "unknown");
    record({ overlay, role, method: "GET", path: "/api/v1/locations/telemetry", queryObj: { place: "1/2", capabilities: ALL_POINT_CAPS, ratios: ALL_POINT_RATIOS, at: String(SGT(26, 12, 0)), max_age_ms: 900_000 }, ...pNoon });
  }
}

const manifest = { version: 1, entries: sortEntries(entries) };
fs.writeFileSync(path.join(DIR, "manifest.json"), JSON.stringify(manifest, null, 2) + "\n", "utf8");
console.log(`Generated ${manifest.entries.length} fixture entries in web/test/fixtures/places/manifest.json (all §8.1 & §8.8 assertions passed).`);
