// Hash route and query parsing/formatting for Overview, Devices, Locations and Updates.
// Pure erasable TypeScript (imports only types from ../locations).

import type { Catalog } from "../locations.ts";
import type { ClimateMetricKey, HostMetricKey, PlaceHours } from "./metrics.ts";

export const OVERVIEW_AT_KEY = "penatia.overview.at";
export const LEGACY_LOCATION_FILTER_KEY = "penatia.locations.filter";
export const LEGACY_LOCATION_GROUPED_KEY = "penatia.locations.grouped";

export const PLACE_PATH_RE = /^(\d+(?:\/(\d+|direct))?|unassigned)$/;
const POSITIVE_INT_RE = /^\d+$/;

export interface PlaceViewQuery {
  hours: PlaceHours;
  metric: HostMetricKey;
  climate: ClimateMetricKey;
}

export const DEFAULT_VIEW_QUERY: PlaceViewQuery = {
  hours: 24,
  metric: "CPU",
  climate: "temperature",
};

export interface ParsedPlacePath {
  path: string;
  siteId: number | null;
  roomId: number | null;
  direct: boolean;
  unassigned: boolean;
}

export type AppRoute =
  | { kind: "overview"; at: string | null; canonical: string; needsReplace: boolean }
  | {
      kind: "device";
      deviceId: number;
      view: PlaceViewQuery;
      hasExplicitHours: boolean;
      hasPlaceQuery: boolean;
      canonical: string;
      needsReplace: boolean;
    }
  | { kind: "locations_index"; view: PlaceViewQuery; canonical: string; needsReplace: boolean }
  | { kind: "locations_manage"; canonical: string; needsReplace: boolean }
  | { kind: "locations_audit"; canonical: string; needsReplace: boolean }
  | { kind: "place"; place: ParsedPlacePath; view: PlaceViewQuery; hostId: number | null; canonical: string; needsReplace: boolean }
  | { kind: "place_unknown"; rawPath: string; canonical: string; needsReplace: boolean }
  | { kind: "updates"; canonical: string; needsReplace: boolean };

export function parsePlacePath(raw: string): ParsedPlacePath | null {
  const trimmed = raw.replace(/\/+$/, "");
  if (!PLACE_PATH_RE.test(trimmed)) return null;
  if (trimmed === "unassigned") {
    return { path: "unassigned", siteId: null, roomId: null, direct: false, unassigned: true };
  }
  const parts = trimmed.split("/");
  const siteId = Number(parts[0]);
  if (!Number.isSafeInteger(siteId)) return null;
  if (parts.length === 1) {
    return { path: String(siteId), siteId, roomId: null, direct: false, unassigned: false };
  }
  if (parts[1] === "direct") {
    return { path: `${siteId}/direct`, siteId, roomId: null, direct: true, unassigned: false };
  }
  const roomId = Number(parts[1]);
  if (!Number.isSafeInteger(roomId)) return null;
  return { path: `${siteId}/${roomId}`, siteId, roomId, direct: false, unassigned: false };
}

export function isValidPlacePath(raw: string | null | undefined): raw is string {
  return typeof raw === "string" && PLACE_PATH_RE.test(raw);
}

export function catalogHasPlace(catalog: Catalog | undefined, placePath: string): boolean {
  if (!catalog) return isValidPlacePath(placePath);
  const parsed = parsePlacePath(placePath);
  if (!parsed) return false;
  if (parsed.unassigned) return true;
  const site = catalog.sites.find((s) => s.id === parsed.siteId);
  if (!site) return false;
  if (parsed.direct || parsed.roomId === null) return true;
  return catalog.rooms.some((r) => r.id === parsed.roomId && r.site_id === site.id);
}

export function formatViewSearchParams(
  view: Partial<PlaceViewQuery>,
  hostId?: number | null,
  explicitDefaultMetric = false,
): URLSearchParams {
  const q = new URLSearchParams();
  if (view.hours === 1) q.set("hours", "1");
  if (view.metric === "RAM" || view.metric === "Disk") q.set("metric", view.metric);
  else if (explicitDefaultMetric && view.hours !== 1 && view.climate !== "humidity") q.set("metric", "CPU");
  if (view.climate === "humidity") q.set("climate", "humidity");
  if (hostId != null && Number.isSafeInteger(hostId) && hostId >= 0) q.set("host", String(hostId));
  return q;
}

function appendQuery(base: string, q: URLSearchParams): string {
  const str = q.toString();
  return str ? `${base}?${str}` : base;
}

export function overviewHash(at?: string | null): string {
  if (at && isValidPlacePath(at)) {
    return `#/devices?at=${at}`;
  }
  return "#/devices";
}

export function deviceHash(
  deviceId: number,
  view?: Partial<PlaceViewQuery>,
  fromPlaceView = false,
): string {
  const q = view ? formatViewSearchParams(view, null, fromPlaceView) : new URLSearchParams();
  return appendQuery(`#/devices/${deviceId}`, q);
}

export function locationsIndexHash(view?: Partial<PlaceViewQuery>): string {
  const q = view ? formatViewSearchParams(view) : new URLSearchParams();
  return appendQuery("#/locations", q);
}

export function placeHash(placePath: string, view?: Partial<PlaceViewQuery>, hostId?: number | null): string {
  const base = placePath ? `#/locations/${placePath}` : "#/locations";
  const q = formatViewSearchParams(view ?? {}, placePath ? hostId : null);
  return appendQuery(base, q);
}

export function manageLocationsHash(): string {
  return "#/locations?manage=1";
}

export function auditLocationsHash(): string {
  return "#/locations?audit=1";
}

function parseViewQuery(
  params: URLSearchParams,
  allowHost: boolean,
  allowExplicitCpu = false,
): {
  view: PlaceViewQuery;
  hasExplicitHours: boolean;
  hasExplicitCpu: boolean;
  hasPlaceQuery: boolean;
  hostId: number | null;
  hadInvalidOrExtra: boolean;
} {
  let hours: PlaceHours = 24;
  let hasExplicitHours = false;
  let hasExplicitCpu = false;
  let hasPlaceQuery = false;
  let metric: HostMetricKey = "CPU";
  let climate: ClimateMetricKey = "temperature";
  let hostId: number | null = null;
  let hadInvalidOrExtra = false;

  const seen = new Set<string>();
  for (const [k, v] of params.entries()) {
    if (seen.has(k)) {
      hadInvalidOrExtra = true;
      continue;
    }
    seen.add(k);
    if (k === "hours") {
      if (v === "1") {
        hours = 1;
        hasExplicitHours = true;
        hasPlaceQuery = true;
      } else {
        hadInvalidOrExtra = true;
      }
    } else if (k === "metric") {
      if (v === "RAM" || v === "Disk") {
        metric = v;
        hasPlaceQuery = true;
      } else if (allowExplicitCpu && v === "CPU") {
        metric = "CPU";
        hasExplicitCpu = true;
        hasPlaceQuery = true;
      } else {
        hadInvalidOrExtra = true;
      }
    } else if (k === "climate") {
      if (v === "humidity") {
        climate = "humidity";
        hasPlaceQuery = true;
      } else {
        hadInvalidOrExtra = true;
      }
    } else if (k === "host") {
      if (allowHost && POSITIVE_INT_RE.test(v)) {
        const parsed = Number(v);
        if (Number.isSafeInteger(parsed)) {
          hostId = parsed;
        } else {
          hadInvalidOrExtra = true;
        }
      } else {
        hadInvalidOrExtra = true;
      }
    } else {
      hadInvalidOrExtra = true;
    }
  }

  return { view: { hours, metric, climate }, hasExplicitHours, hasExplicitCpu, hasPlaceQuery, hostId, hadInvalidOrExtra };
}

export function parseHashRoute(rawHash: string): AppRoute {
  const hash = rawHash || "";
  const qIndex = hash.indexOf("?");
  const rawPath = qIndex >= 0 ? hash.slice(0, qIndex) : hash;
  const rawQuery = qIndex >= 0 ? hash.slice(qIndex + 1) : "";
  const params = new URLSearchParams(rawQuery);

  // Updates
  if (rawPath === "#/updates") {
    const needsReplace = rawQuery.length > 0;
    return { kind: "updates", canonical: "#/updates", needsReplace };
  }

  // Device page: #/devices/<id>
  const devMatch = /^#\/devices\/(\d+)$/.exec(rawPath);
  if (devMatch) {
    const deviceId = Number(devMatch[1]);
    const { view, hasExplicitHours, hasExplicitCpu, hasPlaceQuery, hadInvalidOrExtra } = parseViewQuery(
      params,
      false,
      true,
    );
    const canonical = deviceHash(deviceId, view, hasExplicitCpu);
    const needsReplace = hadInvalidOrExtra || (hash !== canonical && rawQuery.length > 0);
    return { kind: "device", deviceId, view, hasExplicitHours, hasPlaceQuery, canonical, needsReplace };
  }

  // Locations index / manage / audit
  if (rawPath === "#/locations" || rawPath === "#/locations/") {
    if (params.get("audit") === "1") {
      const canonical = auditLocationsHash();
      return { kind: "locations_audit", canonical, needsReplace: hash !== canonical };
    }
    if (params.get("manage") === "1") {
      const canonical = manageLocationsHash();
      return { kind: "locations_manage", canonical, needsReplace: hash !== canonical };
    }
    const { view, hadInvalidOrExtra } = parseViewQuery(params, false);
    const canonical = locationsIndexHash(view);
    const needsReplace = rawPath === "#/locations/" || hadInvalidOrExtra || (rawQuery.length > 0 && hash !== canonical);
    return { kind: "locations_index", view, canonical, needsReplace };
  }

  // Place page: #/locations/<rest>
  if (rawPath.startsWith("#/locations/")) {
    const rest = rawPath.slice("#/locations/".length);
    const place = parsePlacePath(rest);
    if (!place) {
      return { kind: "place_unknown", rawPath: rest, canonical: rawPath, needsReplace: rawQuery.length > 0 };
    }
    const { view, hostId, hadInvalidOrExtra } = parseViewQuery(params, true);
    const canonical = placeHash(place.path, view, hostId);
    const needsReplace = hadInvalidOrExtra || rest !== place.path || (rawQuery.length > 0 && hash !== canonical);
    return { kind: "place", place, view, hostId, canonical, needsReplace };
  }

  // Overview: "", "#", "#/", "#/devices", or any other unknown hash
  if (rawPath === "" || rawPath === "#" || rawPath === "#/" || rawPath === "#/devices") {
    const atRaw = params.get("at");
    const validAt = atRaw !== null && isValidPlacePath(atRaw) ? atRaw : null;
    let hadInvalidOrExtra = false;
    const keys = [...params.keys()];
    if (keys.some((k) => k !== "at") || keys.length > 1) hadInvalidOrExtra = true;
    if (atRaw !== null && validAt === null) hadInvalidOrExtra = true;
    const base = rawPath === "#/devices" || validAt !== null ? "#/devices" : (rawPath || "#/");
    const canonical = validAt ? overviewHash(validAt) : base;
    const needsReplace = hadInvalidOrExtra || (validAt !== null && hash !== canonical);
    return { kind: "overview", at: validAt, canonical, needsReplace };
  }

  // Any other unknown hash renders Overview; strip stray `host=` or invalid query params if present.
  const hasStrayHost = params.has("host");
  return {
    kind: "overview",
    at: null,
    canonical: hasStrayHost ? "#/devices" : rawPath || "#/devices",
    needsReplace: hasStrayHost,
  };
}

/** Validate an Overview scope against a loaded catalog; returns null when unknown/stale. */
export function resolveOverviewScope(at: string | null, catalog: Catalog | undefined): string | null {
  if (!at || !isValidPlacePath(at)) return null;
  if (!catalog) return at;
  return catalogHasPlace(catalog, at) ? at : null;
}

/** Validate a place page's `host` query parameter against hosts currently in the place. */
export function resolvePlaceHostParam(hostId: number | null, currentHostIds: ReadonlySet<number>): number | null {
  if (hostId === null) return null;
  return currentHostIds.has(hostId) ? hostId : null;
}

/** Read and validate the sessionStorage resume scope for Overview links. */
export function readOverviewResume(storage: Pick<Storage, "getItem"> | null | undefined): string | null {
  if (!storage) return null;
  try {
    const value = storage.getItem(OVERVIEW_AT_KEY);
    return isValidPlacePath(value) ? value : null;
  } catch {
    return null;
  }
}

export function writeOverviewResume(
  storage: Pick<Storage, "setItem" | "removeItem"> | null | undefined,
  at: string | null,
): void {
  if (!storage) return;
  try {
    if (at && isValidPlacePath(at)) storage.setItem(OVERVIEW_AT_KEY, at);
    else storage.removeItem(OVERVIEW_AT_KEY);
  } catch {
    // Ignore storage errors in restricted contexts.
  }
}

/** Remove only the two legacy sessionStorage keys from base, leaving all other keys untouched. */
export function clearLegacyOverviewPrefs(storage: Pick<Storage, "removeItem"> | null | undefined): void {
  if (!storage) return;
  try {
    storage.removeItem(LEGACY_LOCATION_FILTER_KEY);
    storage.removeItem(LEGACY_LOCATION_GROUPED_KEY);
  } catch {
    // Ignore storage errors in restricted contexts.
  }
}
