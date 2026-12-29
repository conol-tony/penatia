import { useState, type FormEvent } from "react";
import type { Device } from "../api";
import type { Catalog } from "../locations";
import { placementPathOf, resolvePlace, type PlaceManyEntry } from "./placeModel";
import { PlaceModal } from "./ui";

export function MoveDialog({
  device,
  catalog,
  busy,
  error,
  onSubmit,
  onClose,
}: {
  device: Pick<Device, "id" | "name">;
  catalog: Catalog & { can_manage: true };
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
  const currentPlacement = catalog.placements.find((p) => p.device_id === device.id);
  const currentPath = placementPathOf(currentPlacement);
  const currentResolved = resolvePlace(catalog, currentPath);

  const [siteValue, setSiteValue] = useState<string>(
    currentPlacement?.site_id != null ? String(currentPlacement.site_id) : "",
  );
  const [roomValue, setRoomValue] = useState<string>(
    currentPlacement?.site_id != null
      ? currentPlacement.room_id != null
        ? String(currentPlacement.room_id)
        : ""
      : "",
  );
  const [localError, setLocalError] = useState("");

  const selectedSiteId = siteValue ? Number(siteValue) : null;
  const siteRooms = selectedSiteId !== null ? catalog.rooms.filter((r) => r.site_id === selectedSiteId) : [];
  const needsRoomChoice = selectedSiteId !== null && roomValue === "?";
  const targetPath =
    selectedSiteId === null
      ? "unassigned"
      : roomValue === "?"
        ? ""
        : roomValue
          ? `${selectedSiteId}/${roomValue}`
          : `${selectedSiteId}/direct`;
  const targetResolved = targetPath ? resolvePlace(catalog, targetPath) : null;
  const unchanged = Boolean(targetPath && targetPath === currentPath);

  const handleSiteChange = (nextSite: string) => {
    setLocalError("");
    setSiteValue(nextSite);
    if (!nextSite) {
      setRoomValue("");
      return;
    }
    // Changing site requires an explicit room or No room choice.
    const nextSiteNum = Number(nextSite);
    if (nextSiteNum === currentPlacement?.site_id) {
      setRoomValue(currentPlacement.room_id != null ? String(currentPlacement.room_id) : "");
    } else {
      setRoomValue("?");
    }
  };

  const handleSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (needsRoomChoice || !targetResolved) {
      setLocalError("Choose a room or select No room for site-only placement.");
      return;
    }
    if (unchanged) {
      setLocalError("Choose a different destination.");
      return;
    }
    setLocalError("");
    const entry: PlaceManyEntry = {
      device_id: device.id,
      site_id: selectedSiteId,
      room_id: selectedSiteId !== null && roomValue ? Number(roomValue) : null,
    };
    onSubmit([entry], targetResolved.label, targetResolved.path, [device.name]);
  };

  const hintText = needsRoomChoice
    ? "Choose a room or select No room for site-only placement."
    : unchanged
      ? "Choose a different place to move this device."
      : targetResolved?.site
        ? `Move to ${targetResolved.label}. Device history stays with the device.`
        : "Remove from the site. Device history is preserved.";

  return (
    <PlaceModal
      title={currentPlacement?.site_id != null ? "Move device" : "Set location"}
      busy={busy}
      onClose={onClose}
    >
      <form onSubmit={handleSubmit}>
        <div>
          <strong>{device.name}</strong>
          <p className="quiet small">Current · {currentResolved?.label ?? "Unassigned"}</p>
        </div>

        <label className="plc-field">
          Site
          <select
            autoFocus
            aria-label="Site"
            value={siteValue}
            disabled={busy}
            onChange={(e) => handleSiteChange(e.target.value)}
          >
            <option value="">Unassigned</option>
            {catalog.sites.map((s) => (
              <option key={s.id} value={String(s.id)}>
                {/^Unassigned$/i.test(s.name) ? `Site · ${s.name}` : s.name}
              </option>
            ))}
          </select>
        </label>

        <label className="plc-field">
          Room
          <select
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

        <p className="quiet small" role="status">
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
            disabled={busy || needsRoomChoice || unchanged || !targetResolved}
          >
            {busy ? "Saving…" : "Save"}
          </button>
        </div>
      </form>
    </PlaceModal>
  );
}
