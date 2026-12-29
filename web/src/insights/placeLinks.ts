// Final place links from Insights into Locations and scoped Overview (CONTRACT.md §§5.1–5.2).

import type { Catalog } from "../locations.ts";

export const OVERVIEW_RESUME_KEY = "penatia.overview.at";
export const LOCATIONS_HREF = "#/locations";
export const UNASSIGNED_HREF = "#/locations/unassigned";
export const OVERVIEW_BASE_HREF = "#/devices";

const VALID_PLACE_SCOPE_RE = /^(\d+(?:\/(\d+|direct))?|unassigned)$/;

/** Validate the shared Overview resume key; never writes to storage. */
export function isValidOverviewScope(value: string | null | undefined): value is string {
  return typeof value === "string" && VALID_PLACE_SCOPE_RE.test(value);
}

/** Build the Overview href, resuming the last valid place scope from sessionStorage. */
export function readOverviewResumeHref(storage?: Pick<Storage, "getItem"> | null): string {
  try {
    const store = storage === undefined ? globalThis.sessionStorage : storage;
    const raw = store?.getItem(OVERVIEW_RESUME_KEY);
    if (isValidOverviewScope(raw)) {
      return `${OVERVIEW_BASE_HREF}?at=${encodeURIComponent(raw)}`;
    }
  } catch {
    // Restricted storage environment.
  }
  return OVERVIEW_BASE_HREF;
}

export function siteHref(siteId: number): string {
  return `#/locations/${siteId}`;
}

export function roomHref(siteId: number, roomId: number): string {
  return `#/locations/${siteId}/${roomId}`;
}

export function siteDirectHref(siteId: number): string {
  return `#/locations/${siteId}/direct`;
}

export function deviceHref(deviceId: number): string {
  return `#/devices/${deviceId}`;
}

export interface PlaceLinkInfo {
  /** Final hash href for the specific place (room, site-only, or unassigned), or null when unknown/failed. */
  href: string | null;
  /** Specific leaf label (room name, "Site only", "Unassigned", or unknown text). */
  leafLabel: string;
  /** Parent site href (#/locations/<site>) when placed in a resolved site, else null. */
  siteHref: string | null;
  /** Parent site name when placed in a resolved site, else null. */
  siteLabel: string | null;
  /** Combined display label (e.g. "Home › Desk"). */
  label: string;
  groupKey: string;
  isUnassigned: boolean;
}

/**
 * Resolve a device's place links from the shared catalogue.
 * - Room: exposes BOTH site link (#/locations/<site>) and room link (#/locations/<site>/<room>).
 * - Site-only: exposes BOTH site link (#/locations/<site>) and direct link (#/locations/<site>/direct).
 * - Unresolved site/room IDs: treated as unknown (plain text, no link) until confirmed.
 * - Failed/absent catalogue: returns null hrefs and plain text.
 */
export function placeLinkForDevice(
  deviceId: number,
  catalog: Catalog | undefined,
  catalogError: unknown,
): PlaceLinkInfo {
  if (catalogError || !catalog) {
    const label = catalogError ? "Locations unavailable" : "Location unknown";
    return {
      href: null,
      leafLabel: label,
      siteHref: null,
      siteLabel: null,
      label,
      groupKey: "__unavailable__",
      isUnassigned: false,
    };
  }
  const placement = catalog.placements.find((p) => p.device_id === deviceId);
  if (!placement || placement.site_id === null) {
    return {
      href: UNASSIGNED_HREF,
      leafLabel: "Unassigned",
      siteHref: null,
      siteLabel: null,
      label: "Unassigned",
      groupKey: "unassigned",
      isUnassigned: true,
    };
  }
  const site = catalog.sites.find((s) => s.id === placement.site_id);
  if (!site) {
    // Unresolved catalogue reference: treat as unknown until confirmed.
    return {
      href: null,
      leafLabel: "Unknown location",
      siteHref: null,
      siteLabel: null,
      label: "Unknown location",
      groupKey: `__unknown_site_${placement.site_id}`,
      isUnassigned: false,
    };
  }
  if (placement.room_id === null) {
    return {
      href: siteDirectHref(site.id),
      leafLabel: "Site only",
      siteHref: siteHref(site.id),
      siteLabel: site.name,
      label: `${site.name} › Site only`,
      groupKey: `${site.id}/direct`,
      isUnassigned: false,
    };
  }
  const room = catalog.rooms.find((r) => r.id === placement.room_id && r.site_id === site.id);
  if (!room) {
    // Unresolved room reference: link only to confirmed site, treat room as unknown.
    return {
      href: null,
      leafLabel: "Unknown room",
      siteHref: siteHref(site.id),
      siteLabel: site.name,
      label: `${site.name} › Unknown room`,
      groupKey: `${site.id}/__unknown_room_${placement.room_id}`,
      isUnassigned: false,
    };
  }
  return {
    href: roomHref(site.id, room.id),
    leafLabel: room.name,
    siteHref: siteHref(site.id),
    siteLabel: site.name,
    label: `${site.name} › ${room.name}`,
    groupKey: `${site.id}/${room.id}`,
    isUnassigned: false,
  };
}
