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

export type LocationEditor =
  | { op: "create_site" }
  | { op: "rename_site" | "delete_site" | "create_room"; site: Site }
  | { op: "rename_room" | "delete_room"; room: Room }
  | { op: "place"; device: Pick<Device, "id" | "name"> };

export interface LocationDraft {
  editor: LocationEditor;
  snapshot: Catalog & { can_manage: true };
}

export interface LocationErrorInfo {
  status: number;
  code?: string;
  message: string;
  details?: Record<string, unknown>;
}

export interface LocationClientState {
  catalog?: Catalog;
  pollError?: LocationErrorInfo;
  staleRefreshError?: LocationErrorInfo;
  refreshingAfterWrite: boolean;
  minRevision: number | null;
  fetchEpoch: number;
  revalidatingAccess: boolean;
  draft?: LocationDraft;
  busy: boolean;
  dialogError: string;
  notice: string;
  noticeSeq: number;
  blockedError?: LocationErrorInfo;
}

export type LocationAction =
  | { type: "poll_ok"; catalog: Catalog; epoch: number }
  | { type: "poll_error"; error: LocationErrorInfo; epoch: number }
  | { type: "reload" }
  | { type: "open"; editor: LocationEditor }
  | { type: "close" }
  | { type: "submit_start" }
  | { type: "submit_ok"; revision: number; changed: boolean }
  | { type: "submit_error"; error: LocationErrorInfo }
  | { type: "audit_forbidden" }
  | { type: "dismiss_notice" }
  | { type: "route_change" };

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

export function normalizeLocationName(name: string): string {
  return name.replace(/ +/g, " ").replace(/^ | $/g, "");
}

export function pathOf({ site, room }: Snapshot) {
  return site ? [site.name, room?.name].filter(Boolean).join(" / ") : "Unassigned";
}

export function roomLabel(room: Room, sites: Site[]): string {
  const site = sites.find((s) => s.id === room.site_id);
  return site ? `${site.name} / ${room.name}` : room.name;
}

export function formatLocationProblem(error: LocationErrorInfo | undefined, op?: LocationEditor["op"]): string {
  if (!error) return "Locations could not be loaded.";
  if (error.status === 0) return "The gateway cannot be reached.";
  if (error.status === 403) return "You don’t have permission to access these locations.";
  if (error.code === "disabled") return "This gateway has no location service.";
  if (error.code === "not_empty") {
    const deviceCount = typeof error.details?.device_count === "number" ? error.details.device_count : undefined;
    const roomCount = typeof error.details?.room_count === "number" ? error.details.room_count : undefined;
    const parts: string[] = [];
    if (deviceCount && deviceCount > 0) parts.push(`${deviceCount} ${deviceCount === 1 ? "device" : "devices"}`);
    if (roomCount && roomCount > 0) parts.push(`${roomCount} ${roomCount === 1 ? "room" : "rooms"}`);
    const prefix = parts.length ? `${parts.join(" and ")} ${parts.length === 1 && (deviceCount === 1 || roomCount === 1) ? "is" : "are"} still here. ` : "";
    if (op === "delete_room") return `${prefix}Move the devices out of this room before deleting.`;
    return `${prefix}Move the devices and remove any rooms here before deleting.`;
  }
  if (error.code === "duplicate_name") return "That name is already in use. Choose another name.";
  if (error.code === "registration_pending") return "This device is still registering. Try again shortly.";
  if (error.code === "invalid_name") return "Enter a valid name without control characters (at most 64 characters).";
  if (error.code === "limit") return "The maximum number of sites or rooms has been reached.";
  if (error.code === "room_not_in_site") return "The selected room does not belong to that site.";
  if (error.code === "unavailable" || error.status >= 500) return "The location service is temporarily unavailable. Try again shortly.";
  return error.message || "Locations could not be loaded.";
}

export function initialLocationState(): LocationClientState {
  return {
    catalog: undefined,
    pollError: undefined,
    staleRefreshError: undefined,
    refreshingAfterWrite: false,
    minRevision: null,
    fetchEpoch: 1,
    revalidatingAccess: false,
    draft: undefined,
    busy: false,
    dialogError: "",
    notice: "",
    noticeSeq: 0,
    blockedError: undefined,
  };
}

export function canEditLocations(state: LocationClientState): boolean {
  return Boolean(
    state.catalog?.can_manage &&
    !state.busy &&
    !state.refreshingAfterWrite &&
    !state.revalidatingAccess,
  );
}

export function draftTargetMissing(draft: LocationDraft, catalog: Catalog | undefined): boolean {
  if (!catalog) return false;
  const { editor } = draft;
  if (editor.op === "rename_site" || editor.op === "delete_site" || editor.op === "create_room") {
    return !catalog.sites.some((s) => s.id === editor.site.id);
  }
  if (editor.op === "rename_room" || editor.op === "delete_room") {
    return !catalog.rooms.some((r) => r.id === editor.room.id);
  }
  return false;
}

export function reduceLocationState(state: LocationClientState, action: LocationAction): LocationClientState {
  switch (action.type) {
    case "poll_ok": {
      if (action.epoch < state.fetchEpoch) return state;
      const { catalog } = action;
      if (
        state.refreshingAfterWrite &&
        state.minRevision !== null &&
        catalog.can_manage &&
        catalog.revision < state.minRevision
      ) {
        return { ...state, pollError: undefined, staleRefreshError: undefined };
      }
      const lostManage = !catalog.can_manage && Boolean(state.draft);
      return {
        ...state,
        catalog,
        pollError: undefined,
        staleRefreshError: undefined,
        blockedError: undefined,
        refreshingAfterWrite: false,
        minRevision: null,
        revalidatingAccess: false,
        draft: catalog.can_manage ? state.draft : undefined,
        dialogError: catalog.can_manage ? state.dialogError : "",
        notice: lostManage && !state.notice ? "Administrator access is required to change locations." : state.notice,
        noticeSeq: lostManage && !state.notice ? state.noticeSeq + 1 : state.noticeSeq,
      };
    }
    case "poll_error": {
      if (action.epoch < state.fetchEpoch) return state;
      const { error } = action;
      if (error.status === 401) {
        return {
          ...state,
          catalog: undefined,
          draft: undefined,
          dialogError: "",
          pollError: error,
          staleRefreshError: undefined,
          blockedError: undefined,
          refreshingAfterWrite: false,
          minRevision: null,
          revalidatingAccess: false,
          fetchEpoch: state.fetchEpoch + 1,
        };
      }
      if (error.status === 403 || error.status === 404) {
        return {
          ...state,
          catalog: undefined,
          draft: undefined,
          dialogError: "",
          pollError: error,
          staleRefreshError: undefined,
          blockedError: error,
          refreshingAfterWrite: false,
          minRevision: null,
          revalidatingAccess: false,
          fetchEpoch: state.fetchEpoch + 1,
        };
      }
      // Transient failure (status 0 / 5xx): keep last good catalog & open draft
      // unless we already invalidated access during revalidation.
      if (state.catalog && !state.revalidatingAccess) {
        return {
          ...state,
          pollError: error,
          staleRefreshError: error,
        };
      }
      return {
        ...state,
        catalog: undefined,
        draft: undefined,
        dialogError: "",
        pollError: error,
        staleRefreshError: undefined,
        revalidatingAccess: false,
      };
    }
    case "reload": {
      return {
        ...state,
        pollError: undefined,
        staleRefreshError: undefined,
        blockedError: undefined,
        fetchEpoch: state.fetchEpoch + 1,
      };
    }
    case "open": {
      if (!canEditLocations(state) || !state.catalog?.can_manage) return state;
      return {
        ...state,
        notice: "",
        dialogError: "",
        draft: { editor: action.editor, snapshot: state.catalog },
      };
    }
    case "close": {
      if (state.busy) return state;
      return { ...state, draft: undefined, dialogError: "" };
    }
    case "submit_start": {
      if (!state.draft || state.busy || !state.catalog?.can_manage || state.revalidatingAccess) return state;
      return { ...state, busy: true, dialogError: "" };
    }
    case "submit_ok": {
      return {
        ...state,
        busy: false,
        draft: undefined,
        dialogError: "",
        notice: "",
        blockedError: undefined,
        refreshingAfterWrite: true,
        minRevision: action.revision,
        fetchEpoch: state.fetchEpoch + 1,
      };
    }
    case "submit_error": {
      const { error } = action;
      const op = state.draft?.editor.op;
      if (error.status === 401) {
        return {
          ...state,
          busy: false,
          catalog: undefined,
          draft: undefined,
          dialogError: "",
          pollError: error,
          staleRefreshError: undefined,
          blockedError: undefined,
          refreshingAfterWrite: false,
          minRevision: null,
          revalidatingAccess: false,
          fetchEpoch: state.fetchEpoch + 1,
        };
      }
      if (error.status === 403) {
        return {
          ...state,
          busy: false,
          catalog: undefined,
          draft: undefined,
          dialogError: "",
          blockedError: undefined,
          staleRefreshError: undefined,
          refreshingAfterWrite: false,
          minRevision: null,
          revalidatingAccess: true,
          fetchEpoch: state.fetchEpoch + 1,
          notice: "Administrator access is required to change locations.",
          noticeSeq: state.noticeSeq + 1,
        };
      }
      if (error.status === 404 && error.code === "disabled") {
        return {
          ...state,
          busy: false,
          catalog: undefined,
          draft: undefined,
          dialogError: "",
          pollError: error,
          staleRefreshError: undefined,
          blockedError: error,
          refreshingAfterWrite: false,
          minRevision: null,
          revalidatingAccess: false,
          fetchEpoch: state.fetchEpoch + 1,
        };
      }
      if (error.status === 409 || error.status === 404 || error.status === 0 || error.status >= 500) {
        const minRevision = error.code === "stale_revision" && state.draft ? state.draft.snapshot.revision + 1 : null;
        const notice =
          error.code === "stale_revision" || error.status === 404
            ? "Locations changed. Review the refreshed list before trying again."
            : error.status === 409
              ? formatLocationProblem(error, op)
              : "Could not confirm the change. Check the refreshed locations before retrying.";
        return {
          ...state,
          busy: false,
          draft: undefined,
          dialogError: "",
          blockedError: undefined,
          refreshingAfterWrite: true,
          minRevision,
          fetchEpoch: state.fetchEpoch + 1,
          notice,
          noticeSeq: state.noticeSeq + 1,
        };
      }
      const message = formatLocationProblem(error, op);
      if (state.draft) {
        return { ...state, busy: false, dialogError: message };
      }
      return { ...state, busy: false, notice: message, noticeSeq: state.noticeSeq + 1 };
    }
    case "audit_forbidden": {
      return {
        ...state,
        catalog: undefined,
        draft: undefined,
        dialogError: "",
        blockedError: undefined,
        staleRefreshError: undefined,
        refreshingAfterWrite: false,
        minRevision: null,
        revalidatingAccess: true,
        fetchEpoch: state.fetchEpoch + 1,
        notice: "Administrator access is required to view the location audit.",
        noticeSeq: state.noticeSeq + 1,
      };
    }
    case "dismiss_notice": {
      return { ...state, notice: "" };
    }
    case "route_change": {
      return { ...state, draft: undefined, dialogError: "", notice: "" };
    }
  }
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
