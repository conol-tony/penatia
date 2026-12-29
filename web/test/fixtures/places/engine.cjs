// Deterministic §8.8 and §8.9 Contract C fixture engine.
// Used both to generate web/test/fixtures/places/manifest.json + bodies/
// and to verify dynamic mutations in web/test/places.cjs.

const T = Date.parse("2026-12-28T01:12:00Z"); // Mon 28 Dec 2026, 09:12 SGT
const KNOWN_SINCE = Date.parse("2026-12-26T03:00:00Z"); // 26 Dec 11:00 SGT
const CREATED_AT = Date.parse("2026-12-20T02:00:00Z");
const SGT = (day, hh, mm) => Date.UTC(2026, 11, day, hh - 8, mm, 0);

const HOST_BASES = {
  1: { name: "tony-minipc", cpu: 12, mem: 42, disk: 36 },
  2: { name: "zspace-t2", cpu: 24, mem: 61, disk: 49 },
  3: { name: "MacBook Pro", cpu: 17, mem: 63, disk: 90 },
  4: { name: "Mac mini", cpu: 8, mem: 51, disk: 54 },
  5: { name: "NAS", cpu: 6, mem: 38, disk: 67 },
  6: { name: "TONY-WIN-MINIPC", cpu: 14, mem: 37, disk: 43 },
};

const WAVE = [0, 2, 3, 1, -2, -3, -1];
const MEM_WAVE = [0, 1, 0, -1];
const TEMP_WAVE = [0, 0.1, 0.2, 0.1, 0, -0.1, -0.2, -0.1];
const HUM_WAVE = [0, 1, 0, -1];

function makeCap(id, type, unit, label, value, reportedAt) {
  return {
    id,
    type,
    unit,
    min: unit === "%" ? 0 : null,
    max: unit === "%" ? 100 : null,
    writable: false,
    can_set: false,
    nullable: false,
    label,
    choices: [],
    fidelity: "reported",
    value,
    reported_at: reportedAt,
    pending: false,
  };
}

function buildSamplesForDevice(id, opts = {}) {
  // Returns Map<`${ep}:${cap}`, { endpoint, capability, unit, points: [ts, val][] }>
  const out = new Map();
  const add = (endpoint, capability, unit, pts) => {
    out.set(`${endpoint}:${capability}`, { endpoint, capability, unit, points: pts });
  };

  const hostBase = HOST_BASES[id];
  if (hostBase) {
    const cpuPts = [];
    const memPts = [];
    const usedPts = [];
    const totalPts = [];
    const freePts = [];
    const minM = opts.offlineNas && id === 5 ? 150 : opts.offlineMini && id === 1 ? 150 : 0;
    const noSamples = Boolean(opts.nodataNas && id === 5);
    const cpuUnit = opts.mixedUnits && id === 4 ? "load" : "%";

    if (!noSamples) {
      for (let m = 1440; m >= minM; m -= 5) {
        const j = m / 5;
        const ts = T - m * 60_000;
        let cpu = hostBase.cpu + WAVE[(j * (1 + (id % 3))) % 7];
        if (id === 5 && m === 1020) cpu = 34.1;
        if (id === 2 && m === 540) cpu = 35.6;
        if (opts.mixedUnits && id === 4) cpu = Number((cpu / 10).toFixed(2));
        const mem = hostBase.mem + MEM_WAVE[j % 4];
        const total = 1_000_000_000_000;
        const used = hostBase.disk * 10_000_000_000;
        const free = total - used;
        cpuPts.push([ts, cpu]);
        memPts.push([ts, mem]);
        usedPts.push([ts, used]);
        totalPts.push([ts, total]);
        freePts.push([ts, free]);
      }
    }
    add(1, "x.host.cpu-percent", cpuUnit, cpuPts);
    add(1, "x.host.memory-percent", "%", memPts);
    add(1, "x.host.disk-used", "B", usedPts);
    add(1, "x.host.disk-total", "B", totalPts);
    add(1, "x.host.disk-free", "B", freePts);

    if (opts.twoClimateEndpoints && id === 2) {
      // Host with two separate climate endpoints (case §8.9)
      const t1 = [];
      const h1 = [];
      const t2 = [];
      const h2 = [];
      for (let m = 1440; m >= 0; m -= 5) {
        const j = m / 5;
        const ts = T - m * 60_000;
        t1.push([ts, Number((23.4 + TEMP_WAVE[j % 8]).toFixed(1))]);
        h1.push([ts, 52 + HUM_WAVE[j % 4]]);
        t2.push([ts, Number((25.1 + TEMP_WAVE[(j + 2) % 8]).toFixed(1))]);
        h2.push([ts, 58 + HUM_WAVE[(j + 1) % 4]]);
      }
      add(2, "0x0402/0x0000", "°C", t1);
      add(2, "0x0405/0x0000", "%", h1);
      add(3, "0x0402/0x0000", "°C", t2);
      add(3, "0x0405/0x0000", "%", h2);
    }
    return out;
  }

  // Device 7: Daikin remote
  const minM = opts.staleDaikin ? 120 : 0;
  const tempPts = [];
  const humPts = [];
  for (let m = 1440; m >= minM; m -= 5) {
    const j = m / 5;
    const ts = T - m * 60_000;
    tempPts.push([ts, Number((24.6 + TEMP_WAVE[j % 8]).toFixed(1))]);
    humPts.push([ts, 56 + HUM_WAVE[j % 4]]);
  }
  add(1, "0x0402/0x0000", "°C", tempPts);
  add(1, "0x0405/0x0000", "%", humPts);
  return out;
}

function createWorld(overlay = "base", role = "admin") {
  const opts = {
    offlineNas: overlay === "offline-nas",
    offlineMini: overlay === "combined-devices",
    nodataNas: overlay === "nodata-nas",
    staleDaikin: overlay === "stale-daikin",
    readonly: overlay === "readonly" || role === "reader",
    readerHidden: overlay === "reader-hidden",
    catalogFail: overlay === "catalog-fail",
    emptyCatalog: overlay === "empty-catalog",
    sameName: overlay === "same-name",
    twoClimateEndpoints: overlay === "two-climate-endpoints",
    mixedUnits: overlay === "mixed-units",
    combinedDevices: overlay === "combined-devices",
  };

  let revision = 12;
  let nextSiteId = 2;
  let nextRoomId = 5;
  let nextAuditSeq = 14;
  let placementClock = T;

  const sites = opts.emptyCatalog ? [] : [{ id: 1, name: "Home" }];
  const rooms = opts.emptyCatalog
    ? []
    : [
        { id: 1, site_id: 1, name: "Study" },
        { id: 2, site_id: 1, name: "Studio" },
        { id: 3, site_id: 1, name: "Living room" },
        { id: 4, site_id: 1, name: "Bedroom" },
      ];

  // Placed intervals per device (ascending from)
  const intervals = new Map();
  for (let id = 1; id <= 7; id++) intervals.set(id, []);
  if (!opts.emptyCatalog) {
    intervals.set(1, [{ site_id: 1, room_id: 1, from: SGT(26, 11, 30), to: null, from_revision: 6, to_revision: null, since_at_least: false }]);
    intervals.set(2, [{ site_id: 1, room_id: 2, from: SGT(26, 11, 31), to: null, from_revision: 7, to_revision: null, since_at_least: false }]);
    intervals.set(3, []);
    intervals.set(4, [
      { site_id: 1, room_id: 1, from: SGT(26, 11, 33), to: SGT(26, 18, 0), from_revision: 8, to_revision: 11, since_at_least: false },
      { site_id: 1, room_id: 2, from: SGT(26, 18, 0), to: null, from_revision: 11, to_revision: null, since_at_least: false },
    ]);
    intervals.set(5, [{ site_id: 1, room_id: 2, from: SGT(26, 11, 34), to: null, from_revision: 9, to_revision: null, since_at_least: false }]);
    intervals.set(6, [{ site_id: 1, room_id: 1, from: SGT(26, 11, 35), to: null, from_revision: 10, to_revision: null, since_at_least: false }]);
    intervals.set(7, [{ site_id: 1, room_id: 3, from: SGT(27, 20, 14), to: null, from_revision: 12, to_revision: null, since_at_least: false }]);
  }

  const siteSnap = (s) => (s ? { id: s.id, name: s.name } : null);
  const roomSnap = (r) => (r ? { id: r.id, name: r.name } : null);
  const findSite = (id) => sites.find((s) => s.id === id) || null;
  const findRoom = (id) => rooms.find((r) => r.id === id) || null;

  const auditEvents = opts.emptyCatalog
    ? []
    : [
        { seq: 13, at: SGT(27, 20, 14), principal: "owner", outcome: "changed", op: "place", revision: 12, target: { kind: "device", id: 7 }, before: { site: null, room: null }, after: { site: { id: 1, name: "Home" }, room: { id: 3, name: "Living room" } }, reason: null },
        { seq: 12, at: SGT(27, 19, 52), principal: "view", outcome: "denied", op: "change_locations", revision: null, target: null, before: null, after: null, reason: "forbidden" },
        { seq: 11, at: SGT(26, 18, 0), principal: "owner", outcome: "changed", op: "place", revision: 11, target: { kind: "device", id: 4 }, before: { site: { id: 1, name: "Home" }, room: { id: 1, name: "Study" } }, after: { site: { id: 1, name: "Home" }, room: { id: 2, name: "Studio" } }, reason: null },
        { seq: 10, at: SGT(26, 11, 35), principal: "owner", outcome: "changed", op: "place", revision: 10, target: { kind: "device", id: 6 }, before: { site: null, room: null }, after: { site: { id: 1, name: "Home" }, room: { id: 1, name: "Study" } }, reason: null },
        { seq: 9, at: SGT(26, 11, 34), principal: "owner", outcome: "changed", op: "place", revision: 9, target: { kind: "device", id: 5 }, before: { site: null, room: null }, after: { site: { id: 1, name: "Home" }, room: { id: 2, name: "Studio" } }, reason: null },
        { seq: 8, at: SGT(26, 11, 33), principal: "owner", outcome: "changed", op: "place", revision: 8, target: { kind: "device", id: 4 }, before: { site: null, room: null }, after: { site: { id: 1, name: "Home" }, room: { id: 1, name: "Study" } }, reason: null },
        { seq: 7, at: SGT(26, 11, 31), principal: "owner", outcome: "changed", op: "place", revision: 7, target: { kind: "device", id: 2 }, before: { site: null, room: null }, after: { site: { id: 1, name: "Home" }, room: { id: 2, name: "Studio" } }, reason: null },
        { seq: 6, at: SGT(26, 11, 30), principal: "owner", outcome: "changed", op: "place", revision: 6, target: { kind: "device", id: 1 }, before: { site: null, room: null }, after: { site: { id: 1, name: "Home" }, room: { id: 1, name: "Study" } }, reason: null },
        { seq: 5, at: SGT(26, 11, 9), principal: "owner", outcome: "changed", op: "create_room", revision: 5, target: { kind: "room", id: 4 }, before: null, after: { site: { id: 1, name: "Home" }, room: { id: 4, name: "Bedroom" } }, reason: null },
        { seq: 4, at: SGT(26, 11, 8), principal: "owner", outcome: "changed", op: "create_room", revision: 4, target: { kind: "room", id: 3 }, before: null, after: { site: { id: 1, name: "Home" }, room: { id: 3, name: "Living room" } }, reason: null },
        { seq: 3, at: SGT(26, 11, 7), principal: "owner", outcome: "changed", op: "create_room", revision: 3, target: { kind: "room", id: 2 }, before: null, after: { site: { id: 1, name: "Home" }, room: { id: 2, name: "Studio" } }, reason: null },
        { seq: 2, at: SGT(26, 11, 6), principal: "owner", outcome: "changed", op: "create_room", revision: 2, target: { kind: "room", id: 1 }, before: null, after: { site: { id: 1, name: "Home" }, room: { id: 1, name: "Study" } }, reason: null },
        { seq: 1, at: SGT(26, 11, 5), principal: "owner", outcome: "changed", op: "create_site", revision: 1, target: { kind: "site", id: 1 }, before: null, after: { site: { id: 1, name: "Home" }, room: null }, reason: null },
      ];

  const samplesByDevice = new Map();
  for (let id = 1; id <= 7; id++) samplesByDevice.set(id, buildSamplesForDevice(id, opts));

  function buildDevices() {
    const list = [];
    for (let id = 1; id <= 7; id++) {
      const sMap = samplesByDevice.get(id);
      const hostBase = HOST_BASES[id];
      if (hostBase) {
        const offline = (opts.offlineNas && id === 5) || (opts.offlineMini && id === 1);
        const noData = opts.nodataNas && id === 5;
        const latestAt = noData ? null : offline ? T - 150 * 60_000 : T;
        const lastOf = (ep, cap) => {
          const entry = sMap.get(`${ep}:${cap}`);
          if (!entry || entry.points.length === 0) return null;
          return entry.points[entry.points.length - 1][1];
        };
        const cpuUnit = opts.mixedUnits && id === 4 ? "load" : "%";
        const endpoints = [
          {
            number: 1,
            device_type: null,
            label: "Host",
            capabilities: [
              makeCap("x.host.cpu-percent", "float", cpuUnit, "CPU", noData ? null : lastOf(1, "x.host.cpu-percent"), latestAt),
              makeCap("x.host.memory-percent", "float", "%", "Memory", noData ? null : lastOf(1, "x.host.memory-percent"), latestAt),
              makeCap("x.host.disk-used", "int", "B", "Disk used", noData ? null : lastOf(1, "x.host.disk-used"), latestAt),
              makeCap("x.host.disk-total", "int", "B", "Disk total", noData ? null : lastOf(1, "x.host.disk-total"), latestAt),
              makeCap("x.host.disk-free", "int", "B", "Disk free", noData ? null : lastOf(1, "x.host.disk-free"), latestAt),
            ],
          },
        ];
        if (opts.twoClimateEndpoints && id === 2) {
          endpoints.push(
            {
              number: 2,
              device_type: 0x0302,
              label: "Desk probe",
              capabilities: [
                makeCap("0x0402/0x0000", "float", "°C", "Temperature", lastOf(2, "0x0402/0x0000"), T),
                makeCap("0x0405/0x0000", "float", "%", "Humidity", lastOf(2, "0x0405/0x0000"), T),
              ],
            },
            {
              number: 3,
              device_type: 0x0302,
              label: "Rack probe",
              capabilities: [
                makeCap("0x0402/0x0000", "float", "°C", "Temperature", lastOf(3, "0x0402/0x0000"), T),
                makeCap("0x0405/0x0000", "float", "%", "Humidity", lastOf(3, "0x0405/0x0000"), T),
              ],
            },
          );
        }
        list.push({
          id,
          name: hostBase.name,
          model: null,
          vendor: null,
          plugin: "host",
          lifecycle: "ready",
          availability: offline ? "unavailable" : "available",
          endpoints,
        });
      } else {
        const latestAt = opts.staleDaikin ? T - 120 * 60_000 : T;
        const tPts = sMap.get("1:0x0402/0x0000").points;
        const hPts = sMap.get("1:0x0405/0x0000").points;
        list.push({
          id,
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
                makeCap("0x0402/0x0000", "float", "°C", "Temperature", tPts[tPts.length - 1][1], latestAt),
                makeCap("0x0405/0x0000", "float", "%", "Humidity", hPts[hPts.length - 1][1], latestAt),
              ],
            },
          ],
        });
      }
    }
    return list;
  }

  function currentPlacement(id) {
    const list = intervals.get(id) || [];
    const open = list.find((s) => s.to === null);
    return { device_id: id, site_id: open ? open.site_id : null, room_id: open ? open.room_id : null };
  }

  function effectiveInstantFor(deviceIds) {
    let inst = placementClock;
    for (const id of deviceIds) {
      for (const iv of intervals.get(id) || []) {
        inst = Math.max(inst, iv.from + 1);
        if (iv.to !== null) inst = Math.max(inst, iv.to + 1);
      }
    }
    return inst;
  }

  function applyPlaceMany(expectedRev, entries, atOverride = null) {
    if (expectedRev !== revision) {
      return { status: 409, json: { code: "stale_revision", error: "locations changed; refresh and try again" } };
    }
    if (!Array.isArray(entries) || entries.length === 0 || entries.length > 64) {
      return { status: 400, json: { code: "bad_request", error: "placements must have 1 to 64 entries" } };
    }
    const sorted = [...entries].sort((a, b) => a.device_id - b.device_id);
    const moved = [];
    const unchanged = [];
    const toApply = [];

    for (const req of sorted) {
      if (req.site_id !== null && !findSite(req.site_id)) {
        return { status: 404, json: { code: "not_found", error: "site not found" } };
      }
      if (req.room_id !== null) {
        const room = findRoom(req.room_id);
        if (!room || room.site_id !== req.site_id) {
          return { status: 400, json: { code: "room_not_in_site", error: "room does not belong to site" } };
        }
      }
      const cur = currentPlacement(req.device_id);
      if (cur.site_id === req.site_id && cur.room_id === req.room_id) {
        unchanged.push(req.device_id);
      } else {
        toApply.push({ req, from: { site_id: cur.site_id, room_id: cur.room_id } });
      }
    }

    if (toApply.length === 0) {
      return {
        status: 200,
        json: { revision, changed: false, id: sorted[0].device_id, moved: [], unchanged },
      };
    }

    const inst = atOverride !== null ? atOverride : effectiveInstantFor(toApply.map((x) => x.req.device_id));
    for (const { req, from } of toApply) {
      revision++;
      const list = intervals.get(req.device_id) || [];
      const open = list.find((s) => s.to === null);
      if (open) {
        open.to = inst;
        open.to_revision = revision;
        if (open.to <= open.from) list.pop();
      }
      if (req.site_id !== null) {
        list.push({
          site_id: req.site_id,
          room_id: req.room_id,
          from: inst,
          to: null,
          from_revision: revision,
          to_revision: null,
          since_at_least: false,
        });
      }
      intervals.set(req.device_id, list);
      moved.push({ device_id: req.device_id, from });
      auditEvents.unshift({
        seq: nextAuditSeq++,
        at: inst,
        principal: "owner",
        outcome: "changed",
        op: "place",
        revision,
        target: { kind: "device", id: req.device_id },
        before: { site: siteSnap(findSite(from.site_id)), room: roomSnap(findRoom(from.room_id)) },
        after: { site: siteSnap(findSite(req.site_id)), room: roomSnap(findRoom(req.room_id)) },
        reason: null,
      });
    }

    return {
      status: 200,
      json: { revision, changed: true, id: moved[0].device_id, moved, unchanged },
    };
  }

  // Apply overlay setup mutations
  if (opts.readerHidden) {
    // At 27 Dec 21:00 local move 1 and 6 from Study to Studio in one batch (revisions 13 and 14).
    applyPlaceMany(
      12,
      [
        { device_id: 1, site_id: 1, room_id: 2 },
        { device_id: 6, site_id: 1, room_id: 2 },
      ],
      SGT(27, 21, 0),
    );
  }
  if (opts.sameName) {
    // Add site 2 "Office" with room 5 "Studio"; move MacBook Pro there; rename room 5 to "Music".
    const office = { id: nextSiteId++, name: "Office" };
    sites.push(office);
    revision++;
    auditEvents.unshift({
      seq: nextAuditSeq++, at: SGT(27, 21, 10), principal: "owner", outcome: "changed",
      op: "create_site", revision, target: { kind: "site", id: office.id },
      before: null, after: { site: { ...office }, room: null }, reason: null,
    });
    const studio2 = { id: nextRoomId++, site_id: office.id, name: "Studio" };
    rooms.push(studio2);
    revision++;
    auditEvents.unshift({
      seq: nextAuditSeq++, at: SGT(27, 21, 11), principal: "owner", outcome: "changed",
      op: "create_room", revision, target: { kind: "room", id: studio2.id },
      before: null, after: { site: { ...office }, room: { id: studio2.id, name: studio2.name } }, reason: null,
    });
    applyPlaceMany(revision, [{ device_id: 3, site_id: office.id, room_id: studio2.id }], SGT(27, 21, 12));
    const oldName = studio2.name;
    studio2.name = "Music";
    revision++;
    auditEvents.unshift({
      seq: nextAuditSeq++, at: SGT(27, 21, 15), principal: "owner", outcome: "changed",
      op: "rename_room", revision, target: { kind: "room", id: studio2.id },
      before: { site: { ...office }, room: { id: studio2.id, name: oldName } },
      after: { site: { ...office }, room: { id: studio2.id, name: "Music" } },
      reason: null,
    });
  }
  if (opts.combinedDevices) {
    // move-nas + offline on tony-minipc
    applyPlaceMany(12, [{ device_id: 5, site_id: 1, room_id: 1 }], T);
  }

  function getCatalog(reqRole = role) {
    const isReader = opts.readonly || reqRole === "reader";
    const placements = [1, 2, 3, 4, 5, 6, 7].map(currentPlacement);
    if (!isReader) {
      return { can_manage: true, revision, sites: sites.map((s) => ({ ...s })), rooms: rooms.map((r) => ({ ...r })), placements };
    }
    const visibleSiteIds = new Set(placements.map((p) => p.site_id).filter((x) => x !== null));
    const visibleRoomIds = new Set(placements.map((p) => p.room_id).filter((x) => x !== null));
    return {
      can_manage: false,
      sites: sites.filter((s) => visibleSiteIds.has(s.id)).map((s) => ({ ...s })),
      rooms: rooms.filter((r) => visibleRoomIds.has(r.id)).map((r) => ({ ...r })),
      placements,
    };
  }

  function isVisiblePlaceForRole(siteId, roomId, reqRole = role) {
    const isReader = opts.readonly || reqRole === "reader";
    if (!isReader) return true;
    const cat = getCatalog(reqRole);
    if (siteId === null) return true;
    if (!cat.sites.some((s) => s.id === siteId)) return false;
    if (roomId !== null && !cat.rooms.some((r) => r.id === roomId)) return false;
    return true;
  }

  // Build full gapless device timeline over [winFrom, winTo) respecting known_since and reader projection.
  function deviceTimeline(deviceId, winFrom, winTo, reqRole = role) {
    const isReader = opts.readonly || reqRole === "reader";
    const start = Math.max(CREATED_AT, winFrom);
    const end = winTo;
    if (start >= end) return [];
    const spans = [];
    let cursor = start;
    if (cursor < KNOWN_SINCE) {
      const unkEnd = Math.min(KNOWN_SINCE, end);
      spans.push({
        device_id: deviceId,
        retired: false,
        kind: "unknown",
        site_id: null,
        room_id: null,
        from: cursor,
        to: unkEnd,
        since_at_least: false,
      });
      cursor = unkEnd;
    }
    if (cursor >= end) return spans;

    const placed = (intervals.get(deviceId) || []).slice().sort((a, b) => a.from - b.from);
    for (const iv of placed) {
      const ivFrom = iv.from;
      const ivTo = iv.to === null ? Infinity : iv.to;
      if (ivTo <= cursor) continue;
      if (ivFrom >= end) break;
      if (ivFrom > cursor) {
        spans.push({
          device_id: deviceId,
          retired: false,
          kind: "unassigned",
          site_id: null,
          room_id: null,
          from: cursor,
          to: Math.min(ivFrom, end),
          since_at_least: false,
        });
      }
      const cFrom = Math.max(cursor, ivFrom);
      const cTo = iv.to === null ? null : Math.min(iv.to, end);
      const visible = isVisiblePlaceForRole(iv.site_id, iv.room_id, reqRole);
      if (visible) {
        const entry = {
          device_id: deviceId,
          retired: false,
          kind: "placed",
          site_id: iv.site_id,
          room_id: iv.room_id,
          from: cFrom,
          to: cTo,
          since_at_least: iv.since_at_least,
        };
        if (!isReader) {
          entry.from_revision = iv.from_revision;
          entry.to_revision = iv.to_revision;
        }
        spans.push(entry);
      } else {
        spans.push({
          device_id: deviceId,
          retired: false,
          kind: "unknown",
          site_id: null,
          room_id: null,
          from: cFrom,
          to: cTo ?? end,
          since_at_least: false,
        });
      }
      cursor = cTo === null ? end : cTo;
    }
    if (cursor < end) {
      // Open unassigned tail
      spans.push({
        device_id: deviceId,
        retired: false,
        kind: "unassigned",
        site_id: null,
        room_id: null,
        from: cursor,
        to: null,
        since_at_least: false,
      });
    }
    return spans;
  }

  function parsePlaceSelector(placeStr, reqRole = role) {
    if (placeStr === "unassigned") return { kind: "unassigned", siteId: null, roomId: null };
    const parts = placeStr.split("/");
    const siteId = Number(parts[0]);
    const cat = getCatalog(reqRole);
    const site = cat.sites.find((s) => s.id === siteId);
    if (!site) return null;
    if (parts.length === 1) return { kind: "site", siteId, roomId: null };
    if (parts[1] === "direct") return { kind: "direct", siteId, roomId: null };
    const roomId = Number(parts[1]);
    const room = cat.rooms.find((r) => r.id === roomId && r.site_id === siteId);
    if (!room) return null;
    return { kind: "room", siteId, roomId };
  }

  function spanMatchesPlace(span, sel) {
    if (sel.kind === "unassigned") return span.kind === "unassigned";
    if (span.kind !== "placed") return false;
    if (sel.kind === "site") return span.site_id === sel.siteId;
    if (sel.kind === "direct") return span.site_id === sel.siteId && span.room_id === null;
    return span.site_id === sel.siteId && span.room_id === sel.roomId;
  }

  function mergedVisitsForPlace(deviceId, sel, winFrom, winTo, reqRole = role) {
    const tl = deviceTimeline(deviceId, winFrom, winTo, reqRole);
    const visits = [];
    const unknown = [];
    for (const sp of tl) {
      if (sp.kind === "unknown") {
        unknown.push({ from: sp.from, to: sp.to ?? winTo });
      } else if (spanMatchesPlace(sp, sel)) {
        const last = visits[visits.length - 1];
        if (last && last.to !== null && last.to === sp.from) {
          last.to = sp.to;
        } else {
          visits.push({ from: sp.from, to: sp.to });
        }
      }
    }
    return { visits, unknown };
  }

  function handlePlacements(query, reqRole = role) {
    const isReader = opts.readonly || reqRole === "reader";
    const from = query.from !== undefined ? Number(query.from) : KNOWN_SINCE;
    const to = query.to !== undefined ? Number(query.to) : T;
    if (query.device_id !== undefined) {
      const id = Number(query.device_id);
      const spans = deviceTimeline(id, from, to, reqRole);
      return {
        status: 200,
        json: { known_since: KNOWN_SINCE, from, to, spans, place: null, truncated: false },
      };
    }
    const sel = parsePlaceSelector(query.place, reqRole);
    if (!sel) return { status: 404, json: { code: "not_found", error: "place not found" } };
    const spans = [];
    let everOccupied = false;
    for (let id = 1; id <= 7; id++) {
      const allDevSpans = deviceTimeline(id, KNOWN_SINCE, T + 1000, reqRole);
      if (allDevSpans.some((sp) => spanMatchesPlace(sp, sel))) everOccupied = true;
      const tl = deviceTimeline(id, from, to, reqRole);
      // Merge consecutive spans in different rooms of the same site
      const devMatching = [];
      for (const sp of tl) {
        if (!spanMatchesPlace(sp, sel)) continue;
        const last = devMatching[devMatching.length - 1];
        if (sel.kind === "site" && last && last.to === sp.from) {
          last.to = sp.to;
          last.room_id = sp.room_id;
          if (!isReader) last.to_revision = sp.to_revision;
        } else {
          devMatching.push({ ...sp });
        }
      }
      spans.push(...devMatching);
    }
    return {
      status: 200,
      json: {
        known_since: KNOWN_SINCE,
        from,
        to,
        spans,
        place: !isReader ? { ever_occupied: everOccupied } : null,
        truncated: false,
      },
    };
  }

  function pairRatioPoints(deviceId, numCap, denCap) {
    const sMap = samplesByDevice.get(deviceId);
    const numSeries = [...sMap.values()].filter((s) => s.capability === numCap);
    const denSeries = [...sMap.values()].filter((s) => s.capability === denCap);
    const out = [];
    for (const ns of numSeries) {
      const ds = denSeries.find((d) => d.endpoint === ns.endpoint && d.unit === ns.unit);
      if (!ds) continue;
      const denByTs = new Map(ds.points);
      const pts = [];
      for (const [ts, nVal] of ns.points) {
        const dVal = denByTs.get(ts);
        if (dVal !== undefined && dVal > 0) pts.push([ts, nVal / dVal]);
      }
      out.push({ endpoint: ns.endpoint, capability: `${numCap}:${denCap}`, unit: null, points: pts });
    }
    return out;
  }

  function handleTelemetry(query, reqRole = role) {
    const sel = parsePlaceSelector(query.place, reqRole);
    if (!sel) return { status: 404, json: { code: "not_found", error: "place not found" } };
    const caps = query.capabilities ? String(query.capabilities).split(",").filter(Boolean) : [];
    const ratios = query.ratios ? String(query.ratios).split(",").filter(Boolean) : [];

    // Point mode
    if (query.at !== undefined) {
      const instants = String(query.at).split(",").map(Number);
      for (let i = 1; i < instants.length; i++) {
        if (instants[i] <= instants[i - 1]) {
          return { status: 400, json: { code: "bad_request", error: "at must be strictly ascending" } };
        }
      }
      const maxAgeMs = query.max_age_ms !== undefined ? Number(query.max_age_ms) : 900_000;
      const minAt = Math.min(...instants);
      const maxAt = Math.max(...instants);

      // Determine eligible devices per Contract §4.2: currently in place, OR had a visit covering any
      // requested instant, OR had an unknown interval covering an instant alongside a visit in [minAt, maxAt].
      const eligible = [];
      for (let id = 1; id <= 7; id++) {
        const cur = currentPlacement(id);
        const curSpan = cur.site_id === null
          ? { kind: "unassigned", site_id: null, room_id: null }
          : { kind: "placed", site_id: cur.site_id, room_id: cur.room_id };
        const isCurrent = spanMatchesPlace(curSpan, sel);
        const { visits, unknown } = mergedVisitsForPlace(id, sel, Math.min(minAt, KNOWN_SINCE), maxAt + 1, reqRole);
        const anyAtInside = instants.some((at) => visits.some((v) => at >= v.from && (v.to === null || at < v.to)));
        const anyAtUnknown = instants.some((at) => unknown.some((u) => at >= u.from && at < u.to));
        const anyVisitInQueryRange = visits.some((v) => v.from <= maxAt && (v.to === null || v.to > minAt));
        if (isCurrent || anyAtInside || (anyAtUnknown && anyVisitInQueryRange)) {
          eligible.push({ id, visits, unknown });
        }
      }

      const moments = instants.map((at) => ({
        at,
        devices: eligible.map(({ id, visits, unknown }) => {
          const visit = visits.find((v) => at >= v.from && (v.to === null || at < v.to)) || null;
          const isUnknown = !visit && unknown.some((u) => at >= u.from && at < u.to);
          const inside = visit ? true : isUnknown ? null : false;
          const readings = [];
          const sMap = samplesByDevice.get(id);

          for (const cap of caps) {
            if (inside === false) {
              readings.push({ kind: "capability", endpoint: null, capability: cap, unit: null, value: null, sample_at: null, age_ms: null, fresh: false, reason: "outside" });
              continue;
            }
            if (inside === null) {
              readings.push({ kind: "capability", endpoint: null, capability: cap, unit: null, value: null, sample_at: null, age_ms: null, fresh: false, reason: "unknown" });
              continue;
            }
            const matching = [...sMap.values()].filter((s) => s.capability === cap);
            if (matching.length === 0) {
              readings.push({ kind: "capability", endpoint: null, capability: cap, unit: null, value: null, sample_at: null, age_ms: null, fresh: false, reason: "unsupported" });
              continue;
            }
            for (const s of matching) {
              let best = null;
              for (const [ts, val] of s.points) {
                if (ts >= visit.from && ts <= at) best = [ts, val];
              }
              if (!best) {
                readings.push({ kind: "capability", endpoint: s.endpoint, capability: cap, unit: s.unit, value: null, sample_at: null, age_ms: null, fresh: false, reason: "missing" });
              } else {
                const ageMs = at - best[0];
                readings.push({
                  kind: "capability",
                  endpoint: s.endpoint,
                  capability: cap,
                  unit: s.unit,
                  value: best[1],
                  sample_at: best[0],
                  age_ms: ageMs,
                  fresh: ageMs <= maxAgeMs,
                  reason: "ok",
                });
              }
            }
          }

          for (const ratio of ratios) {
            const [numCap, denCap] = ratio.split(":");
            if (inside === false) {
              readings.push({ kind: "ratio", endpoint: null, capability: ratio, unit: null, value: null, sample_at: null, age_ms: null, fresh: false, reason: "outside" });
              continue;
            }
            if (inside === null) {
              readings.push({ kind: "ratio", endpoint: null, capability: ratio, unit: null, value: null, sample_at: null, age_ms: null, fresh: false, reason: "unknown" });
              continue;
            }
            const paired = pairRatioPoints(id, numCap, denCap);
            if (paired.length === 0) {
              readings.push({ kind: "ratio", endpoint: null, capability: ratio, unit: null, value: null, sample_at: null, age_ms: null, fresh: false, reason: "unsupported" });
              continue;
            }
            for (const s of paired) {
              let best = null;
              for (const [ts, val] of s.points) {
                if (ts >= visit.from && ts <= at) best = [ts, val];
              }
              if (!best) {
                readings.push({ kind: "ratio", endpoint: s.endpoint, capability: ratio, unit: null, value: null, sample_at: null, age_ms: null, fresh: false, reason: "missing" });
              } else {
                const ageMs = at - best[0];
                readings.push({
                  kind: "ratio",
                  endpoint: s.endpoint,
                  capability: ratio,
                  unit: null,
                  value: best[1],
                  sample_at: best[0],
                  age_ms: ageMs,
                  fresh: ageMs <= maxAgeMs,
                  reason: "ok",
                });
              }
            }
          }

          return {
            device: id,
            retired: false,
            inside,
            visit: visit ? { from: visit.from, to: visit.to } : null,
            readings,
          };
        }),
      }));

      return {
        status: 200,
        json: {
          mode: "points",
          place: query.place,
          max_age_ms: maxAgeMs,
          moments,
          next_after_device: null,
        },
      };
    }

    // Bucket mode
    const from = Number(query.from);
    const to = Number(query.to);
    const buckets = Number(query.buckets);
    const bucketMs = (to - from) / buckets;

    const devicesOut = [];
    for (let id = 1; id <= 7; id++) {
      const cur = currentPlacement(id);
      const curSpan = cur.site_id === null
        ? { kind: "unassigned", site_id: null, room_id: null }
        : { kind: "placed", site_id: cur.site_id, room_id: cur.room_id };
      const current = spanMatchesPlace(curSpan, sel);
      const { visits, unknown } = mergedVisitsForPlace(id, sel, from, to, reqRole);
      if (!current && visits.length === 0) continue;

      const sMap = samplesByDevice.get(id);
      const seriesOut = [];

      const aggregateSeries = (kind, endpoint, capability, unit, rawPoints) => {
        const bucketMap = new Map();
        let totalSamples = 0;
        let lastAt = null;
        for (const [ts, val] of rawPoints) {
          if (ts < from || ts >= to) continue;
          const inVisit = visits.some((v) => ts >= v.from && (v.to === null || ts < v.to));
          if (!inVisit) continue;
          const idx = Math.floor((ts - from) / bucketMs);
          if (idx < 0 || idx >= buckets) continue;
          totalSamples++;
          if (lastAt === null || ts > lastAt) lastAt = ts;
          let b = bucketMap.get(idx);
          if (!b) {
            b = { sum: 0, min: val, max: val, n: 0, peakAt: ts };
            bucketMap.set(idx, b);
          }
          b.sum += val;
          if (val < b.min) b.min = val;
          if (val > b.max || (val === b.max && ts >= b.peakAt)) {
            b.max = val;
            b.peakAt = ts;
          }
          b.n++;
        }
        if (totalSamples === 0) return;
        const sortedIdx = [...bucketMap.keys()].sort((a, b) => a - b);
        const points = [];
        const peakAt = [];
        for (const idx of sortedIdx) {
          const b = bucketMap.get(idx);
          points.push([idx, Number((b.sum / b.n).toFixed(4)), b.min, b.max, b.n]);
          peakAt.push(b.peakAt);
        }
        seriesOut.push({ kind, endpoint, capability, unit, samples: totalSamples, last_at: lastAt, points, peak_at: peakAt });
      };

      for (const cap of caps) {
        const matching = [...sMap.values()].filter((s) => s.capability === cap);
        for (const s of matching) {
          aggregateSeries("capability", s.endpoint, cap, s.unit, s.points);
        }
      }
      for (const ratio of ratios) {
        const [numCap, denCap] = ratio.split(":");
        for (const s of pairRatioPoints(id, numCap, denCap)) {
          aggregateSeries("ratio", s.endpoint, ratio, null, s.points);
        }
      }

      devicesOut.push({
        device: id,
        current,
        retired: false,
        visits,
        unknown,
        series: seriesOut,
      });
    }

    return {
      status: 200,
      json: {
        mode: "buckets",
        format: "compact-v1",
        place: query.place,
        from,
        to,
        bucket_ms: bucketMs,
        devices: devicesOut,
        next_after_device: null,
      },
    };
  }

  function handleMeasurements(deviceId, query) {
    const from = query.from !== undefined ? Number(query.from) : T - 24 * 3_600_000;
    const to = query.to !== undefined ? Number(query.to) : T;
    const sMap = samplesByDevice.get(deviceId);
    if (!sMap) return { status: 404, json: { code: "not_found", error: "device not found" } };
    const devices = buildDevices();
    const dev = devices.find((d) => d.id === deviceId);
    const measurements = [];
    for (const ep of dev.endpoints) {
      for (const cap of ep.capabilities) {
        const entry = sMap.get(`${ep.number}:${cap.id}`);
        const pts = entry ? entry.points : [];
        const inWin = pts.filter(([ts]) => ts >= from && ts < to);
        measurements.push({
          endpoint: ep.number,
          capability: cap.id,
          label: cap.label,
          unit: cap.unit,
          type: cap.type,
          fidelity: cap.fidelity,
          reported_at: cap.reported_at,
          first_at: pts.length ? pts[0][0] : null,
          last_at: pts.length ? pts[pts.length - 1][0] : null,
          samples: inWin.length,
        });
      }
    }
    return { status: 200, json: { device: deviceId, from, to, measurements } };
  }

  function handleAudit(query, reqRole = role) {
    const isReader = opts.readonly || reqRole === "reader";
    if (isReader) return { status: 403, json: { code: "forbidden", error: "owner access required" } };
    const limit = query.limit !== undefined ? Number(query.limit) : 50;
    const hasNewKey = query.place !== undefined || query.before !== undefined || query.after !== undefined;
    let filtered = auditEvents.slice();

    if (query.place !== undefined) {
      const sel = parsePlaceSelector(query.place, "admin");
      if (!sel) return { status: 404, json: { code: "not_found", error: "place not found" } };
      const snapMatches = (snap) => {
        if (!snap) return false;
        if (sel.kind === "unassigned") return snap.site === null;
        if (!snap.site) return false;
        if (sel.kind === "site") return snap.site.id === sel.siteId;
        if (sel.kind === "direct") return snap.site.id === sel.siteId && snap.room === null;
        return snap.site.id === sel.siteId && snap.room?.id === sel.roomId;
      };
      filtered = filtered.filter((ev) => {
        if (ev.outcome !== "changed") return false;
        // Per Contract §4.2, `<site>/direct` and `unassigned` match placement events ONLY (never site CRUD).
        if ((sel.kind === "direct" || sel.kind === "unassigned") && ev.target?.kind !== "device") return false;
        if (ev.target?.kind === "site" && sel.kind === "site" && ev.target.id === sel.siteId) return true;
        if (ev.target?.kind === "room" && sel.kind === "room" && ev.target.id === sel.roomId) return true;
        return snapMatches(ev.before) || snapMatches(ev.after);
      });
    }
    if (query.before !== undefined) {
      const before = Number(query.before);
      filtered = filtered.filter((ev) => ev.seq < before);
    }
    if (query.after !== undefined) {
      const after = Number(query.after);
      filtered = filtered.filter((ev) => ev.seq > after);
    }

    const page = filtered.slice(0, limit);
    const hasMore = filtered.length > limit;
    const body = { events: page };
    if (hasNewKey) {
      body.next_before = hasMore && page.length > 0 ? page[page.length - 1].seq : null;
    }
    return { status: 200, json: body };
  }

  function handleCatalogWrite(body, reqRole = role) {
    const isReader = opts.readonly || reqRole === "reader";
    if (isReader) return { status: 403, json: { code: "forbidden", error: "owner access required" } };
    if (body.op === "place_many") {
      return applyPlaceMany(body.revision, body.placements);
    }
    if (body.revision !== revision) {
      return { status: 409, json: { code: "stale_revision", error: "locations changed; refresh and try again" } };
    }
    const inst = placementClock;
    switch (body.op) {
      case "create_site": {
        if (sites.some((s) => s.name.toLowerCase() === body.name.toLowerCase())) {
          return { status: 409, json: { code: "duplicate_name", error: "duplicate" } };
        }
        const created = { id: nextSiteId++, name: body.name };
        sites.push(created);
        revision++;
        auditEvents.unshift({
          seq: nextAuditSeq++, at: inst, principal: "owner", outcome: "changed",
          op: "create_site", revision, target: { kind: "site", id: created.id },
          before: null, after: { site: { ...created }, room: null }, reason: null,
        });
        return { status: 201, json: { revision, changed: true, id: created.id } };
      }
      case "rename_site": {
        const site = findSite(body.site_id);
        if (!site) return { status: 404, json: { code: "not_found", error: "missing" } };
        const before = { site: { ...site }, room: null };
        site.name = body.name;
        revision++;
        auditEvents.unshift({
          seq: nextAuditSeq++, at: inst, principal: "owner", outcome: "changed",
          op: "rename_site", revision, target: { kind: "site", id: site.id },
          before, after: { site: { ...site }, room: null }, reason: null,
        });
        return { status: 200, json: { revision, changed: true, id: site.id } };
      }
      case "delete_site": {
        const site = findSite(body.site_id);
        if (!site) return { status: 404, json: { code: "not_found", error: "missing" } };
        const devCount = [1, 2, 3, 4, 5, 6, 7].filter((id) => currentPlacement(id).site_id === site.id).length;
        const roomCount = rooms.filter((r) => r.site_id === site.id).length;
        if (devCount > 0 || roomCount > 0) {
          return { status: 409, json: { code: "not_empty", error: "in use", device_count: devCount, room_count: roomCount } };
        }
        sites.splice(sites.indexOf(site), 1);
        revision++;
        auditEvents.unshift({
          seq: nextAuditSeq++, at: inst, principal: "owner", outcome: "changed",
          op: "delete_site", revision, target: { kind: "site", id: site.id },
          before: { site: { ...site }, room: null }, after: null, reason: null,
        });
        return { status: 200, json: { revision, changed: true, id: site.id } };
      }
      case "create_room": {
        const site = findSite(body.site_id);
        if (!site) return { status: 404, json: { code: "not_found", error: "missing" } };
        const created = { id: nextRoomId++, site_id: site.id, name: body.name };
        rooms.push(created);
        revision++;
        auditEvents.unshift({
          seq: nextAuditSeq++, at: inst, principal: "owner", outcome: "changed",
          op: "create_room", revision, target: { kind: "room", id: created.id },
          before: null, after: { site: { ...site }, room: { id: created.id, name: created.name } }, reason: null,
        });
        return { status: 201, json: { revision, changed: true, id: created.id } };
      }
      case "rename_room": {
        const room = findRoom(body.room_id);
        if (!room) return { status: 404, json: { code: "not_found", error: "missing" } };
        const site = findSite(room.site_id);
        const before = { site: { ...site }, room: { id: room.id, name: room.name } };
        room.name = body.name;
        revision++;
        auditEvents.unshift({
          seq: nextAuditSeq++, at: inst, principal: "owner", outcome: "changed",
          op: "rename_room", revision, target: { kind: "room", id: room.id },
          before, after: { site: { ...site }, room: { id: room.id, name: room.name } }, reason: null,
        });
        return { status: 200, json: { revision, changed: true, id: room.id } };
      }
      case "delete_room": {
        const room = findRoom(body.room_id);
        if (!room) return { status: 404, json: { code: "not_found", error: "missing" } };
        const devCount = [1, 2, 3, 4, 5, 6, 7].filter((id) => currentPlacement(id).room_id === room.id).length;
        if (devCount > 0) {
          return { status: 409, json: { code: "not_empty", error: "in use", device_count: devCount, room_count: 0 } };
        }
        const site = findSite(room.site_id);
        rooms.splice(rooms.indexOf(room), 1);
        revision++;
        auditEvents.unshift({
          seq: nextAuditSeq++, at: inst, principal: "owner", outcome: "changed",
          op: "delete_room", revision, target: { kind: "room", id: room.id },
          before: { site: { ...site }, room: { id: room.id, name: room.name } }, after: null, reason: null,
        });
        return { status: 200, json: { revision, changed: true, id: room.id } };
      }
      default:
        return { status: 400, json: { code: "bad_request", error: `unsupported op ${body.op}` } };
    }
  }

  function handleDeviceTelemetry(deviceId, query) {
    const from = Number(query.from);
    const to = Number(query.to);
    const buckets = Number(query.buckets);
    const bucketMs = (to - from) / buckets;
    const caps = String(query.capabilities || "").split(",").filter(Boolean);
    const sMap = samplesByDevice.get(deviceId);
    if (!sMap) return { status: 404, json: { code: "not_found", error: "device not found" } };
    const series = [];
    for (const cap of caps) {
      const matching = [...sMap.values()].filter((s) => s.capability === cap);
      for (const s of matching) {
        const bMap = new Map();
        for (const [ts, val] of s.points) {
          if (ts < from || ts >= to) continue;
          const idx = Math.floor((ts - from) / bucketMs);
          if (idx < 0 || idx >= buckets) continue;
          let b = bMap.get(idx);
          if (!b) {
            b = { sum: 0, min: val, max: val, n: 0 };
            bMap.set(idx, b);
          }
          b.sum += val;
          if (val < b.min) b.min = val;
          if (val > b.max) b.max = val;
          b.n++;
        }
        const pts = [...bMap.keys()]
          .sort((a, b) => a - b)
          .map((idx) => {
            const b = bMap.get(idx);
            return [idx, Number((b.sum / b.n).toFixed(4)), b.min, b.max, b.n];
          });
        series.push({ endpoint: s.endpoint, capability: cap, unit: s.unit, fidelity: "reported", points: pts });
      }
    }
    return { status: 200, json: { format: "compact-v1", device: deviceId, from, to, bucket_ms: bucketMs, series } };
  }

  return {
    T,
    KNOWN_SINCE,
    opts,
    getRevision: () => revision,
    setClock: (ms) => { placementClock = ms; },
    getDevices: () => ({ status: 200, json: { devices: buildDevices() } }),
    getLocations: (r = role) =>
      opts.catalogFail
        ? { status: 503, json: { code: "unavailable", error: "locations unavailable" } }
        : { status: 200, json: getCatalog(r) },
    handlePlacements,
    handleTelemetry,
    handleMeasurements,
    handleAudit,
    handleCatalogWrite,
    handleDeviceTelemetry,
  };
}

module.exports = { T, KNOWN_SINCE, SGT, createWorld };
