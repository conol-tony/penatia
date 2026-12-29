// Generates web/test/fixtures/places/manifest.json and bodies/ per Contract §§8.1, 8.8, 8.9
// and asserts all mathematical expectations from Contract §8.8.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { createWorld, T, KNOWN_SINCE, SGT } = require("./engine.cjs");
const { canonicalQuery, entryFileName, sortEntries, verifyContractCheckValues } = require("./manifest.cjs");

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

const entries = [];
const seenFiles = new Set();

function record({ overlay, role, method, path: reqPath, queryObj = {}, step = "", requestBody = null, status, json }) {
  const query = canonicalQuery(queryObj);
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

  // C1 placements by place (24h and 1h windows) & by device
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
    const q = { device_id: id, from: KNOWN_SINCE, to: T };
    const res = w.handlePlacements(q, role);
    record({ overlay: "base", role, method: "GET", path: "/api/v1/locations/placements", queryObj: q, status: res.status, json: res.json });

    // Also record no-window C1 device_id query (used directly by DeviceLocation).
    const qDefault = { device_id: id };
    const resDefault = w.handlePlacements(qDefault, role);
    record({ overlay: "base", role, method: "GET", path: "/api/v1/locations/placements", queryObj: qDefault, status: resDefault.status, json: resDefault.json });
  }
  // Window starting 25 Dec (before history began) -> unknown span!
  const dec25 = SGT(25, 0, 0);
  const preHistQ = { device_id: 4, from: dec25, to: T };
  const preHistRes = w.handlePlacements(preHistQ, role);
  record({ overlay: "base", role, method: "GET", path: "/api/v1/locations/placements", queryObj: preHistQ, status: preHistRes.status, json: preHistRes.json });

  // C2 bucket mode (24h and 1h, CPU / RAM / Disk / Host-only / Climate-only tile calls)
  for (const place of places) {
    for (const [from, to, buckets] of [
      [W24_FROM, W24_TO, 24],
      [W1_FROM, W1_TO, 12],
    ]) {
      const qCpu = { place, capabilities: "x.host.cpu-percent,0x0402/0x0000,0x0405/0x0000", from, to, buckets };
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

  // C3 device measurements (both windowed and default no-query form)
  for (let id = 1; id <= 7; id++) {
    const q = { from: T - 24 * 3_600_000, to: T };
    record({ overlay: "base", role, method: "GET", path: `/api/v1/devices/${id}/measurements`, queryObj: q, ...w.handleMeasurements(id, q) });
    record({ overlay: "base", role, method: "GET", path: `/api/v1/devices/${id}/measurements`, queryObj: {}, ...w.handleMeasurements(id, {}) });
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

// Self-assertions against Contract §8.8 exact numbers!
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

  // Mac mini not listed in Study 24h
  const study24 = w.handleTelemetry({ place: "1/1", capabilities: "x.host.cpu-percent", from: W24_FROM, to: W24_TO, buckets: 24 }).json;
  assert.equal(study24.devices.some((d) => d.device === 4), false, "Mac mini must not appear in Study 24h");
}

// 2. Scripted move-nas scenario (steps move-nas/001..004 per Contract §8.1!)
{
  const w = createWorld("move-nas", "admin");
  const moveReq = { op: "place_many", revision: 12, placements: [{ device_id: 5, site_id: 1, room_id: 1 }] };
  const moveRes = w.handleCatalogWrite(moveReq, "admin");
  assert.equal(moveRes.status, 200);
  assert.equal(moveRes.json.revision, 13);
  record({ overlay: "move-nas", role: "admin", method: "POST", path: "/api/v1/locations", step: "move-nas/001", requestBody: moveReq, ...moveRes });

  const c1AfterMoveQ = { device_id: 5, from: KNOWN_SINCE, to: T };
  record({ overlay: "move-nas", role: "admin", method: "GET", path: "/api/v1/locations/placements", queryObj: c1AfterMoveQ, step: "move-nas/002", ...w.handlePlacements(c1AfterMoveQ, "admin") });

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

  // Undo (move-nas/003) and C1 (move-nas/004)
  const undoReq = { op: "place_many", revision: 13, placements: [{ device_id: 5, site_id: 1, room_id: 2 }] };
  const undoRes = w.handleCatalogWrite(undoReq, "admin");
  assert.equal(undoRes.status, 200);
  assert.equal(undoRes.json.revision, 14);
  record({ overlay: "move-nas", role: "admin", method: "POST", path: "/api/v1/locations", step: "move-nas/003", requestBody: undoReq, ...undoRes });

  const c1AfterUndoQ = { device_id: 5, from: KNOWN_SINCE, to: T + 10 };
  record({ overlay: "move-nas", role: "admin", method: "GET", path: "/api/v1/locations/placements", queryObj: c1AfterUndoQ, step: "move-nas/004", ...w.handlePlacements(c1AfterUndoQ, "admin") });

  // After Undo, the 09:12 reading stays in Study!
  const studyBucketsAfterUndo = w.handleTelemetry({ place: "1/1", capabilities: "x.host.cpu-percent", from: W24_FROM, to: W24_TO, buckets: 24 }).json;
  assert.equal(studyBucketsAfterUndo.devices.find((d) => d.device === 5).series[0].samples, 1);

  // Also record 409 stale_revision conflict + changed-body retry and repeat-POST with different status (§8.1 / A15).
  const wConflict = createWorld("base", "admin");
  const staleReq = { op: "place_many", revision: 11, placements: [{ device_id: 5, site_id: 1, room_id: 1 }] };
  const staleRes = wConflict.handleCatalogWrite(staleReq, "admin");
  assert.equal(staleRes.status, 409);
  record({ overlay: "move-nas", role: "admin", method: "POST", path: "/api/v1/locations", step: "conflict/001", requestBody: staleReq, ...staleRes });

  const retryReq = { op: "place_many", revision: 12, placements: [{ device_id: 5, site_id: 1, room_id: 4 }] };
  const retryRes = wConflict.handleCatalogWrite(retryReq, "admin");
  assert.equal(retryRes.status, 200);
  record({ overlay: "move-nas", role: "admin", method: "POST", path: "/api/v1/locations", step: "conflict/002", requestBody: retryReq, ...retryRes });

  // Repeat same POST body after revision advanced -> 409 (different status for same request body).
  const repeatRes = wConflict.handleCatalogWrite(retryReq, "admin");
  assert.equal(repeatRes.status, 409);
  record({ overlay: "move-nas", role: "admin", method: "POST", path: "/api/v1/locations", step: "conflict/003", requestBody: retryReq, ...repeatRes });
}

// 3. Overlays from §8.8 and §8.9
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
  record({ overlay, role, method: "GET", path: "/api/v1/locations", ...w.getLocations(role) });

  if (overlay === "offline-nas") {
    const b24 = w.handleTelemetry({ place: "1/2", capabilities: "x.host.cpu-percent,0x0402/0x0000,0x0405/0x0000", from: W24_FROM, to: W24_TO, buckets: 24 }, role);
    assert.equal(b24.json.devices.find((d) => d.device === 5).series[0].points.length, 21, "offline-nas must have 21 of 24 buckets");
    record({ overlay, role, method: "GET", path: "/api/v1/locations/telemetry", queryObj: { place: "1/2", capabilities: "x.host.cpu-percent,0x0402/0x0000,0x0405/0x0000", from: W24_FROM, to: W24_TO, buckets: 24 }, ...b24 });

    const p24 = w.handleTelemetry({ place: "1/2", capabilities: ALL_POINT_CAPS, ratios: ALL_POINT_RATIOS, at: M24.join(","), max_age_ms: 900_000 }, role);
    const freshNas24 = p24.json.moments.filter((m) => m.devices.find((d) => d.device === 5).readings[0].fresh).length;
    assert.equal(freshNas24, 22, "offline-nas must have 22 of 25 fresh moments");
    record({ overlay, role, method: "GET", path: "/api/v1/locations/telemetry", queryObj: { place: "1/2", capabilities: ALL_POINT_CAPS, ratios: ALL_POINT_RATIOS, at: M24.join(","), max_age_ms: 900_000 }, ...p24 });

    const p1 = w.handleTelemetry({ place: "1/2", capabilities: ALL_POINT_CAPS, ratios: ALL_POINT_RATIOS, at: M1.join(","), max_age_ms: 900_000 }, role);
    const freshNas1 = p1.json.moments.filter((m) => m.devices.find((d) => d.device === 5).readings[0].fresh).length;
    assert.equal(freshNas1, 0, "offline-nas must have 0 of 13 fresh moments in 1h");
    record({ overlay, role, method: "GET", path: "/api/v1/locations/telemetry", queryObj: { place: "1/2", capabilities: ALL_POINT_CAPS, ratios: ALL_POINT_RATIOS, at: M1.join(","), max_age_ms: 900_000 }, ...p1 });
  }

  if (overlay === "reader-hidden") {
    const from26 = SGT(26, 11, 0);
    const c1Dev4 = w.handlePlacements({ device_id: 4, from: from26, to: T }, "reader");
    assert.ok(c1Dev4.json.spans.some((s) => s.kind === "unknown"), "reader-hidden device 4 must show unknown for hidden Study visit");
    record({ overlay, role, method: "GET", path: "/api/v1/locations/placements", queryObj: { device_id: 4, from: from26, to: T }, ...c1Dev4 });

    const bStudio = w.handleTelemetry({ place: "1/2", capabilities: "x.host.cpu-percent", from: from26, to: T, buckets: 46 }, "reader");
    assert.ok(bStudio.json.devices.find((d) => d.device === 4).unknown.length > 0, "reader-hidden Studio bucket mode must include unknown[]");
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
