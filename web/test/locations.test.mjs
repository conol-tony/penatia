import { test } from "node:test";
import assert from "node:assert/strict";
import {
  canEditLocations,
  describeEvent,
  draftTargetMissing,
  formatLocationProblem,
  groupDevices,
  initialLocationState,
  locationIndex,
  normalizeLocationName,
  reduceLocationState,
  roomLabel,
} from "../src/locations.ts";

const home = { id: 1, name: "Home" };
const office = { id: 2, name: "Office" };
const room = { id: 1, name: "Lab", site_id: home.id };
const officeRoom = { id: 2, name: "Lab", site_id: office.id };
const catalog = {
  can_manage: true,
  revision: 1,
  sites: [home, office],
  rooms: [room, officeRoom],
  placements: [
    { device_id: 1, site_id: 1, room_id: 1 },
    { device_id: 2, site_id: 1, room_id: null },
    { device_id: 3, site_id: 2, room_id: 2 },
    { device_id: 4, site_id: null, room_id: null },
    { device_id: 5, site_id: 2, room_id: 1 },
  ],
};

test("overview uses stable IDs, preserves severity order, and separates pending and unassigned", () => {
  const index = locationIndex(catalog);
  assert.equal(index.get(1).label, "Home / Lab");
  assert.equal(index.get(2).label, "Home");
  assert.equal(index.get(3).label, "Office / Lab");
  assert.equal(index.get(4).label, "Unassigned");
  assert(!index.has(5));
  const devices = [3, 2, 4, 1, 5].map(id => ({ id }));
  assert.deepEqual(groupDevices(devices, index, false)[0].devices, devices);
  const groups = groupDevices(devices, index, true);
  assert.equal(groups.length, 5);
  assert.equal(groups.find(g => g.key === "room-1").devices[0].id, 1);
  assert.equal(groups.find(g => g.key === "site-1").devices[0].id, 2);
});

test("audit keeps historical names and renders moves, retired devices and denied reads", () => {
  const before = { site: home, room };
  const after = { site: null, room: null };
  const event = { op: "place", target: { kind: "device", id: 42 }, before, after };
  assert.equal(describeEvent(event, [{ id: 42, name: "Mac" }]), "Mac · Home / Lab → Unassigned");
  assert.equal(describeEvent({ ...event, reason: "retired" }, []), "Device #42 · Home / Lab → Unassigned (retired)");
  assert.equal(describeEvent({ op: "delete_room", before }, []), "Deleted room · Home / Lab");
  assert.equal(describeEvent({ op: "read_audit", outcome: "denied" }, []), "Audit access denied");
});

test("room labels and delete error messages distinguish rooms from sites and include counts", () => {
  assert.equal(roomLabel(room, [home, office]), "Home / Lab");
  assert.equal(roomLabel(officeRoom, [home, office]), "Office / Lab");
  assert.equal(normalizeLocationName("  Front   Hall  "), "Front Hall");

  assert.equal(
    formatLocationProblem({ status: 409, code: "not_empty", message: "in use", details: { device_count: 2, room_count: 1 } }, "delete_site"),
    "2 devices and 1 room are still here. Move the devices and remove any rooms here before deleting.",
  );
  assert.equal(
    formatLocationProblem({ status: 409, code: "not_empty", message: "in use", details: { device_count: 1, room_count: 0 } }, "delete_room"),
    "1 device is still here. Move the devices out of this room before deleting.",
  );
  assert.equal(
    formatLocationProblem({ status: 409, code: "not_empty", message: "in use" }, "delete_room"),
    "Move the devices out of this room before deleting.",
  );
  assert.match(formatLocationProblem({ status: 422, code: "invalid_name", message: "raw" }), /64 characters/);
  assert.match(formatLocationProblem({ status: 503, code: "unavailable", message: "storage down" }), /temporarily unavailable/);
});

test("state machine retains catalog and draft on transient errors, drops on 401/403/404, and locks edits until post-write revision lands", () => {
  let s = initialLocationState();
  s = reduceLocationState(s, { type: "poll_ok", catalog, epoch: s.fetchEpoch });
  assert.equal(canEditLocations(s), true);

  // Open a rename draft on revision 1.
  s = reduceLocationState(s, { type: "open", editor: { op: "rename_site", site: home } });
  assert.equal(s.draft?.snapshot.revision, 1);

  // Transient 503 poll keeps catalog and open draft intact (I8).
  s = reduceLocationState(s, { type: "poll_error", error: { status: 503, message: "busy" }, epoch: s.fetchEpoch });
  assert.equal(s.catalog?.revision, 1);
  assert.equal(s.draft?.snapshot.revision, 1);
  assert.equal(s.staleRefreshError?.status, 503);

  // Background poll advancing revision 1 -> 2 keeps draft snapshot at 1 (I3).
  const rev2 = { ...catalog, revision: 2 };
  s = reduceLocationState(s, { type: "poll_ok", catalog: rev2, epoch: s.fetchEpoch });
  assert.equal(s.catalog?.revision, 2);
  assert.equal(s.draft?.snapshot.revision, 1);
  assert.equal(s.staleRefreshError, undefined);

  // Target removal is flagged without discarding the draft.
  const withoutHome = { ...catalog, revision: 3, sites: [office], rooms: [officeRoom] };
  s = reduceLocationState(s, { type: "poll_ok", catalog: withoutHome, epoch: s.fetchEpoch });
  assert.equal(draftTargetMissing(s.draft, s.catalog), true);

  // Successful write returning revision 4 closes draft and blocks edits until rev >= 4 arrives (I9).
  s = reduceLocationState(s, { type: "submit_start" });
  const epochBeforeOk = s.fetchEpoch;
  s = reduceLocationState(s, { type: "submit_ok", revision: 4, changed: true });
  assert.equal(s.draft, undefined);
  assert.equal(s.refreshingAfterWrite, true);
  assert.equal(canEditLocations(s), false);
  assert.ok(s.fetchEpoch > epochBeforeOk);

  // Opening a new dialog while refreshing is refused.
  s = reduceLocationState(s, { type: "open", editor: { op: "create_site" } });
  assert.equal(s.draft, undefined);

  // Older in-flight GET (previous epoch) is ignored.
  s = reduceLocationState(s, { type: "poll_ok", catalog: { ...catalog, revision: 5 }, epoch: epochBeforeOk });
  assert.equal(s.refreshingAfterWrite, true);
  assert.equal(canEditLocations(s), false);

  // Stale-revision GET (current epoch, rev 3 < minRevision 4) keeps edits locked.
  s = reduceLocationState(s, { type: "poll_ok", catalog: withoutHome, epoch: s.fetchEpoch });
  assert.equal(s.refreshingAfterWrite, true);
  assert.equal(canEditLocations(s), false);

  // Failed post-write refresh keeps edits locked until retry succeeds.
  s = reduceLocationState(s, { type: "poll_error", error: { status: 503, message: "retry" }, epoch: s.fetchEpoch });
  assert.equal(s.refreshingAfterWrite, true);
  assert.equal(canEditLocations(s), false);

  // Fresh GET with revision 4 unlocks editing.
  s = reduceLocationState(s, { type: "poll_ok", catalog: { ...catalog, revision: 4 }, epoch: s.fetchEpoch });
  assert.equal(s.refreshingAfterWrite, false);
  assert.equal(canEditLocations(s), true);
});

test("state machine immediately invalidates admin catalog on write 403 or audit 403 and ignores stale in-flight GETs", () => {
  let s = initialLocationState();
  s = reduceLocationState(s, { type: "poll_ok", catalog, epoch: s.fetchEpoch });
  const oldEpoch = s.fetchEpoch;

  // Audit 403 immediately clears admin catalog and prevents stale GET resurrection.
  s = reduceLocationState(s, { type: "audit_forbidden" });
  assert.equal(s.catalog, undefined);
  assert.equal(s.revalidatingAccess, true);
  assert.equal(canEditLocations(s), false);
  assert.match(s.notice, /Administrator access/);

  // Older in-flight admin GET is ignored.
  s = reduceLocationState(s, { type: "poll_ok", catalog, epoch: oldEpoch });
  assert.equal(s.catalog, undefined);
  assert.equal(s.revalidatingAccess, true);

  // Revalidation GET returns reader projection (only Home).
  const readerCatalog = { can_manage: false, sites: [home], rooms: [], placements: [{ device_id: 2, site_id: 1, room_id: null }] };
  s = reduceLocationState(s, { type: "poll_ok", catalog: readerCatalog, epoch: s.fetchEpoch });
  assert.equal(s.revalidatingAccess, false);
  assert.equal(s.catalog?.can_manage, false);
  assert.deepEqual(s.catalog?.sites.map(site => site.name), ["Home"]);
  assert.equal(canEditLocations(s), false);

  // POST 403 also immediately drops admin catalog and handles final GET 403.
  s = reduceLocationState(s, { type: "poll_ok", catalog, epoch: s.fetchEpoch });
  s = reduceLocationState(s, { type: "open", editor: { op: "create_site" } });
  s = reduceLocationState(s, { type: "submit_start" });
  s = reduceLocationState(s, { type: "submit_error", error: { status: 403, code: "forbidden", message: "denied" } });
  assert.equal(s.catalog, undefined);
  assert.equal(s.draft, undefined);
  assert.equal(s.revalidatingAccess, true);
  assert.equal(canEditLocations(s), false);

  s = reduceLocationState(s, { type: "poll_error", error: { status: 403, message: "Forbidden" }, epoch: s.fetchEpoch });
  assert.equal(s.catalog, undefined);
  assert.equal(s.revalidatingAccess, false);
  assert.equal(s.blockedError?.status, 403);
});

test("state machine locks edits after 409 stale_revision and treats 404 disabled as service disabled", () => {
  let s = initialLocationState();
  s = reduceLocationState(s, { type: "poll_ok", catalog: { ...catalog, revision: 5 }, epoch: s.fetchEpoch });
  s = reduceLocationState(s, { type: "open", editor: { op: "delete_site", site: home } });
  s = reduceLocationState(s, { type: "submit_start" });
  s = reduceLocationState(s, { type: "submit_error", error: { status: 409, code: "stale_revision", message: "stale" } });
  assert.equal(s.draft, undefined);
  assert.equal(s.refreshingAfterWrite, true);
  assert.equal(s.minRevision, 6);
  assert.equal(canEditLocations(s), false);
  assert.match(s.notice, /Locations changed/);

  // Same revision 5 does not unlock edits.
  s = reduceLocationState(s, { type: "poll_ok", catalog: { ...catalog, revision: 5 }, epoch: s.fetchEpoch });
  assert.equal(canEditLocations(s), false);

  // Revision 6 unlocks edits.
  s = reduceLocationState(s, { type: "poll_ok", catalog: { ...catalog, revision: 6 }, epoch: s.fetchEpoch });
  assert.equal(canEditLocations(s), true);

  // 409 registration_pending also closes draft, triggers refresh, and locks edits until refresh lands (A4).
  const epochBeforeRegPending = s.fetchEpoch;
  s = reduceLocationState(s, { type: "open", editor: { op: "place", device: { id: 1, name: "Remote" } } });
  s = reduceLocationState(s, { type: "submit_start" });
  s = reduceLocationState(s, { type: "submit_error", error: { status: 409, code: "registration_pending", message: "pending" } });
  assert.equal(s.draft, undefined);
  assert.equal(s.refreshingAfterWrite, true);
  assert.equal(canEditLocations(s), false);
  assert.ok(s.fetchEpoch > epochBeforeRegPending);
  assert.match(s.notice, /still registering/);
  s = reduceLocationState(s, { type: "poll_ok", catalog: { ...catalog, revision: 6 }, epoch: s.fetchEpoch });
  assert.equal(canEditLocations(s), true);

  // 404 disabled on write drops catalog, advances fetchEpoch, and ignores late GETs from older epochs.
  const epochBeforeDisabled = s.fetchEpoch;
  s = reduceLocationState(s, { type: "open", editor: { op: "create_site" } });
  s = reduceLocationState(s, { type: "submit_start" });
  s = reduceLocationState(s, { type: "submit_error", error: { status: 404, code: "disabled", message: "disabled" } });
  assert.equal(s.catalog, undefined);
  assert.equal(s.blockedError?.code, "disabled");
  assert.equal(s.notice, "");
  assert.equal(canEditLocations(s), false);
  assert.ok(s.fetchEpoch > epochBeforeDisabled);

  // Late success and late error from the older epoch must NOT resurrect admin catalog or overwrite disabled state.
  s = reduceLocationState(s, { type: "poll_ok", catalog: { ...catalog, revision: 6 }, epoch: epochBeforeDisabled });
  assert.equal(s.catalog, undefined);
  assert.equal(s.blockedError?.code, "disabled");
  assert.equal(canEditLocations(s), false);

  s = reduceLocationState(s, { type: "poll_error", error: { status: 503, message: "late err" }, epoch: epochBeforeDisabled });
  assert.equal(s.catalog, undefined);
  assert.equal(s.blockedError?.code, "disabled");
  assert.equal(s.pollError?.code, "disabled");

  // Explicit reload clears blockedError and allows a fresh epoch GET to restore the catalog.
  s = reduceLocationState(s, { type: "reload" });
  assert.equal(s.blockedError, undefined);
  s = reduceLocationState(s, { type: "poll_ok", catalog: { ...catalog, revision: 6 }, epoch: s.fetchEpoch });
  assert.equal(s.catalog?.revision, 6);
  assert.equal(canEditLocations(s), true);
});

test("confirmed write with repeated 503 refreshes preserves stale warning across route changes until retry succeeds", () => {
  let s = initialLocationState();
  s = reduceLocationState(s, { type: "poll_ok", catalog: { ...catalog, revision: 5 }, epoch: s.fetchEpoch });
  s = reduceLocationState(s, { type: "open", editor: { op: "place", device: { id: 1, name: "Remote" } } });
  s = reduceLocationState(s, { type: "submit_start" });
  s = reduceLocationState(s, { type: "submit_ok", revision: 6, changed: true });
  assert.equal(s.refreshingAfterWrite, true);
  assert.equal(s.minRevision, 6);
  assert.equal(canEditLocations(s), false);

  // Repeated 503 GETs keep the previous snapshot, stale error, and edit lock intact.
  s = reduceLocationState(s, { type: "poll_error", error: { status: 503, message: "unavailable" }, epoch: s.fetchEpoch });
  s = reduceLocationState(s, { type: "poll_error", error: { status: 503, message: "unavailable" }, epoch: s.fetchEpoch });
  assert.equal(s.catalog?.revision, 5);
  assert.equal(s.refreshingAfterWrite, true);
  assert.equal(s.staleRefreshError?.status, 503);
  assert.equal(canEditLocations(s), false);

  // Navigating from device page to Overview preserves refresh & stale-error flags.
  s = reduceLocationState(s, { type: "route_change" });
  assert.equal(s.refreshingAfterWrite, true);
  assert.equal(s.staleRefreshError?.status, 503);
  assert.equal(canEditLocations(s), false);

  // Explicit retry followed by qualifying revision 6 clears stale warning and unlocks edits.
  s = reduceLocationState(s, { type: "reload" });
  assert.equal(s.refreshingAfterWrite, true);
  assert.equal(s.staleRefreshError, undefined);
  s = reduceLocationState(s, { type: "poll_ok", catalog: { ...catalog, revision: 6 }, epoch: s.fetchEpoch });
  assert.equal(s.refreshingAfterWrite, false);
  assert.equal(s.staleRefreshError, undefined);
  assert.equal(canEditLocations(s), true);
});

test("randomized state-machine interleavings preserve invariants I3, I7, I8, I9 and grouping partition", () => {
  let seed = 0x51a7e;
  const rnd = (n) => (seed = (seed * 1664525 + 1013904223) >>> 0) % n;

  let s = initialLocationState();
  let serverRev = 1;
  let lastConfirmedWriteRev = 0;

  for (let i = 0; i < 2000; i++) {
    const prev = s;
    const choice = rnd(11);
    if (choice === 0) {
      serverRev += rnd(2);
      const isAdmin = rnd(5) > 0;
      const nextCat = isAdmin
        ? { ...catalog, can_manage: true, revision: serverRev }
        : { can_manage: false, sites: [home], rooms: [], placements: [{ device_id: 2, site_id: 1, room_id: null }] };
      const epoch = rnd(3) === 0 ? Math.max(1, s.fetchEpoch - 1) : s.fetchEpoch;
      s = reduceLocationState(s, { type: "poll_ok", catalog: nextCat, epoch });
    } else if (choice === 1) {
      const status = [0, 500, 503, 403, 404, 401][rnd(6)];
      const epoch = rnd(3) === 0 ? Math.max(1, s.fetchEpoch - 1) : s.fetchEpoch;
      s = reduceLocationState(s, { type: "poll_error", error: { status, message: `err ${status}` }, epoch });
      // I8: transient error with an existing catalog and no access revalidation preserves catalog & open draft.
      if (epoch >= prev.fetchEpoch && (status === 0 || status >= 500) && prev.catalog && !prev.revalidatingAccess) {
        assert.equal(s.catalog, prev.catalog);
        assert.equal(s.draft, prev.draft);
      }
    } else if (choice === 2) {
      s = reduceLocationState(s, { type: "open", editor: { op: "create_site" } });
      // I9: a newly opened draft after a confirmed write must bind to revision >= lastConfirmedWriteRev.
      if (!prev.draft && s.draft && lastConfirmedWriteRev > 0 && s.catalog?.can_manage) {
        assert.ok(s.draft.snapshot.revision >= lastConfirmedWriteRev);
      }
    } else if (choice === 3 && s.draft && !s.busy) {
      s = reduceLocationState(s, { type: "submit_start" });
    } else if (choice === 4 && s.busy) {
      serverRev++;
      lastConfirmedWriteRev = serverRev;
      s = reduceLocationState(s, { type: "submit_ok", revision: serverRev, changed: true });
    } else if (choice === 5 && s.busy) {
      const err = [
        { status: 403, code: "forbidden", message: "denied" },
        { status: 409, code: "stale_revision", message: "stale" },
        { status: 409, code: "not_empty", message: "in use" },
        { status: 404, code: "disabled", message: "disabled" },
        { status: 503, message: "down" },
        { status: 401, message: "unauth" },
      ][rnd(6)];
      s = reduceLocationState(s, { type: "submit_error", error: err });
      if (err.status === 403 || err.status === 401) {
        assert.equal(s.catalog, undefined);
        assert.equal(canEditLocations(s), false);
      }
    } else if (choice === 6) {
      s = reduceLocationState(s, { type: "audit_forbidden" });
      assert.equal(s.catalog, undefined);
      assert.equal(canEditLocations(s), false);
    } else if (choice === 7) {
      s = reduceLocationState(s, { type: "reload" });
    } else if (choice === 8) {
      s = reduceLocationState(s, { type: "close" });
    } else if (choice === 9) {
      s = reduceLocationState(s, { type: "dismiss_notice" });
    } else {
      s = reduceLocationState(s, { type: "route_change" });
    }

    // I7: never editable when catalog is missing, non-manageable, or revalidating access.
    if (!s.catalog?.can_manage || s.revalidatingAccess || s.refreshingAfterWrite || s.busy) {
      assert.equal(canEditLocations(s), false);
    }
    if (!s.catalog?.can_manage) {
      assert.equal(s.draft, undefined);
    }
    // I3: an already-open draft never changes its opening snapshot revision on poll_ok.
    if (prev.draft && s.draft && prev.draft === s.draft) {
      assert.equal(s.draft.snapshot.revision, prev.draft.snapshot.revision);
    }
  }

  // Grouping partition + relative order property across generated devices.
  const devices = Array.from({ length: 12 }, (_, idx) => ({ id: idx + 1 }));
  const idx = locationIndex({
    can_manage: true,
    revision: 1,
    sites: [home, office],
    rooms: [room, officeRoom],
    placements: [
      { device_id: 1, site_id: 1, room_id: 1 },
      { device_id: 2, site_id: 1, room_id: 1 },
      { device_id: 3, site_id: 2, room_id: 2 },
      { device_id: 4, site_id: 1, room_id: null },
      { device_id: 5, site_id: null, room_id: null },
      { device_id: 6, site_id: 2, room_id: 1 }, // inconsistent -> pending
    ],
  });
  const groups = groupDevices(devices, idx, true);
  const seen = groups.flatMap(g => g.devices.map(d => d.id));
  assert.equal(seen.length, devices.length);
  assert.equal(new Set(seen).size, devices.length);
  // Relative severity order within Home / Lab is preserved (1 before 2).
  assert.deepEqual(groups.find(g => g.key === "room-1").devices.map(d => d.id), [1, 2]);
});
