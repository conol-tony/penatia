import { test } from "node:test";
import assert from "node:assert/strict";
import { describeEvent, groupDevices, locationIndex } from "../src/locations.ts";

const home = { id: 1, name: "Home" };
const office = { id: 2, name: "Office" };
const room = { id: 1, name: "Lab", site_id: home.id };
const catalog = {
  sites: [home, office],
  rooms: [room, { id: 2, name: "Lab", site_id: office.id }],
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
