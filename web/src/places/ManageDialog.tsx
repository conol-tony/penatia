import { useEffect, useRef, useState, type FormEvent } from "react";
import { normalizeLocationName, type Catalog, type LocationChange } from "../locations";
import { placeDeleteLockReason, type ResolvedPlace } from "./placeModel";
import { PlaceIcon, PlaceModal } from "./ui";

type Step = "menu" | "rename" | "add_room" | "delete";

const BAD_CHARS_RE = /[\p{Cc}\u00a0\u00ad\u061c\u1680\u2000-\u200b\u200e\u200f\u2028-\u202f\u205f\u2060\u2066-\u2069\u3000\ufeff]/u;

export function ManageDialog({
  place,
  catalog,
  everOccupied,
  placementsLoading,
  placementsError,
  onRetryPlacements,
  busy,
  error,
  onSave,
  onClose,
}: {
  place: ResolvedPlace;
  catalog: Catalog & { can_manage: true };
  everOccupied: boolean | null;
  placementsLoading: boolean;
  placementsError: boolean;
  onRetryPlacements: () => void;
  busy: boolean;
  error: string;
  onSave: (
    change: LocationChange,
    expectedRevision: number,
    meta: { afterDeletePath?: string; createdRoomName?: string },
  ) => void;
  onClose: () => void;
}) {
  // Capture opening revision so concurrent edits cannot be silently overwritten (A4).
  const [openingRevision] = useState<number>(() => catalog.revision);
  const externallyChanged = catalog.revision !== openingRevision;

  const isRoom = place.room !== null;
  const site = place.site!;
  const room = place.room;
  const siteRooms = catalog.rooms.filter((r) => r.site_id === site.id);
  const lockReason = placeDeleteLockReason({ siteId: site.id, roomId: room ? room.id : null }, catalog);

  const [step, setStep] = useState<Step>("menu");
  const [nameInput, setNameInput] = useState(place.name);
  const [localError, setLocalError] = useState("");
  const [suppressFocusReturn, setSuppressFocusReturn] = useState(false);
  const renameBtnRef = useRef<HTMLButtonElement>(null);
  const addRoomBtnRef = useRef<HTMLButtonElement>(null);
  const deleteBtnRef = useRef<HTMLButtonElement>(null);
  const lastStepRef = useRef<Step>("menu");

  // Restore focus to the menu button when stepping back from a sub-step via Escape/Back.
  useEffect(() => {
    if (step === "menu" && lastStepRef.current !== "menu") {
      const target =
        lastStepRef.current === "rename"
          ? renameBtnRef.current
          : lastStepRef.current === "add_room"
            ? addRoomBtnRef.current
            : deleteBtnRef.current;
      target?.focus({ preventScroll: true });
    }
    lastStepRef.current = step;
  }, [step]);

  const handleClose = () => {
    if (busy) return;
    if (step !== "menu") {
      setLocalError("");
      setStep("menu");
      return;
    }
    onClose();
  };

  const validateName = (
    raw: string,
    duplicateAgainst: readonly { id: number; name: string }[],
    selfId?: number,
  ): string | null => {
    const normalized = normalizeLocationName(raw);
    if (!normalized) return "Enter a name.";
    if (BAD_CHARS_RE.test(raw) || Array.from(normalized).length > 64) {
      return "Use at most 64 characters, ordinary spaces and no control characters.";
    }
    const fold = (s: string) => s.replace(/[A-Z]/g, (c) => c.toLowerCase());
    if (duplicateAgainst.some((x) => x.id !== selfId && fold(x.name) === fold(normalized))) {
      return "That name is already in use. Choose another name.";
    }
    return null;
  };

  const handleRenameSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (externallyChanged) {
      setLocalError("Locations changed while this form was open. Close and reopen to review.");
      return;
    }
    const normalized = normalizeLocationName(nameInput);
    const problem = isRoom
      ? validateName(nameInput, siteRooms, room!.id)
      : validateName(nameInput, catalog.sites, site.id);
    if (problem) {
      setLocalError(problem);
      return;
    }
    if (normalized === place.name) {
      onClose();
      return;
    }
    setLocalError("");
    setSuppressFocusReturn(true);
    if (isRoom) onSave({ op: "rename_room", room_id: room!.id, name: normalized }, openingRevision, {});
    else onSave({ op: "rename_site", site_id: site.id, name: normalized }, openingRevision, {});
  };

  const handleAddRoomSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (externallyChanged) {
      setLocalError("Locations changed while this form was open. Close and reopen to review.");
      return;
    }
    const normalized = normalizeLocationName(nameInput);
    const problem = validateName(nameInput, siteRooms);
    if (problem) {
      setLocalError(problem);
      return;
    }
    setLocalError("");
    setSuppressFocusReturn(true);
    onSave({ op: "create_room", site_id: site.id, name: normalized }, openingRevision, {
      createdRoomName: normalized,
    });
  };

  const handleDeleteSubmit = (e: FormEvent) => {
    e.preventDefault();
    if (externallyChanged) {
      setLocalError("Locations changed while this form was open. Close and reopen to review.");
      return;
    }
    if (lockReason) {
      setLocalError(lockReason);
      return;
    }
    if (placementsLoading || placementsError || everOccupied === null) {
      setLocalError("Placement history must load before deleting.");
      return;
    }
    setLocalError("");
    setSuppressFocusReturn(true);
    if (isRoom) onSave({ op: "delete_room", room_id: room!.id }, openingRevision, { afterDeletePath: String(site.id) });
    else onSave({ op: "delete_site", site_id: site.id }, openingRevision, { afterDeletePath: "" });
  };

  const dialogTitle =
    step === "menu"
      ? `Manage ${isRoom ? "room" : "site"}`
      : step === "rename"
        ? `Rename ${isRoom ? "room" : "site"}`
        : step === "add_room"
          ? "New room"
          : `Delete ${isRoom ? "room" : "site"}`;

  const deleteBlockedByHistory = placementsLoading || placementsError || everOccupied === null;

  return (
    <PlaceModal title={dialogTitle} busy={busy} restoreFocus={!suppressFocusReturn} onClose={handleClose}>
      {step === "menu" && (
        <div className="plc-dialog-body">
          <p>
            <strong>{place.label}</strong>
          </p>
          {externallyChanged && (
            <p className="plc-err" role="alert">
              Locations changed while this dialog was open. Close and reopen to review the refreshed list.
            </p>
          )}
          <div className="plc-actions">
            {!isRoom && (
              <button
                ref={addRoomBtnRef}
                type="button"
                className="button"
                disabled={busy || externallyChanged}
                onClick={() => {
                  setLocalError("");
                  setNameInput("");
                  setStep("add_room");
                }}
              >
                <PlaceIcon name="plus" size={15} /> Add room
              </button>
            )}
            <button
              ref={renameBtnRef}
              type="button"
              className="button"
              autoFocus
              disabled={busy || externallyChanged}
              onClick={() => {
                setLocalError("");
                setNameInput(place.name);
                setStep("rename");
              }}
            >
              Rename
            </button>
            <button
              ref={deleteBtnRef}
              type="button"
              className="button location-delete"
              disabled={busy || externallyChanged || Boolean(lockReason)}
              aria-describedby="plc-lock-reason"
              onClick={() => {
                setLocalError("");
                setStep("delete");
              }}
            >
              Delete
            </button>
          </div>
          <p id="plc-lock-reason" className="quiet small">
            {lockReason || "Only empty places can be deleted."}
          </p>
        </div>
      )}

      {step === "rename" && (
        <form onSubmit={handleRenameSubmit}>
          <p className="quiet small">{place.label}</p>
          {externallyChanged && (
            <p className="plc-err" role="alert">
              Locations changed while this dialog was open. Close and reopen to review the refreshed list.
            </p>
          )}
          <label className="plc-field">
            {isRoom ? "Room name" : "Site name"}
            <input
              autoFocus
              required
              autoComplete="off"
              value={nameInput}
              disabled={busy || externallyChanged}
              onChange={(e) => {
                setLocalError("");
                setNameInput(e.target.value);
              }}
            />
          </label>
          <p className="quiet small">Up to 64 characters. Use ordinary spaces.</p>
          {(localError || error) && (
            <p className="plc-err" role="alert">
              {localError || error}
            </p>
          )}
          <div className="plc-dialog-actions">
            <button type="button" className="button" disabled={busy} onClick={() => setStep("menu")}>
              Back
            </button>
            <button type="submit" className="button button-primary" disabled={busy || externallyChanged}>
              {busy ? "Saving…" : "Save"}
            </button>
          </div>
        </form>
      )}

      {step === "add_room" && (
        <form onSubmit={handleAddRoomSubmit}>
          <p className="quiet small">Site · {site.name}</p>
          {externallyChanged && (
            <p className="plc-err" role="alert">
              Locations changed while this dialog was open. Close and reopen to review the refreshed list.
            </p>
          )}
          <label className="plc-field">
            Room name
            <input
              autoFocus
              required
              autoComplete="off"
              value={nameInput}
              disabled={busy || externallyChanged}
              onChange={(e) => {
                setLocalError("");
                setNameInput(e.target.value);
              }}
            />
          </label>
          <p className="quiet small">Up to 64 characters. Use ordinary spaces.</p>
          {(localError || error) && (
            <p className="plc-err" role="alert">
              {localError || error}
            </p>
          )}
          <div className="plc-dialog-actions">
            <button type="button" className="button" disabled={busy} onClick={() => setStep("menu")}>
              Back
            </button>
            <button type="submit" className="button button-primary" disabled={busy || externallyChanged}>
              {busy ? "Saving…" : "Create"}
            </button>
          </div>
        </form>
      )}

      {step === "delete" && (
        <form onSubmit={handleDeleteSubmit}>
          <p>
            Delete <strong>{place.label}</strong>? Only empty {isRoom ? "rooms" : "sites"} can be deleted.
          </p>
          {externallyChanged && (
            <p className="plc-err" role="alert">
              Locations changed while this dialog was open. Close and reopen to review the refreshed list.
            </p>
          )}
          {placementsLoading ? (
            <p className="quiet small" role="status">
              Checking placement history…
            </p>
          ) : placementsError || everOccupied === null ? (
            <div className="plc-box plc-between" role="alert">
              <span className="plc-err">Placement history could not be loaded.</span>
              <button type="button" className="plc-link-btn" onClick={onRetryPlacements}>
                Retry
              </button>
            </div>
          ) : everOccupied ? (
            <p className="plc-box" role="note">
              Devices were placed here before; their history stays with the devices.
            </p>
          ) : null}
          {(localError || error) && (
            <p className="plc-err" role="alert">
              {localError || error}
            </p>
          )}
          <div className="plc-dialog-actions">
            <button type="button" className="button" disabled={busy} onClick={() => setStep("menu")}>
              Back
            </button>
            <button
              type="submit"
              className="button location-delete"
              disabled={busy || externallyChanged || deleteBlockedByHistory}
            >
              {busy ? "Deleting…" : "Delete"}
            </button>
          </div>
        </form>
      )}
    </PlaceModal>
  );
}
