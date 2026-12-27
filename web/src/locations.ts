import type { Device } from "./api";

export type Site = { id: number; name: string };
export type Room = Site & { site_id: number };
export type Placement = { device_id: number; site_id: number | null; room_id: number | null };
export type Catalog = {
  sites: Site[];
  rooms: Room[];
  placements: Placement[];
} & ({ can_manage: true; revision: number } | { can_manage: false });

export type LocationChange =
  | { op: "create_site"; name: string }
  | { op: "rename_site"; site_id: number; name: string }
  | { op: "delete_site"; site_id: number }
  | { op: "create_room"; site_id: number; name: string }
  | { op: "rename_room"; room_id: number; name: string }
  | { op: "delete_room"; room_id: number }
  | ({ op: "place" } & Placement);

type Snapshot = { site: Site | null; room: Site | null };
export interface LocationEvent {
  seq: number;
  at: number;
  principal: string;
  outcome: string;
  op: string;
  revision: number | null;
  target: { kind: string; id: number } | null;
  before: Snapshot | null;
  after: Snapshot | null;
  reason: string | null;
}

export function pathOf({ site, room }: Snapshot) {
  return site ? [site.name, room?.name].filter(Boolean).join(" / ") : "Unassigned";
}

// Names can repeat across sites. Use distinct site and room keys for grouping.
export function locationIndex(catalog: Catalog) {
  const sites = new Map(catalog.sites.map(s => [s.id, s]));
  const rooms = new Map(catalog.rooms.map(r => [r.id, r]));
  const index = new Map<number, { label: string; key: string; siteKey: string }>();
  for (const p of catalog.placements) {
    const site = p.site_id === null ? null : sites.get(p.site_id);
    const room = p.room_id === null ? null : rooms.get(p.room_id);
    if (site === undefined || room === undefined || (room && room.site_id !== site?.id)) continue;
    const siteKey = site ? `site-${site.id}` : "unassigned";
    index.set(p.device_id, { label: pathOf({ site, room }), key: room ? `room-${room.id}` : siteKey, siteKey });
  }
  return index;
}

export type LocationIndex = ReturnType<typeof locationIndex>;

export function groupDevices(devices: Device[], index: LocationIndex, grouped: boolean) {
  if (!grouped) return [{ key: "all", label: "", devices }];
  const groups = new Map<string, { key: string; label: string; devices: Device[] }>();
  for (const device of devices) {
    const { key, label } = index.get(device.id) ?? { key: "pending", label: "Location pending" };
    if (!groups.has(key)) groups.set(key, { key, label, devices: [] });
    groups.get(key)!.devices.push(device);
  }
  return [...groups.values()].sort((a, b) => a.label.localeCompare(b.label));
}

export function describeEvent(event: LocationEvent, devices: Device[]) {
  const { op, before, after, target } = event;
  if (event.outcome === "denied") return op === "read_audit" ? "Audit access denied" : "Location change denied";
  const from = before && pathOf(before);
  const to = after && pathOf(after);
  if (op === "place") {
    const name = devices.find(d => d.id === target?.id)?.name ?? `Device #${target?.id}`;
    return `${name} · ${from} → ${to}${event.reason === "retired" ? " (retired)" : ""}`;
  }
  const kind = op.endsWith("_site") ? "site" : "room";
  if (op.startsWith("create_")) return `Created ${kind} · ${to}`;
  if (op.startsWith("delete_")) return `Deleted ${kind} · ${from}`;
  if (op.startsWith("rename_")) return `Renamed ${kind} · ${from} → ${to}`;
  return op.replaceAll("_", " ");
}
