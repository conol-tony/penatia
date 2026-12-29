import { useState, type FormEvent } from "react";
import type { Device } from "../api";
import type { Catalog } from "../locations";
import { placementPathOf, resolvePlace, type PlaceManyEntry } from "./placeModel";
import { PlaceDestinationSelect, PlaceModal } from "./ui";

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
    expectedRevision: number,
  ) => void;
  onClose: () => void;
}) {
  // Capture the opening revision & placement so concurrent background polls cannot silently overwrite another edit (A4).
  const [openingRevision] = useState<number>(() => catalog.revision);
  const [openingPlacement] = useState(() => catalog.placements.find((p) => p.device_id === device.id));
  const currentPlacement = catalog.placements.find((p) => p.device_id === device.id);
  const currentPath = placementPathOf(currentPlacement);
  const openingPath = placementPathOf(openingPlacement);
  const currentResolved = currentPath ? resolvePlace(catalog, currentPath) : null;
  const externallyChanged = catalog.revision !== openingRevision && currentPath !== openingPath;

  const [siteValue, setSiteValue] = useState<string>(
    openingPlacement?.site_id != null ? String(openingPlacement.site_id) : "",
  );
  const [roomValue, setRoomValue] = useState<string>(
    openingPlacement?.site_id != null
      ? openingPlacement.room_id != null
        ? String(openingPlacement.room_id)
        : ""
      : "",
  );
  const [localError, setLocalError] = useState("");

  const selectedSiteId = siteValue ? Number(siteValue) : null;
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
  const unchanged = Boolean(targetPath && currentPath !== null && targetPath === currentPath);

  const handleSiteChange = (nextSite: string) => {
    setLocalError("");
    setSiteValue(nextSite);
    if (!nextSite) {
      setRoomValue("");
      return;
    }
    const nextSiteNum = Number(nextSite);
    if (nextSiteNum === currentPlacement?.site_id) {
      setRoomValue(currentPlacement.room_id != null ? String(currentPlacement.room_id) : "");
    } else {
      setRoomValue("?");
    }
  };

  const handleSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (externallyChanged) {
      setLocalError("Locations changed while this form was open. Close and reopen to move this device.");
      return;
    }
    if (currentPath === null) {
      setLocalError("Placement is still pending. Try again once locations refresh.");
      return;
    }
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
    onSubmit([entry], targetResolved.label, targetResolved.path, [device.name], openingRevision);
  };

  const hintText = externallyChanged
    ? `Locations changed while this form was open (now in ${currentResolved?.label ?? "Unassigned"}). Close and reopen before saving.`
    : needsRoomChoice
      ? "Choose a room or select No room for site-only placement."
      : unchanged
        ? "Choose a different place to move this device."
        : targetResolved?.site
          ? `Move to ${targetResolved.label}. Device history stays with the device.`
          : "Remove from the site. Device history is preserved.";

  return (
    <PlaceModal
      title={openingPlacement?.site_id != null ? "Move device" : "Set location"}
      busy={busy}
      onClose={onClose}
    >
      <form onSubmit={handleSubmit}>
        <div>
          <strong>{device.name}</strong>
          <p className="quiet small">Current · {currentResolved?.label ?? "Location pending"}</p>
        </div>

        <PlaceDestinationSelect
          catalog={catalog}
          siteValue={siteValue}
          roomValue={roomValue}
          autoFocusField="site"
          busy={busy || externallyChanged}
          onSiteChange={handleSiteChange}
          onRoomChange={(nextRoom) => {
            setLocalError("");
            setRoomValue(nextRoom);
          }}
        />

        <p className={externallyChanged ? "plc-err" : "quiet small"} role="status">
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
            disabled={busy || externallyChanged || currentPath === null || needsRoomChoice || unchanged || !targetResolved}
          >
            {busy ? "Saving…" : "Save"}
          </button>
        </div>
      </form>
    </PlaceModal>
  );
}
