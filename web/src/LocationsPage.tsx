import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useLayoutEffect,
  useMemo,
  useReducer,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { api, ApiError, type Device } from "./api";
import {
  canEditLocations,
  describeEvent,
  draftTargetMissing,
  formatLocationProblem,
  initialLocationState,
  locationIndex,
  normalizeLocationName,
  reduceLocationState,
  roomLabel,
  type Catalog,
  type LocationAction,
  type LocationChange,
  type LocationClientState,
  type LocationDraft,
  type LocationEditor,
  type LocationErrorInfo,
  type LocationEvent,
  type LocationIndex,
  type Room,
  type Site,
} from "./locations";
import "./locations.css";

interface LocationsState {
  catalog?: Catalog;
  index: LocationIndex;
  edit: (editor: LocationEditor) => void;
  canEdit: boolean;
  refreshing: boolean;
  revalidatingAccess: boolean;
  error?: LocationErrorInfo;
  staleRefreshError?: LocationErrorInfo;
  reload: () => void;
  auditForbidden: () => void;
}

const Context = createContext<LocationsState | null>(null);
export function useLocations() {
  return useContext(Context)!;
}

function toLocationError(error: unknown): LocationErrorInfo {
  if (error instanceof ApiError) {
    return { status: error.status, code: error.code, message: error.message, details: error.details };
  }
  return { status: 0, message: error instanceof Error ? error.message : "Locations could not be loaded." };
}

function focusElement(el: HTMLElement | null): boolean {
  if (!el || !el.isConnected || el.hasAttribute("disabled")) return false;
  el.focus();
  return document.activeElement === el;
}

function focusMainHeading(): boolean {
  const heading = document.querySelector<HTMLElement>("main h1");
  if (!heading) return false;
  if (!heading.hasAttribute("tabindex")) heading.setAttribute("tabindex", "-1");
  heading.focus();
  return document.activeElement === heading;
}

export function LocationProvider({
  token,
  devices,
  onUnauthorized,
  children,
}: {
  token: string;
  devices: Device[] | undefined;
  onUnauthorized: () => void;
  children: ReactNode;
}) {
  const [state, dispatch] = useReducer(reduceLocationState, undefined, initialLocationState);
  const stateRef = useRef<LocationClientState>(state);
  stateRef.current = state;

  const apply = useCallback((action: LocationAction): LocationClientState => {
    const next = reduceLocationState(stateRef.current, action);
    stateRef.current = next;
    dispatch(action);
    return next;
  }, []);

  const devicesReadyRef = useRef(devices !== undefined);
  devicesReadyRef.current = devices !== undefined;
  const inFlightRef = useRef<{ controller: AbortController; epoch: number } | null>(null);
  const openerRef = useRef<HTMLElement | null>(null);
  const fallbackContainerRef = useRef<HTMLElement | null>(null);
  const pendingFocusRestoreRef = useRef(false);
  const noticeRef = useRef<HTMLDivElement | null>(null);
  const dismissBtnRef = useRef<HTMLButtonElement | null>(null);
  const lastFocusedNoticeSeqRef = useRef(0);
  const prevDraftRef = useRef<LocationDraft | undefined>(undefined);

  const abortFetch = useCallback(() => {
    inFlightRef.current?.controller.abort();
    inFlightRef.current = null;
  }, []);

  const startFetch = useCallback(
    (epoch: number, force: boolean) => {
      if (!devicesReadyRef.current) return;
      if (!force && stateRef.current.blockedError) return;
      const existing = inFlightRef.current;
      if (existing) {
        if (!force && existing.epoch === epoch) return;
        existing.controller.abort();
      }
      const controller = new AbortController();
      inFlightRef.current = { controller, epoch };
      api
        .locations(token, controller.signal)
        .then((catalog) => {
          if (controller.signal.aborted) return;
          apply({ type: "poll_ok", catalog, epoch });
        })
        .catch((error) => {
          if (controller.signal.aborted) return;
          if (error instanceof ApiError && error.status === 401) onUnauthorized();
          apply({ type: "poll_error", error: toLocationError(error), epoch });
        })
        .finally(() => {
          if (inFlightRef.current?.controller === controller) {
            inFlightRef.current = null;
          }
        });
    },
    [token, onUnauthorized, apply],
  );

  // Abort any in-flight request on unmount.
  useEffect(() => {
    return () => {
      inFlightRef.current?.controller.abort();
      inFlightRef.current = null;
    };
  }, []);

  // Poll every 30 s while visible and refresh when returning to the tab.
  useEffect(() => {
    const tick = () => {
      if (!document.hidden) startFetch(stateRef.current.fetchEpoch, false);
    };
    const timer = window.setInterval(tick, 30_000);
    document.addEventListener("visibilitychange", tick);
    return () => {
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", tick);
    };
  }, [startFetch]);

  // Refresh in the background when the device list arrives or membership changes,
  // without discarding the current catalog or any open dialog draft.
  const membership = devices ? devices.map((d) => d.id).join(",") : null;
  const lastMembershipRef = useRef<string | null>(null);
  useEffect(() => {
    if (membership === null) return;
    if (lastMembershipRef.current === membership) return;
    lastMembershipRef.current = membership;
    startFetch(stateRef.current.fetchEpoch, !stateRef.current.blockedError);
  }, [membership, startFetch]);

  useEffect(() => {
    const onHash = () => apply({ type: "route_change" });
    window.addEventListener("hashchange", onHash);
    return () => window.removeEventListener("hashchange", onHash);
  }, [apply]);

  const restoreOriginFocus = useCallback(() => {
    if (focusElement(openerRef.current)) {
      pendingFocusRestoreRef.current = false;
      return;
    }
    if (stateRef.current.refreshingAfterWrite || stateRef.current.revalidatingAccess) {
      pendingFocusRestoreRef.current = true;
      focusMainHeading();
      return;
    }
    const container = fallbackContainerRef.current;
    if (container && container.isConnected) {
      const nearbyButton = container.querySelector<HTMLElement>("button:not([disabled])");
      if (focusElement(nearbyButton)) {
        pendingFocusRestoreRef.current = false;
        return;
      }
      const nearbyHeading = container.querySelector<HTMLElement>("h2, h3");
      if (nearbyHeading) {
        if (!nearbyHeading.hasAttribute("tabindex")) nearbyHeading.setAttribute("tabindex", "-1");
        if (focusElement(nearbyHeading)) {
          pendingFocusRestoreRef.current = false;
          return;
        }
      }
    }
    pendingFocusRestoreRef.current = false;
    focusMainHeading();
  }, []);

  // Keep alerts visible in the viewport and move keyboard focus to the Dismiss control.
  useEffect(() => {
    if (state.notice && state.noticeSeq > lastFocusedNoticeSeqRef.current) {
      lastFocusedNoticeSeqRef.current = state.noticeSeq;
      pendingFocusRestoreRef.current = false;
      noticeRef.current?.scrollIntoView({ block: "nearest" });
      if (!focusElement(dismissBtnRef.current)) {
        noticeRef.current?.focus();
      }
    }
  }, [state.notice, state.noticeSeq]);

  // Restore focus when a dialog closes without raising a top-level alert.
  useEffect(() => {
    const hadDraft = prevDraftRef.current !== undefined;
    prevDraftRef.current = state.draft;
    if (hadDraft && !state.draft && !state.notice) {
      restoreOriginFocus();
    }
  }, [state.draft, state.notice, restoreOriginFocus]);

  // Once post-write refresh finishes, restore focus to the opener (or nearby fallback)
  // if focus was held on the heading/body while buttons were disabled.
  useEffect(() => {
    if (
      pendingFocusRestoreRef.current &&
      !state.refreshingAfterWrite &&
      !state.revalidatingAccess &&
      !state.draft &&
      !state.notice
    ) {
      restoreOriginFocus();
    }
  }, [state.refreshingAfterWrite, state.revalidatingAccess, state.draft, state.notice, restoreOriginFocus]);

  const reload = useCallback(() => {
    const next = apply({ type: "reload" });
    startFetch(next.fetchEpoch, true);
  }, [apply, startFetch]);

  const auditForbidden = useCallback(() => {
    const next = apply({ type: "audit_forbidden" });
    startFetch(next.fetchEpoch, true);
  }, [apply, startFetch]);

  const edit = useCallback(
    (editor: LocationEditor) => {
      if (!canEditLocations(stateRef.current)) return;
      const active = document.activeElement instanceof HTMLElement ? document.activeElement : null;
      openerRef.current = active;
      fallbackContainerRef.current = (active?.closest(".location-site, section.panel") as HTMLElement | null) ?? null;
      apply({ type: "open", editor });
    },
    [apply],
  );

  const closeDraft = useCallback(() => {
    apply({ type: "close" });
  }, [apply]);

  const dismissNotice = useCallback(() => {
    apply({ type: "dismiss_notice" });
    queueMicrotask(() => restoreOriginFocus());
  }, [apply, restoreOriginFocus]);

  const save = useCallback(
    async (change: LocationChange) => {
      const current = stateRef.current;
      if (!current.draft || current.busy || !current.catalog?.can_manage || current.revalidatingAccess) return;
      const revision = current.draft.snapshot.revision;
      apply({ type: "submit_start" });
      try {
        // The revision belongs to the form the user saw, even if a poll
        // completed in the meantime. Never replay a write on a newer revision.
        const res = await api.changeLocation(token, revision, change);
        const next = apply({ type: "submit_ok", revision: res.revision, changed: res.changed });
        startFetch(next.fetchEpoch, true);
      } catch (e) {
        if (e instanceof ApiError && e.status === 401) onUnauthorized();
        const next = apply({ type: "submit_error", error: toLocationError(e) });
        if (next.revalidatingAccess || next.refreshingAfterWrite) {
          startFetch(next.fetchEpoch, true);
        } else if (next.blockedError || (e instanceof ApiError && e.status === 401)) {
          abortFetch();
        }
      }
    },
    [token, onUnauthorized, apply, startFetch, abortFetch],
  );

  const catalog = state.catalog;
  const index = useMemo<LocationIndex>(() => (catalog ? locationIndex(catalog) : new Map()), [catalog]);
  const canEdit = canEditLocations(state);

  const contextValue = useMemo<LocationsState>(
    () => ({
      catalog,
      index,
      edit,
      canEdit,
      refreshing: state.refreshingAfterWrite,
      revalidatingAccess: state.revalidatingAccess,
      error: state.pollError,
      staleRefreshError: state.staleRefreshError,
      reload,
      auditForbidden,
    }),
    [
      catalog,
      index,
      edit,
      canEdit,
      state.refreshingAfterWrite,
      state.revalidatingAccess,
      state.pollError,
      state.staleRefreshError,
      reload,
      auditForbidden,
    ],
  );

  return (
    <Context.Provider value={contextValue}>
      {state.notice && (
        <div ref={noticeRef} tabIndex={-1} className="notice notice-problem location-notice" role="alert">
          <span>{state.notice}</span>
          <button ref={dismissBtnRef} type="button" className="button button-quiet" onClick={dismissNotice}>
            Dismiss
          </button>
        </div>
      )}
      {catalog && (state.staleRefreshError || state.refreshingAfterWrite) && (
        <div className="notice location-refresh-hint" role="status">
          <span>
            {state.staleRefreshError
              ? state.refreshingAfterWrite
                ? "Locations could not be refreshed after your last change. Displayed placements and filters still show the previous snapshot until refreshed."
                : "Locations could not be refreshed. Showing last known data."
              : "Refreshing locations… Displayed placements and filters reflect the previous snapshot until updated."}
          </span>
          {state.staleRefreshError && (
            <button type="button" className="button button-quiet" onClick={reload}>
              Retry
            </button>
          )}
        </div>
      )}
      {children}
      {state.draft && catalog?.can_manage && (
        <LocationDialog
          draft={state.draft}
          targetMissing={draftTargetMissing(state.draft, catalog)}
          busy={state.busy}
          error={state.dialogError}
          save={save}
          close={closeDraft}
        />
      )}
    </Context.Provider>
  );
}

function LocationDialog({
  draft,
  targetMissing,
  busy,
  error,
  save,
  close,
}: {
  draft: LocationDraft;
  targetMissing: boolean;
  busy: boolean;
  error: string;
  save: (change: LocationChange) => void;
  close: () => void;
}) {
  const { editor, snapshot } = draft;
  const ref = useRef<HTMLDialogElement>(null);
  useLayoutEffect(() => {
    const el = ref.current!;
    if (!el.open) el.showModal();
    return () => {
      if (el.open) el.close();
    };
  }, []);

  const handleClose = () => {
    if (busy) return;
    if (ref.current?.open) ref.current.close();
    close();
  };

  const placement = editor.op === "place" ? snapshot.placements.find((p) => p.device_id === editor.device.id) : undefined;
  const [siteId, setSite] = useState(placement?.site_id ?? null);
  const [roomId, setRoom] = useState(placement?.room_id ?? null);
  const initial = "site" in editor ? editor.site.name : "room" in editor ? editor.room.name : "";
  const roomFullLabel = "room" in editor ? roomLabel(editor.room, snapshot.sites) : "";
  const [name, setName] = useState(editor.op.startsWith("rename") ? initial : "");
  const normalized = normalizeLocationName(name);
  const tooLong = Array.from(normalized).length > 64;
  const deleting = editor.op === "delete_site" || editor.op === "delete_room";
  const placing = editor.op === "place";
  const title = {
    create_site: "New site",
    rename_site: "Rename site",
    delete_site: "Delete site",
    create_room: "New room",
    rename_room: "Rename room",
    delete_room: "Delete room",
    place: "Set location",
  }[editor.op];
  const rooms = snapshot.rooms.filter((r) => r.site_id === siteId);

  function submit() {
    switch (editor.op) {
      case "create_site":
        return save({ op: editor.op, name: normalized });
      case "rename_site":
      case "create_room":
        return save({ op: editor.op, site_id: editor.site.id, name: normalized });
      case "delete_site":
        return save({ op: editor.op, site_id: editor.site.id });
      case "rename_room":
        return save({ op: editor.op, room_id: editor.room.id, name: normalized });
      case "delete_room":
        return save({ op: editor.op, room_id: editor.room.id });
      case "place":
        return save({ op: editor.op, device_id: editor.device.id, site_id: siteId, room_id: roomId });
    }
  }

  return (
    <dialog
      ref={ref}
      className="panel location-dialog"
      aria-labelledby="location-title"
      onCancel={(e) => {
        e.preventDefault();
        handleClose();
      }}
    >
      <form
        onSubmit={(e) => {
          e.preventDefault();
          submit();
        }}
      >
        <h2 id="location-title">{title}</h2>
        {placing ? (
          <>
            <p>{editor.device.name}</p>
            <label>
              Site
              <select
                autoFocus
                value={siteId ?? ""}
                onChange={(e) => {
                  setSite(Number(e.target.value) || null);
                  setRoom(null);
                }}
              >
                <option value="">Unassigned</option>
                {snapshot.sites.map((s) => (
                  <option value={s.id} key={s.id}>
                    {s.name}
                  </option>
                ))}
              </select>
            </label>
            <label>
              Room
              <select value={roomId ?? ""} disabled={!rooms.length} onChange={(e) => setRoom(Number(e.target.value) || null)}>
                <option value="">No room</option>
                {rooms.map((r) => (
                  <option value={r.id} key={r.id}>
                    {r.name}
                  </option>
                ))}
              </select>
            </label>
          </>
        ) : deleting ? (
          <p>
            Delete <strong>{editor.op === "delete_room" ? roomFullLabel : initial}</strong>?{" "}
            {editor.op === "delete_room" ? "Only empty rooms can be deleted." : "Only empty sites can be deleted."}
          </p>
        ) : (
          <>
            {editor.op === "create_room" && <p className="quiet">{editor.site.name}</p>}
            {editor.op === "rename_room" && <p className="quiet">{roomFullLabel}</p>}
            <label>
              {editor.op.endsWith("_site") ? "Site name" : "Room name"}
              <input
                autoFocus
                required
                value={name}
                onChange={(e) => setName(e.target.value)}
                autoComplete="off"
                aria-invalid={tooLong || undefined}
                aria-describedby={tooLong ? "location-name-limit" : undefined}
              />
            </label>
            {tooLong && (
              <span id="location-name-limit" className="alert-text" role="alert">
                Use at most 64 characters.
              </span>
            )}
          </>
        )}
        {targetMissing && (
          <p className="quiet small" role="status">
            This location was removed in a recent update.
          </p>
        )}
        {error && (
          <p className="notice notice-problem" role="alert">
            {error}
          </p>
        )}
        <div className="location-actions">
          <button type="button" className="button" onClick={handleClose} disabled={busy}>
            Cancel
          </button>
          <button
            type="submit"
            className={`button ${deleting ? "location-delete" : "button-primary"}`}
            disabled={busy || (!placing && !deleting && (!normalized || tooLong))}
          >
            {busy ? "Saving…" : deleting ? "Delete" : editor.op.startsWith("create") ? "Create" : "Save"}
          </button>
        </div>
      </form>
    </dialog>
  );
}

export function DeviceLocation({ device, compact = false }: { device: Device; compact?: boolean }) {
  const { catalog, index, edit, canEdit, refreshing, staleRefreshError } = useLocations();
  if (!catalog) return null;
  const location = index.get(device.id);
  if (compact) return location ? <p className="location-path">{location.label}</p> : null;
  return (
    <div className="device-location">
      <span className="location-path">{location?.label ?? "Location pending"}</span>
      {refreshing && (
        <span className="quiet small" role="status">
          {staleRefreshError ? "· Previous location (refresh failed)" : "· Refreshing…"}
        </span>
      )}
      {catalog.can_manage &&
        location &&
        (catalog.sites.length ? (
          <button
            type="button"
            className="button button-quiet"
            disabled={!canEdit}
            onClick={() => edit({ op: "place", device })}
          >
            Set location
          </button>
        ) : (
          <a href="#/locations">Create a site</a>
        ))}
    </div>
  );
}

function Audit({
  token,
  devices,
  onUnauthorized,
  onForbidden,
}: {
  token: string;
  devices: Device[];
  onUnauthorized: () => void;
  onForbidden: () => void;
}) {
  const [events, setEvents] = useState<LocationEvent[]>();
  const [error, setError] = useState("");
  const [nonce, setNonce] = useState(0);
  useEffect(() => {
    const controller = new AbortController();
    setEvents(undefined);
    setError("");
    api
      .locationAudit(token, controller.signal)
      .then((data) => {
        if (!controller.signal.aborted) setEvents(data.events);
      })
      .catch((e) => {
        if (controller.signal.aborted) return;
        if (e instanceof ApiError && e.status === 401) onUnauthorized();
        else if (e instanceof ApiError && e.status === 403) onForbidden();
        else setError(formatLocationProblem(toLocationError(e)));
      });
    return () => controller.abort();
  }, [token, nonce, onUnauthorized, onForbidden]);
  return (
    <section className="panel">
      <header className="panel-head">
        <div>
          <h2>Location audit</h2>
          <p className="quiet">Latest 100 changes and denied requests</p>
        </div>
        <button type="button" className="button button-quiet" onClick={() => setNonce((n) => n + 1)}>
          Refresh
        </button>
      </header>
      {error ? (
        <p role="alert">{error}</p>
      ) : !events ? (
        <p>Loading activity…</p>
      ) : !events.length ? (
        <p className="quiet">No location activity yet.</p>
      ) : (
        <ul className="location-list">
          {events.map((event) => (
            <li className="location-row" key={event.seq}>
              <div>
                <p>{describeEvent(event, devices)}</p>
                <p className="quiet small">
                  {event.principal} · <time dateTime={new Date(event.at).toISOString()}>{new Date(event.at).toLocaleString()}</time>
                </p>
              </div>
              <span className="quiet small">{event.revision === null ? "Denied" : `Revision ${event.revision}`}</span>
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}

export function LocationsPage({
  token,
  devices,
  onUnauthorized,
}: {
  token: string;
  devices: Device[];
  onUnauthorized: () => void;
}) {
  const { catalog, edit, canEdit, refreshing, revalidatingAccess, index, error, reload, auditForbidden } = useLocations();
  const [audit, setAudit] = useState(false);

  // Immediately close audit view if admin access disappears or is being revalidated.
  useEffect(() => {
    if (!catalog?.can_manage || revalidatingAccess) setAudit(false);
  }, [catalog?.can_manage, revalidatingAccess]);

  const handleAuditForbidden = useCallback(() => {
    setAudit(false);
    auditForbidden();
  }, [auditForbidden]);

  if (!catalog) {
    return (
      <section className="panel">
        <h1 tabIndex={-1}>Locations</h1>
        {revalidatingAccess ? (
          <p role="status">Checking location permissions…</p>
        ) : error ? (
          <>
            <p role="alert">{formatLocationProblem(error)}</p>
            <button type="button" className="button" onClick={reload}>
              Retry
            </button>
          </>
        ) : (
          <p>Loading locations…</p>
        )}
      </section>
    );
  }

  const { sites, rooms, placements, can_manage: manage } = catalog;
  const showAudit = manage && audit;
  const siteActions = (site: Site) => {
    if (!manage) return null;
    return (
      <div className="location-actions">
        <button
          type="button"
          className="button button-quiet"
          aria-label={`Rename ${site.name}`}
          disabled={!canEdit}
          onClick={() => edit({ op: "rename_site", site })}
        >
          Rename
        </button>
        <button
          type="button"
          className="button button-quiet location-remove"
          aria-label={`Delete ${site.name}`}
          disabled={!canEdit}
          onClick={() => edit({ op: "delete_site", site })}
        >
          Delete
        </button>
      </div>
    );
  };
  const roomActions = (site: Site, room: Room) => {
    if (!manage) return null;
    const label = `${site.name} / ${room.name}`;
    return (
      <div className="location-actions">
        <button
          type="button"
          className="button button-quiet"
          aria-label={`Rename ${label}`}
          disabled={!canEdit}
          onClick={() => edit({ op: "rename_room", room })}
        >
          Rename
        </button>
        <button
          type="button"
          className="button button-quiet location-remove"
          aria-label={`Delete ${label}`}
          disabled={!canEdit}
          onClick={() => edit({ op: "delete_room", room })}
        >
          Delete
        </button>
      </div>
    );
  };

  return (
    <>
      <header className="page-title">
        <div>
          <h1 tabIndex={-1}>Locations</h1>
          <p className="quiet">
            {sites.length} {sites.length === 1 ? "site" : "sites"} · {rooms.length} {rooms.length === 1 ? "room" : "rooms"}
            {!manage && " · Read only"}
            {refreshing && <span role="status"> · Refreshing…</span>}
          </p>
        </div>
        {manage && (
          <div className="location-actions">
            <button type="button" className="button" aria-pressed={showAudit} onClick={() => setAudit(!audit)}>
              {showAudit ? "Sites and rooms" : "View audit"}
            </button>
            {!showAudit && (
              <button
                type="button"
                className="button button-primary"
                disabled={!canEdit}
                onClick={() => edit({ op: "create_site" })}
              >
                New site
              </button>
            )}
          </div>
        )}
      </header>
      {showAudit ? (
        <Audit token={token} devices={devices} onUnauthorized={onUnauthorized} onForbidden={handleAuditForbidden} />
      ) : (
        <div className="stack">
          {!sites.length && (
            <section className="panel">
              <h2>No sites yet</h2>
              <p className="quiet">
                {manage
                  ? "Create a site, then add rooms or assign devices directly to the site."
                  : "No sites are visible to you."}
              </p>
            </section>
          )}
          {sites.map((site) => {
            const children = rooms.filter((r) => r.site_id === site.id);
            const assigned = placements.filter((p) => p.site_id === site.id);
            return (
              <section className="panel location-site" key={site.id}>
                <header className="panel-head">
                  <div>
                    <h2 tabIndex={-1}>{site.name}</h2>
                    <p className="quiet">{deviceCount(assigned.length)}</p>
                  </div>
                  {siteActions(site)}
                </header>
                {children.map((room) => (
                  <div className="location-row" key={room.id}>
                    <div>
                      <strong>{room.name}</strong>
                      <p className="quiet small">{deviceCount(assigned.filter((p) => p.room_id === room.id).length)}</p>
                    </div>
                    {roomActions(site, room)}
                  </div>
                ))}
                {manage && (
                  <button
                    type="button"
                    className="button"
                    aria-label={`Add room to ${site.name}`}
                    disabled={!canEdit}
                    onClick={() => edit({ op: "create_room", site })}
                  >
                    Add room
                  </button>
                )}
              </section>
            );
          })}
          <section className="panel">
            <header className="panel-head">
              <h2>Device locations</h2>
            </header>
            {devices.map((device) => (
              <div key={device.id} className="location-row">
                <div>
                  <a href={`#/devices/${device.id}`}>{device.name}</a>
                  <p className="quiet small">{index.get(device.id)?.label ?? "Location pending"}</p>
                </div>
                {manage && sites.length > 0 && index.has(device.id) && (
                  <button
                    type="button"
                    className="button button-quiet"
                    aria-label={`Set location for ${device.name}`}
                    disabled={!canEdit}
                    onClick={() => edit({ op: "place", device })}
                  >
                    Set location
                  </button>
                )}
              </div>
            ))}
            {!devices.length && <p className="quiet">No devices yet.</p>}
          </section>
        </div>
      )}
    </>
  );
}

function deviceCount(n: number) {
  return `${n} ${n === 1 ? "device" : "devices"}`;
}
