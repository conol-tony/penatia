import { useMemo, useState, type FormEvent } from "react";
import type { Device } from "../api";
import type { Catalog } from "../locations";
import { placementPathOf, resolvePlace, type PlaceManyEntry, type ResolvedPlace } from "./placeModel";
import { PlaceModal, plural } from "./ui";

const MAX_BATCH = 64;

export function BulkMoveDialog({
  mode,
  place,
  catalog,
  devices,
  busy,
  error,
  onSubmit,
  onClose,
}: {
  mode: "in" | "out";
  place: ResolvedPlace;
  catalog: Catalog & { can_manage: true };
  devices: readonly Device[];
  busy: boolean;
  error: string;
  onSubmit: (
    placements: PlaceManyEntry[],
    destinationLabel: string,
    destinationPath: string,
    deviceNames: string[],
  ) => void;
  onClose: () => void;
}) {
  const inbound = mode === "in";
  const lockedTarget = inbound && (place.room !== null || place.direct);
  const placementByDevice = useMemo(
    () => new Map(catalog.placements.map((p) => [p.device_id, p])),
    [catalog.placements],
  );

  const candidateDevices = useMemo(() => {
    if (inbound) {
      const isSiteWhole = place.site !== null && place.room === null && !place.direct;
      const inPlaceSet = new Set(place.deviceIds);
      return devices
        .filter((d) => {
          const curPath = placementPathOf(placementByDevice.get(d.id));
          // Inbound to a site excludes devices already in any child room or direct of that site.
          if (isSiteWhole) return !inPlaceSet.has(d.id);
          return curPath !== place.path;
        })
        .sort((a, b) => {
          const aUn = placementPathOf(placementByDevice.get(a.id)) === "unassigned" ? 0 : 1;
          const bUn = placementPathOf(placementByDevice.get(b.id)) === "unassigned" ? 0 : 1;
          return aUn - bUn || a.name.localeCompare(b.name);
        });
    }
    const memberSet = new Set(place.deviceIds);
    return devices
      .filter((d) => memberSet.has(d.id))
      .sort((a, b) => a.name.localeCompare(b.name));
  }, [inbound, place, devices, placementByDevice]);

  const [siteValue, setSiteValue] = useState<string>(() => {
    if (inbound && place.site) return String(place.site.id);
    return "?";
  });
  const [roomValue, setRoomValue] = useState<string>(() => {
    if (lockedTarget) return place.room ? String(place.room.id) : "";
    if (inbound && place.site) return "?";
    return "";
  });
  const [selectedIds, setSelectedIds] = useState<Set<number>>(() => new Set());
  const [localError, setLocalError] = useState("");

  const selectedSiteId = siteValue && siteValue !== "?" ? Number(siteValue) : null;
  const siteRooms = selectedSiteId !== null ? catalog.rooms.filter((r) => r.site_id === selectedSiteId) : [];

  const targetPath = lockedTarget
    ? place.path
    : siteValue === "?"
      ? ""
      : selectedSiteId === null
        ? "unassigned"
        : roomValue === "?"
          ? ""
          : roomValue
            ? `${selectedSiteId}/${roomValue}`
            : `${selectedSiteId}/direct`;

  const targetResolved = targetPath ? resolvePlace(catalog, targetPath) : null;

  const selectedList = candidateDevices.filter((d) => selectedIds.has(d.id));
  const unchangedCount = targetPath
    ? selectedList.filter((d) => placementPathOf(placementByDevice.get(d.id)) === targetPath).length
    : 0;
  const toMove = targetPath
    ? selectedList.filter((d) => placementPathOf(placementByDevice.get(d.id)) !== targetPath)
    : [];
  const overLimit = toMove.length > MAX_BATCH;

  const toggle = (id: number) => {
    setLocalError("");
    setSelectedIds((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  };

  const handleSiteChange = (nextSite: string) => {
    setLocalError("");
    setSiteValue(nextSite);
    if (!nextSite || nextSite === "?") {
      setRoomValue("");
    } else {
      setRoomValue("?");
    }
  };

  const handleSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (!targetResolved) {
      setLocalError("Choose a destination and select devices.");
      return;
    }
    if (toMove.length === 0) {
      setLocalError("Choose a different destination.");
      return;
    }
    if (overLimit) {
      setLocalError(`Select at most ${MAX_BATCH} devices at once.`);
      return;
    }
    setLocalError("");
    const destSiteId = targetResolved.site ? targetResolved.site.id : null;
    const destRoomId = targetResolved.room ? targetResolved.room.id : null;
    const placements: PlaceManyEntry[] = toMove.map((d) => ({
      device_id: d.id,
      site_id: destSiteId,
      room_id: destRoomId,
    }));
    onSubmit(
      placements,
      targetResolved.label,
      targetResolved.path,
      toMove.map((d) => d.name),
    );
  };

  const hintText = overLimit
    ? `Select at most ${MAX_BATCH} devices at once (${toMove.length} selected).`
    : !targetResolved
      ? "Choose a destination and select devices."
      : toMove.length === 0
        ? `Select devices to move.${unchangedCount > 0 ? ` ${unchangedCount} already here.` : ""}`
        : `${targetResolved.unassigned ? "Remove from site" : `Move to ${targetResolved.label}`}. History stays with each device.${unchangedCount > 0 ? ` ${unchangedCount} already here.` : ""}`;

  return (
    <PlaceModal title={inbound ? "Add devices" : "Move devices"} busy={busy} onClose={onClose}>
      <form onSubmit={handleSubmit}>
        <p className="quiet small">
          {inbound ? (
            <>
              To <strong>{place.label}</strong>
              {!lockedTarget &&
                (siteRooms.length > 0
                  ? " · Choose a room or leave at site level."
                  : " · This site has no rooms yet.")}
            </>
          ) : (
            <>
              From <strong>{place.label}</strong>
            </>
          )}
        </p>

        {!lockedTarget && !inbound && (
          <label className="plc-field">
            Site
            <select
              autoFocus
              aria-label="Site"
              value={siteValue}
              disabled={busy}
              onChange={(e) => handleSiteChange(e.target.value)}
            >
              {siteValue === "?" && (
                <option value="?" disabled>
                  Choose a destination
                </option>
              )}
              <option value="">Unassigned</option>
              {catalog.sites.map((s) => (
                <option key={s.id} value={String(s.id)}>
                  {/^Unassigned$/i.test(s.name) ? `Site · ${s.name}` : s.name}
                </option>
              ))}
            </select>
          </label>
        )}

        {!lockedTarget && (
          <label className="plc-field">
            Room
            <select
              autoFocus={inbound}
              aria-label="Room"
              value={roomValue}
              disabled={busy || selectedSiteId === null}
              onChange={(e) => {
                setLocalError("");
                setRoomValue(e.target.value);
              }}
            >
              {selectedSiteId !== null && roomValue === "?" && (
                <option value="?" disabled>
                  Choose room or No room
                </option>
              )}
              <option value="">No room</option>
              {siteRooms.map((r) => (
                <option key={r.id} value={String(r.id)}>
                  {/^No room$/i.test(r.name) ? `Room · ${r.name}` : r.name}
                </option>
              ))}
            </select>
          </label>
        )}

        <fieldset className="plc-move-set">
          <legend>Devices and current locations</legend>
          {candidateDevices.length === 0 ? (
            <p className="quiet small">No eligible devices to move.</p>
          ) : (
            candidateDevices.map((d) => {
              const curPath = placementPathOf(placementByDevice.get(d.id));
              const curLabel = resolvePlace(catalog, curPath)?.label ?? "Unassigned";
              return (
                <label key={d.id}>
                  <input
                    type="checkbox"
                    checked={selectedIds.has(d.id)}
                    disabled={busy}
                    onChange={() => toggle(d.id)}
                  />
                  <span>
                    <span>{d.name}</span>
                    <small>{curLabel}</small>
                  </span>
                </label>
              );
            })
          )}
        </fieldset>

        <p className={overLimit ? "plc-err" : "quiet small"} role="status">
          {hintText}
        </p>

        {(localError || error) && (
          <p className="plc-err" role="alert">
            {localError || error}
          </p>
        )}

        <div className="plc-dialog-actions">
          <button type="button" className="button" disabled={busy} onClick={onClose}>
            Cancel
          </button>
          <button
            type="submit"
            className="button button-primary"
            disabled={busy || !targetResolved || toMove.length === 0 || overLimit}
          >
            {busy ? "Saving…" : toMove.length > 0 ? `Move ${plural(toMove.length, "device")}` : "Move"}
          </button>
        </div>
      </form>
    </PlaceModal>
  );
}
