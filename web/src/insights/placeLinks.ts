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
  /** Final hash href, or null when the catalogue failed/unavailable. */
  href: string | null;
  label: string;
  groupKey: string;
  isUnassigned: boolean;
}

/**
 * Resolve a device's place link from the shared catalogue.
 * When the catalogue failed or is absent, returns href: null and plain text.
 */
export function placeLinkForDevice(
  deviceId: number,
  catalog: Catalog | undefined,
  catalogError: unknown,
): PlaceLinkInfo {
  if (catalogError || !catalog) {
    return {
      href: null,
      label: catalogError ? "Locations unavailable" : "Location unknown",
      groupKey: "__unavailable__",
      isUnassigned: false,
    };
  }
  const placement = catalog.placements.find((p) => p.device_id === deviceId);
  if (!placement || placement.site_id === null) {
    return {
      href: UNASSIGNED_HREF,
      label: "Unassigned",
      groupKey: "unassigned",
      isUnassigned: true,
    };
  }
  const site = catalog.sites.find((s) => s.id === placement.site_id);
  if (!site) {
    return {
      href: UNASSIGNED_HREF,
      label: "Unassigned",
      groupKey: "unassigned",
      isUnassigned: true,
    };
  }
  if (placement.room_id === null) {
    return {
      href: siteDirectHref(site.id),
      label: `${site.name} › Site only`,
      groupKey: `${site.id}/direct`,
      isUnassigned: false,
    };
  }
  const room = catalog.rooms.find((r) => r.id === placement.room_id && r.site_id === site.id);
  if (!room) {
    return {
      href: siteDirectHref(site.id),
      label: `${site.name} › Site only`,
      groupKey: `${site.id}/direct`,
      isUnassigned: false,
    };
  }
  return {
    href: roomHref(site.id, room.id),
    label: `${site.name} › ${room.name}`,
    groupKey: `${site.id}/${room.id}`,
    isUnassigned: false,
  };
}
