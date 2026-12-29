import { useEffect, useMemo, useRef, useState } from "react";
import type { Device } from "../api";
import type { Catalog } from "../locations";
import { searchPlacesAndDevices, type FindEntry } from "./placeModel";
import type { PlaceViewQuery } from "./routes";
import { deviceHash, placeHash } from "./routes";
import { PlaceIcon, PlaceModal, plural } from "./ui";
import { isHost } from "../host";

export function FindDialog({
  catalog,
  devices,
  view,
  onClose,
}: {
  catalog: Catalog;
  devices: readonly Device[];
  view: PlaceViewQuery;
  onClose: () => void;
}) {
  const [query, setQuery] = useState("");
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    inputRef.current?.focus({ preventScroll: true });
  }, []);

  const results = useMemo(
    () =>
      searchPlacesAndDevices(
        query,
        catalog,
        devices,
        (id) => deviceHash(id, view, true),
        (path) => placeHash(path, view),
      ),
    [query, catalog, devices, view],
  );

  const totalMatches = results.direct.length + results.indirect.length;

  const renderEntry = (entry: FindEntry) => {
    if (entry.kind === "place") {
      const p = entry.place;
      const kindLabel = p.room
        ? "Room"
        : p.direct
          ? "Without a room"
          : p.site
            ? "Site"
            : "No site";
      return (
        <a key={`p:${p.path}`} className="plc-found-link" href={entry.href} onClick={onClose}>
          <PlaceIcon name={p.room ? "door" : p.site ? "home" : "pending"} size={17} />
          <span>
            <span>{p.label}</span>
            <small>
              {kindLabel} · {plural(p.deviceIds.length, "device")}
            </small>
          </span>
          <PlaceIcon name="next" size={16} className="plc-found-end" />
        </a>
      );
    }
    return (
      <a key={`d:${entry.device.id}`} className="plc-found-link" href={entry.href} onClick={onClose}>
        <PlaceIcon name={isHost(entry.device) ? "devices" : "climate"} size={17} />
        <span>
          <span>{entry.device.name}</span>
          <small>{entry.placeLabel}</small>
        </span>
        <PlaceIcon name="next" size={16} className="plc-found-end" />
      </a>
    );
  };

  return (
    <PlaceModal title="Find a place or device" onClose={onClose}>
      <div className="plc-dialog-body">
        <input
          ref={inputRef}
          type="search"
          className="plc-finder-input"
          placeholder="Search sites, rooms or devices"
          aria-label="Search sites, rooms or devices"
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          onKeyDown={(e) => {
            // L2: close on a single Escape even when the search input has text.
            if (e.key === "Escape" && !e.nativeEvent.isComposing) {
              e.preventDefault();
              e.stopPropagation();
              onClose();
              return;
            }
            if (e.key === "Enter" && results.enterHref) {
              e.preventDefault();
              onClose();
              window.location.hash = results.enterHref;
            }
          }}
        />
        <span className="visually-hidden" role="status" aria-live="polite">
          {totalMatches} {totalMatches === 1 ? "match" : "matches"}
        </span>
        <div>
          {results.direct.length > 0 && (
            <div className="plc-found-group">
              <h3>{query.trim() ? "Direct matches" : "Places and devices"}</h3>
              {results.direct.map(renderEntry)}
            </div>
          )}
          {results.indirect.length > 0 && (
            <div className="plc-found-group">
              <h3>Related matches</h3>
              {results.indirect.map(renderEntry)}
            </div>
          )}
          {totalMatches === 0 && (
            <div className="empty">
              <p className="quiet">No matches. Try a shorter name.</p>
            </div>
          )}
        </div>
      </div>
    </PlaceModal>
  );
}
