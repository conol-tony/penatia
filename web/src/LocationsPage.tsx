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
import type { HostHealth } from "./host";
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
import {
  catalogVersionKey,
  placeDeleteLockReason,
  placementPathOf,
  resolvePlace,
  type DeviceMeasurementsResponse,
  type PlaceManyEntry,
  type PlacePlacementsResponse,
} from "./places/placeModel";
import {
  auditLocationsHash,
  DEFAULT_VIEW_QUERY,
  deviceHash,
  locationsIndexHash,
  manageLocationsHash,
  placeHash,
  type AppRoute,
  type PlaceViewQuery,
} from "./places/routes";
import { MoveDialog } from "./places/MoveDialog";
import { PlaceIndex } from "./places/PlaceIndex";
import { PlacePage } from "./places/PlacePage";
import {
  formatAuditTime,
  formatPlacedAt,
  MoveUndoBanner,
  PlaceIcon,
  plural,
  StatusBadge,
  type UndoMoveState,
} from "./places/ui";
import "./locations.css";
import "./places/places.css";

interface LocationsState {
  catalog?: Catalog;
  index: LocationIndex;
  edit: (editor: LocationEditor) => void;
  canEdit: boolean;
  refreshing: boolean;
  revalidatingAccess: boolean;
  error?: LocationErrorInfo;
  staleRefreshError?: LocationErrorInfo;
  notice?: string;
  noticeSeq: number;
  dismissNotice: () => void;
  restoredMessage: string;
  dismissRestored: () => void;
  reload: () => void;
  auditForbidden: () => void;
  busy: boolean;
  dialogError: string;
  clearDialogError: () => void;
  rememberedTraces: Record<string, string>;
  setRememberedTrace: (placePath: string, key: string) => void;
  requestFocusHeading: () => void;
  consumeFocusHeading: () => boolean;
  undo: UndoMoveState | null;
  refreshKey: number;
  moveMany: (
    placements: PlaceManyEntry[],
    destinationLabel: string,
    destinationPath: string,
    deviceNames: string[],
    expectedRevision?: number,
  ) => Promise<{ ok: boolean; conflict?: boolean }>;
  undoMove: () => Promise<void>;
  dismissUndo: () => void;
  saveCatalogChange: (
    change: LocationChange,
    expectedRevision?: number,
  ) => Promise<{ ok: boolean; conflict?: boolean; id?: number }>;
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

  const [undo, setUndo] = useState<UndoMoveState | null>(null);
  const undoSeqRef = useRef(0);
  const [restoredMessage, setRestoredMessage] = useState("");
  const [refreshKey, setRefreshKey] = useState(0);
  const [actionBusy, setActionBusy] = useState(false);
  const [actionError, setActionError] = useState("");
  const [rememberedTraces, setRememberedTraces] = useState<Record<string, string>>({});
  const pendingHeadingFocusRef = useRef(false);

  const setRememberedTrace = useCallback((placePath: string, key: string) => {
    setRememberedTraces((prev) => (prev[placePath] === key ? prev : { ...prev, [placePath]: key }));
  }, []);

  const clearDialogError = useCallback(() => {
    setActionError("");
  }, []);

  const requestFocusHeading = useCallback(() => {
    pendingHeadingFocusRef.current = true;
  }, []);

  const consumeFocusHeading = useCallback(() => {
    if (!pendingHeadingFocusRef.current) return false;
    pendingHeadingFocusRef.current = false;
    return true;
  }, []);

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
          const next = apply({ type: "poll_ok", catalog, epoch });
          // Clear Undo if catalog loses manage access or advances past undo.revision.
          setUndo((cur) => {
            if (!cur) return null;
            if (!next.catalog?.can_manage) return null;
            if (!next.refreshingAfterWrite && next.catalog.revision !== cur.revision) return null;
            return cur;
          });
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

  useEffect(() => {
    return () => {
      inFlightRef.current?.controller.abort();
      inFlightRef.current = null;
    };
  }, []);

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

  const membership = devices ? devices.map((d) => d.id).join(",") : null;
  const lastMembershipRef = useRef<string | null>(null);
  useEffect(() => {
    if (membership === null) return;
    if (lastMembershipRef.current === membership) return;
    lastMembershipRef.current = membership;
    startFetch(stateRef.current.fetchEpoch, !stateRef.current.blockedError);
  }, [membership, startFetch]);

  // Undo survives navigation; only drafts/notices/restored confirmations clear on route change.
  useEffect(() => {
    const onHash = () => {
      setActionError("");
      setRestoredMessage("");
      apply({ type: "route_change" });
    };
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

  useEffect(() => {
    const hadDraft = prevDraftRef.current !== undefined;
    prevDraftRef.current = state.draft;
    if (hadDraft && !state.draft && !state.notice) {
      restoreOriginFocus();
    }
  }, [state.draft, state.notice, restoreOriginFocus]);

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
    setUndo(null);
    const next = apply({ type: "audit_forbidden" });
    startFetch(next.fetchEpoch, true);
  }, [apply, startFetch]);

  const edit = useCallback(
    (editor: LocationEditor) => {
      if (!canEditLocations(stateRef.current) || actionBusy) return;
      const active = document.activeElement instanceof HTMLElement ? document.activeElement : null;
      openerRef.current = active;
      fallbackContainerRef.current = (active?.closest(".location-site, section.panel") as HTMLElement | null) ?? null;
      setActionError("");
      apply({ type: "open", editor });
    },
    [apply, actionBusy],
  );

  const closeDraft = useCallback(() => {
    setActionError("");
    apply({ type: "close" });
  }, [apply]);

  const dismissNotice = useCallback(() => {
    apply({ type: "dismiss_notice" });
    queueMicrotask(() => restoreOriginFocus());
  }, [apply, restoreOriginFocus]);

  const dismissUndo = useCallback(() => {
    setUndo(null);
  }, []);

  const dismissRestored = useCallback(() => {
    setRestoredMessage("");
    focusMainHeading();
  }, []);

  /** Execute C4 place_many for single moves, bulk moves, and Undo using the pinned revision. */
  const moveMany = useCallback(
    async (
      placements: PlaceManyEntry[],
      destinationLabel: string,
      destinationPath: string,
      deviceNames: string[],
      expectedRevision?: number,
    ): Promise<{ ok: boolean; conflict?: boolean }> => {
      const current = stateRef.current;
      const snapshot = current.draft?.snapshot ?? (current.catalog?.can_manage ? current.catalog : null);
      if (!snapshot || current.busy || actionBusy || current.revalidatingAccess) return { ok: false };
      const revision = expectedRevision ?? snapshot.revision;
      setActionBusy(true);
      setActionError("");
      setRestoredMessage("");
      if (current.draft) apply({ type: "submit_start" });
      try {
        const res = await api.placeMany(token, revision, placements);
        if (res.changed && res.moved.length > 0) {
          undoSeqRef.current += 1;
          setUndo({
            revision: res.revision,
            moved: res.moved,
            destinationLabel,
            destinationPath,
            deviceNames,
            seq: undoSeqRef.current,
          });
        } else {
          setUndo(null);
        }
        const next = apply({ type: "submit_ok", revision: res.revision, changed: res.changed });
        setRefreshKey((k) => k + 1);
        startFetch(next.fetchEpoch, true);
        return { ok: true };
      } catch (e) {
        setUndo(null);
        if (e instanceof ApiError && e.status === 401) onUnauthorized();
        const errInfo = toLocationError(e);
        const isConflict = errInfo.status === 409;
        const next = apply({ type: "submit_error", error: errInfo });
        if (next.revalidatingAccess || next.refreshingAfterWrite) {
          startFetch(next.fetchEpoch, true);
        } else if (next.blockedError || (e instanceof ApiError && e.status === 401)) {
          abortFetch();
        }
        if (isConflict) {
          setActionError(formatLocationProblem(errInfo));
          return { ok: false, conflict: true };
        }
        if (!current.draft) {
          setActionError(formatLocationProblem(errInfo));
        }
        return { ok: false };
      } finally {
        setActionBusy(false);
      }
    },
    [token, actionBusy, onUnauthorized, apply, startFetch, abortFetch],
  );

  const undoMove = useCallback(async () => {
    const curUndo = undo;
    const current = stateRef.current;
    if (!curUndo || current.busy || actionBusy || current.refreshingAfterWrite || current.revalidatingAccess) return;
    setActionBusy(true);
    setActionError("");
    try {
      const inverse: PlaceManyEntry[] = curUndo.moved.map((m) => ({
        device_id: m.device_id,
        site_id: m.from.site_id,
        room_id: m.from.room_id,
      }));
      const res = await api.placeMany(token, curUndo.revision, inverse);
      setUndo(null);
      setRestoredMessage("Previous locations restored");
      const next = apply({ type: "submit_ok", revision: res.revision, changed: res.changed });
      setRefreshKey((k) => k + 1);
      startFetch(next.fetchEpoch, true);
      queueMicrotask(() => focusMainHeading());
    } catch (e) {
      // On 409 (or any error), drop Undo and refresh. Never auto-retry.
      setUndo(null);
      setRestoredMessage("");
      if (e instanceof ApiError && e.status === 401) onUnauthorized();
      const next = apply({ type: "submit_error", error: toLocationError(e) });
      if (next.revalidatingAccess || next.refreshingAfterWrite) {
        startFetch(next.fetchEpoch, true);
      } else if (next.blockedError || (e instanceof ApiError && e.status === 401)) {
        abortFetch();
      }
    } finally {
      setActionBusy(false);
    }
  }, [undo, token, actionBusy, onUnauthorized, apply, startFetch, abortFetch]);

  /** Execute one of the six site/room catalogue ops (create/rename/delete) using the pinned revision. */
  const saveCatalogChange = useCallback(
    async (
      change: LocationChange,
      expectedRevision?: number,
    ): Promise<{ ok: boolean; conflict?: boolean; id?: number }> => {
      const current = stateRef.current;
      const snapshot = current.draft?.snapshot ?? (current.catalog?.can_manage ? current.catalog : null);
      if (!snapshot || current.busy || actionBusy || current.revalidatingAccess) return { ok: false };
      const revision = expectedRevision ?? snapshot.revision;
      setActionBusy(true);
      setActionError("");
      setRestoredMessage("");
      if (current.draft) apply({ type: "submit_start" });
      try {
        const res = await api.changeLocation(token, revision, change);
        setUndo(null);
        const next = apply({ type: "submit_ok", revision: res.revision, changed: res.changed });
        setRefreshKey((k) => k + 1);
        startFetch(next.fetchEpoch, true);
        return { ok: true, id: res.id };
      } catch (e) {
        setUndo(null);
        if (e instanceof ApiError && e.status === 401) onUnauthorized();
        const errInfo = toLocationError(e);
        const isConflict = errInfo.status === 409;
        const next = apply({ type: "submit_error", error: errInfo });
        if (next.revalidatingAccess || next.refreshingAfterWrite) {
          startFetch(next.fetchEpoch, true);
        } else if (next.blockedError || (e instanceof ApiError && e.status === 401)) {
          abortFetch();
        }
        if (isConflict) {
          setActionError(formatLocationProblem(errInfo, change.op === "place" ? "place" : change.op));
          return { ok: false, conflict: true };
        }
        if (!current.draft) {
          setActionError(formatLocationProblem(errInfo, change.op === "place" ? "place" : change.op));
        }
        return { ok: false };
      } finally {
        setActionBusy(false);
      }
    },
    [token, actionBusy, onUnauthorized, apply, startFetch, abortFetch],
  );

  const save = useCallback(
    async (change: LocationChange) => {
      const revision = stateRef.current.draft?.snapshot.revision;
      await saveCatalogChange(change, revision);
    },
    [saveCatalogChange],
  );

  const catalog = state.catalog;
  const index = useMemo<LocationIndex>(() => (catalog ? locationIndex(catalog) : new Map()), [catalog]);
  const canEdit = canEditLocations(state) && !actionBusy;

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
      notice: state.notice,
      noticeSeq: state.noticeSeq,
      dismissNotice,
      restoredMessage,
      dismissRestored,
      reload,
      auditForbidden,
      busy: state.busy || actionBusy,
      dialogError: state.dialogError || actionError,
      clearDialogError,
      rememberedTraces,
      setRememberedTrace,
      requestFocusHeading,
      consumeFocusHeading,
      undo,
      refreshKey,
      moveMany,
      undoMove,
      dismissUndo,
      saveCatalogChange,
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
      state.notice,
      state.noticeSeq,
      dismissNotice,
      restoredMessage,
      dismissRestored,
      reload,
      auditForbidden,
      state.busy,
      actionBusy,
      state.dialogError,
      actionError,
      clearDialogError,
      rememberedTraces,
      setRememberedTrace,
      requestFocusHeading,
      consumeFocusHeading,
      undo,
      refreshKey,
      moveMany,
      undoMove,
      dismissUndo,
      saveCatalogChange,
    ],
  );

  return (
    <Context.Provider value={contextValue}>
      {children}
      {state.draft && catalog?.can_manage && (
        state.draft.editor.op === "place" ? (
          <MoveDialog
            device={state.draft.editor.device}
            catalog={state.draft.snapshot}
            busy={state.busy || actionBusy}
            error={state.dialogError || actionError}
            onSubmit={async (placements, destLabel, destPath, names, expectedRevision) => {
              const res = await moveMany(placements, destLabel, destPath, names, expectedRevision);
              if (res.conflict) closeDraft();
            }}
            onClose={closeDraft}
          />
        ) : (
          <LocationDialog
            token={token}
            draft={state.draft}
            targetMissing={draftTargetMissing(state.draft, catalog)}
            busy={state.busy || actionBusy}
            error={state.dialogError || actionError}
            save={save}
            onUnauthorized={onUnauthorized}
            close={closeDraft}
          />
        )
      )}
    </Context.Provider>
  );
}

/** Banners rendered inside <main> so notices/refreshes/Undo confirmations never shift <header className="top">. */
export function LocationBanners() {
  const {
    catalog,
    notice,
    noticeSeq,
    dismissNotice,
    restoredMessage,
    dismissRestored,
    staleRefreshError,
    refreshing,
    reload,
  } = useLocations();
  const noticeRef = useRef<HTMLDivElement>(null);
  const lastSeqRef = useRef(0);

  useEffect(() => {
    if (notice && noticeSeq > lastSeqRef.current) {
      lastSeqRef.current = noticeSeq;
      noticeRef.current?.scrollIntoView({ block: "nearest" });
      noticeRef.current?.focus();
    }
  }, [notice, noticeSeq]);

  return (
    <>
      {notice && (
        <div ref={noticeRef} tabIndex={-1} className="notice notice-problem location-notice" role="alert">
          <span>{notice}</span>
          <button type="button" className="button button-quiet" onClick={dismissNotice}>
            Dismiss
          </button>
        </div>
      )}
      {restoredMessage && (
        <div className="plc-box plc-move-result" role="status">
          <div className="plc-inline">
            <StatusBadge tone="ok" label={restoredMessage} />
          </div>
          <button type="button" className="button button-quiet" onClick={dismissRestored}>
            Dismiss
          </button>
        </div>
      )}
      {catalog && (staleRefreshError || refreshing) && (
        <div className="notice location-refresh-hint" role="status">
          <span>
            {staleRefreshError
              ? refreshing
                ? "Locations could not be refreshed after your last change. Displayed placements and filters still show the previous snapshot until refreshed."
                : "Locations could not be refreshed. Showing last known data."
              : "Refreshing locations… Displayed placements and filters reflect the previous snapshot until updated."}
          </span>
          {staleRefreshError && (
            <button type="button" className="button button-quiet" onClick={reload}>
              Retry
            </button>
          )}
        </div>
      )}
    </>
  );
}

function LocationDialog({
  token,
  draft,
  targetMissing,
  busy,
  error,
  save,
  onUnauthorized,
  close,
}: {
  token: string;
  draft: LocationDraft;
  targetMissing: boolean;
  busy: boolean;
  error: string;
  save: (change: LocationChange) => void;
  onUnauthorized: () => void;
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

  const deleting = editor.op === "delete_site" || editor.op === "delete_room";
  const deletePlacePath =
    editor.op === "delete_room"
      ? `${editor.room.site_id}/${editor.room.id}`
      : editor.op === "delete_site"
        ? String(editor.site.id)
        : null;
  const [occRetry, setOccRetry] = useState(0);
  const [occState, setOccState] = useState<{
    status: "idle" | "loading" | "loaded" | "error";
    everOccupied: boolean | null;
  }>({ status: deleting ? "loading" : "idle", everOccupied: null });

  // Fetch C1 ever_occupied before confirming deletion from #/locations?manage=1 (A11).
  useEffect(() => {
    if (!deleting || !deletePlacePath) {
      setOccState({ status: "idle", everOccupied: null });
      return;
    }
    const controller = new AbortController();
    setOccState({ status: "loading", everOccupied: null });
    api
      .locationPlacements(token, { place: deletePlacePath }, controller.signal)
      .then((res) => {
        if (controller.signal.aborted) return;
        const flag = res?.place?.ever_occupied;
        if (typeof flag === "boolean") {
          setOccState({ status: "loaded", everOccupied: flag });
        } else {
          setOccState({ status: "error", everOccupied: null });
        }
      })
      .catch((e) => {
        if (controller.signal.aborted) return;
        if (e instanceof ApiError && e.status === 401) onUnauthorized();
        else setOccState({ status: "error", everOccupied: null });
      });
    return () => controller.abort();
  }, [deleting, deletePlacePath, token, occRetry, onUnauthorized]);

  const initial = "site" in editor ? editor.site.name : "room" in editor ? editor.room.name : "";
  const roomFullLabel = "room" in editor ? roomLabel(editor.room, snapshot.sites) : "";
  const [name, setName] = useState(editor.op.startsWith("rename") ? initial : "");
  const normalized = normalizeLocationName(name);
  const tooLong = Array.from(normalized).length > 64;
  const title = {
    create_site: "New site",
    rename_site: "Rename site",
    delete_site: "Delete site",
    create_room: "New room",
    rename_room: "Rename room",
    delete_room: "Delete room",
  }[editor.op as Exclude<LocationEditor["op"], "place">];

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
    }
  }

  const deleteBlocked = deleting && (occState.status === "loading" || occState.status === "error");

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
          if (!deleteBlocked) submit();
        }}
      >
        <h2 id="location-title">{title}</h2>
        {deleting ? (
          <>
            <p>
              Delete <strong>{editor.op === "delete_room" ? roomFullLabel : initial}</strong>?{" "}
              {editor.op === "delete_room" ? "Only empty rooms can be deleted." : "Only empty sites can be deleted."}
            </p>
            {occState.status === "loading" ? (
              <p className="quiet small" role="status">
                Checking placement history…
              </p>
            ) : occState.status === "error" ? (
              <div className="plc-box plc-between" role="alert">
                <span className="plc-err">Placement history could not be loaded.</span>
                <button type="button" className="plc-link-btn" onClick={() => setOccRetry((n) => n + 1)}>
                  Retry
                </button>
              </div>
            ) : occState.everOccupied ? (
              <p className="plc-box" role="note">
                Devices were placed here before; their history stays with the devices.
              </p>
            ) : null}
          </>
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
            disabled={busy || deleteBlocked || (!deleting && (!normalized || tooLong))}
          >
            {busy ? "Saving…" : deleting ? "Delete" : editor.op.startsWith("create") ? "Create" : "Save"}
          </button>
        </div>
      </form>
    </dialog>
  );
}

/** Device page placement strip (with C1 placement timestamp, neighbours, Move & Undo) or compact tile label. */
export function DeviceLocation({
  device,
  compact = false,
  token,
  devices,
  view = DEFAULT_VIEW_QUERY,
  onUnauthorized,
}: {
  device: Device;
  compact?: boolean;
  token?: string;
  devices?: readonly Device[];
  view?: PlaceViewQuery;
  onUnauthorized?: () => void;
}) {
  const {
    catalog,
    index,
    edit,
    canEdit,
    refreshing,
    staleRefreshError,
    error,
    undo,
    busy,
    undoMove,
    dismissUndo,
    refreshKey,
  } = useLocations();

  const [placements, setPlacements] = useState<PlacePlacementsResponse | null>(null);
  const [placementsErr, setPlacementsErr] = useState(false);
  const [placementsRetry, setPlacementsRetry] = useState(0);
  const [measurements, setMeasurements] = useState<DeviceMeasurementsResponse | null>(null);
  const [measurementsErr, setMeasurementsErr] = useState(false);
  const [measurementsRetry, setMeasurementsRetry] = useState(0);

  const catKey = catalogVersionKey(catalog);
  // Fetch C1 placement history for this device on full device page (re-fetches when catalog changes).
  useEffect(() => {
    if (compact || !token || !catalog) {
      setPlacements(null);
      setPlacementsErr(false);
      return;
    }
    const controller = new AbortController();
    setPlacementsErr(false);
    api
      .locationPlacements(token, { device_id: device.id }, controller.signal)
      .then((res) => {
        if (!controller.signal.aborted) {
          setPlacements(Array.isArray(res?.spans) ? res : null);
        }
      })
      .catch((e) => {
        if (controller.signal.aborted) return;
        if (e instanceof ApiError && e.status === 401) onUnauthorized?.();
        else {
          setPlacements(null);
          setPlacementsErr(true);
        }
      });
    return () => controller.abort();
  }, [compact, token, catKey, device.id, refreshKey, placementsRetry, onUnauthorized]);

  // Fetch C3 measurements summary on full device page.
  useEffect(() => {
    if (compact || !token) {
      setMeasurements(null);
      setMeasurementsErr(false);
      return;
    }
    const controller = new AbortController();
    setMeasurementsErr(false);
    api
      .deviceMeasurements(token, device.id, {}, controller.signal)
      .then((res) => {
        if (!controller.signal.aborted) {
          setMeasurements(Array.isArray(res?.measurements) ? res : null);
        }
      })
      .catch((e) => {
        if (controller.signal.aborted) return;
        if (e instanceof ApiError && e.status === 401) onUnauthorized?.();
        else {
          setMeasurements(null);
          setMeasurementsErr(true);
        }
      });
    return () => controller.abort();
  }, [compact, token, device.id, measurementsRetry, onUnauthorized]);

  if (compact) {
    if (!catalog) return null;
    const location = index.get(device.id);
    return location ? <p className="location-path">{location.label}</p> : null;
  }

  // Catalogue failed: device page still works, shows location as unknown.
  if (!catalog) {
    if (!error) return null;
    return (
      <div className="plc-place-strip">
        <div className="plc-between">
          <StatusBadge tone="crit" label="Location unknown" />
          <a className="plc-link" href={locationsIndexHash(view)}>
            Locations <PlaceIcon name="arrow" size={14} />
          </a>
        </div>
      </div>
    );
  }

  const location = index.get(device.id);
  const placement = catalog.placements.find((p) => p.device_id === device.id);
  const currentPath = placementPathOf(placement);
  const visibleIds = devices ? new Set(devices.map((d) => d.id)) : undefined;
  const resolved = currentPath ? resolvePlace(catalog, currentPath, visibleIds) : null;

  const neighbours =
    resolved && devices
      ? resolved.deviceIds
          .filter((id) => id !== device.id)
          .map((id) => devices.find((d) => d.id === id))
          .filter((d): d is Device => Boolean(d))
      : [];

  // Derive placement timestamp ONLY from an open (`to === null`) C1 span matching the current placement (A3, A9).
  const spans = Array.isArray(placements?.spans) ? placements.spans : [];
  const hasUnknownSpan = spans.some((s) => s.kind === "unknown");
  const openSpan = spans.find((s) => s.to === null) ?? null;
  const spanMatchesPlacement = (s: NonNullable<typeof openSpan>) => {
    if (!placement) return false;
    if (s.kind === "unknown") return true;
    if (placement.site_id === null) return s.kind === "unassigned";
    return s.kind === "placed" && s.site_id === placement.site_id && s.room_id === placement.room_id;
  };

  let placedNote = "";
  if (!placement) {
    placedNote = "";
  } else if (placementsErr) {
    placedNote = "";
  } else if (openSpan && spanMatchesPlacement(openSpan)) {
    if (openSpan.kind === "unknown") {
      placedNote = "Not known";
    } else if (openSpan.kind === "unassigned") {
      placedNote = "Not assigned";
    } else if (openSpan.since_at_least) {
      placedNote = `Here since at least ${formatPlacedAt(openSpan.from)}`;
    } else {
      placedNote = `Placed ${formatPlacedAt(openSpan.from)}`;
    }
  } else if (resolved?.unassigned) {
    placedNote = "Not assigned";
  } else if (placements !== null) {
    // C1 returned spans (e.g. a closed earlier visit), none open for the current placement yet.
    placedNote = "Placement time pending";
  }

  const moveLabel = placement?.site_id != null ? "Move" : "Set location";

  return (
    <div className="plc-stack">
      <MoveUndoBanner
        undo={undo}
        busy={busy}
        onUndo={() => void undoMove()}
        onDismiss={dismissUndo}
        placeHref={(path) => placeHash(path, view)}
      />
      <div className="plc-place-strip">
        <div className="plc-between">
          <div>
            {resolved && (
              <nav className="plc-crumbs" aria-label="Device location">
                <a href={locationsIndexHash(view)}>
                  <PlaceIcon name="locations" size={14} /> Locations
                </a>
                {resolved.site && (
                  <>
                    <PlaceIcon name="next" size={13} />
                    <a href={placeHash(String(resolved.site.id), view)}>{resolved.site.name}</a>
                  </>
                )}
                <PlaceIcon name="next" size={13} />
                <a href={placeHash(resolved.path, view)}>{resolved.name}</a>
              </nav>
            )}
            <div className="device-location">
              <span className="location-path">{location?.label ?? "Location pending"}</span>
              {refreshing && (
                <span className="quiet small" role="status">
                  {staleRefreshError ? "· Previous location (refresh failed)" : "· Refreshing…"}
                </span>
              )}
            </div>
          </div>

          {catalog.can_manage &&
            placement &&
            location &&
            (catalog.sites.length > 0 ? (
              <button
                type="button"
                className="button button-quiet"
                disabled={!canEdit}
                onClick={() => edit({ op: "place", device })}
              >
                {moveLabel}
              </button>
            ) : (
              <a className="plc-link" href={manageLocationsHash()}>
                Create a site
              </a>
            ))}
        </div>

        <div className="plc-neighbours">
          {placementsErr ? (
            <span className="plc-inline" role="alert">
              <span className="plc-err">Placement history could not be loaded.</span>
              <button type="button" className="plc-link-btn" onClick={() => setPlacementsRetry((n) => n + 1)}>
                Retry
              </button>
            </span>
          ) : (
            <>
              {placedNote && <span>{placedNote}</span>}
              {hasUnknownSpan && openSpan?.kind !== "unknown" && (
                <span>Earlier placement history: Not known</span>
              )}
            </>
          )}
          {!placement ? null : resolved?.unassigned ? (
            <span>
              Outside all sites ·{" "}
              <a className="plc-link" href={placeHash("unassigned", view)}>
                See unassigned devices
              </a>
            </span>
          ) : resolved ? (
            neighbours.length > 0 ? (
              <>
                <span>
                  Also in {resolved.direct ? "this site without a room" : resolved.name}:
                </span>
                {neighbours.map((n) => (
                  <a key={n.id} className="plc-link" href={deviceHash(n.id, view, true)}>
                    {n.name}
                  </a>
                ))}
              </>
            ) : (
              <span>{resolved.direct ? "Only site-level device" : "Only device in this room"}</span>
            )
          ) : null}
        </div>

        {measurementsErr ? (
          <div className="plc-between" role="alert">
            <span className="plc-err">Measurement list could not be loaded.</span>
            <button type="button" className="plc-link-btn" onClick={() => setMeasurementsRetry((n) => n + 1)}>
              Retry
            </button>
          </div>
        ) : (
          Array.isArray(measurements?.measurements) &&
          measurements.measurements.length > 0 && (
            <details className="plc-table-disclosure">
              <summary>Measurements ({measurements.measurements.length})</summary>
              <div className="plc-table-region">
                <table className="plc-data-table" aria-label="Device measurements">
                  <thead>
                    <tr>
                      <th scope="col">Endpoint</th>
                      <th scope="col">Measurement</th>
                      <th scope="col">Unit</th>
                      <th scope="col">Fidelity</th>
                      <th scope="col">Samples (24h)</th>
                    </tr>
                  </thead>
                  <tbody>
                    {measurements.measurements.map((m) => {
                      const epLabel =
                        device.endpoints.find((ep) => ep.number === m.endpoint)?.label ?? `EP ${m.endpoint}`;
                      return (
                        <tr key={`${m.endpoint}:${m.capability}`}>
                          <td>{epLabel}</td>
                          <td>{m.label ?? m.capability}</td>
                          <td>{m.unit ?? "—"}</td>
                          <td>{m.fidelity}</td>
                          <td className="num">{m.samples}</td>
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
              </div>
            </details>
          )
        )}
      </div>
    </div>
  );
}

/** Audit page (#/locations?audit=1) using C5 cursor pagination: after=0 then before=<next_before>. */
function AuditView({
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
  const [events, setEvents] = useState<LocationEvent[] | undefined>(undefined);
  const [nextBefore, setNextBefore] = useState<number | null>(null);
  const [loadingMore, setLoadingMore] = useState(false);
  const [error, setError] = useState("");
  const [nonce, setNonce] = useState(0);

  useEffect(() => {
    const controller = new AbortController();
    setEvents(undefined);
    setNextBefore(null);
    setError("");
    api
      .locationAuditPage(token, { limit: 50, after: 0 }, controller.signal)
      .then((data) => {
        if (!controller.signal.aborted) {
          setEvents(data.events);
          setNextBefore(data.next_before ?? null);
        }
      })
      .catch((e) => {
        if (controller.signal.aborted) return;
        if (e instanceof ApiError && e.status === 401) onUnauthorized();
        else if (e instanceof ApiError && e.status === 403) onForbidden();
        else setError(formatLocationProblem(toLocationError(e)));
      });
    return () => controller.abort();
  }, [token, nonce, onUnauthorized, onForbidden]);

  const loadOlder = () => {
    if (nextBefore === null || loadingMore) return;
    setLoadingMore(true);
    setError("");
    api
      .locationAuditPage(token, { limit: 50, before: nextBefore })
      .then((data) => {
        setEvents((prev) => [...(prev ?? []), ...data.events]);
        setNextBefore(data.next_before ?? null);
      })
      .catch((e) => {
        if (e instanceof ApiError && e.status === 401) onUnauthorized();
        else if (e instanceof ApiError && e.status === 403) onForbidden();
        else setError(formatLocationProblem(toLocationError(e)));
      })
      .finally(() => setLoadingMore(false));
  };

  return (
    <section className="panel">
      <header className="panel-head">
        <div>
          <h2>Location audit</h2>
          <p className="quiet">Changes and denied requests</p>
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
        <>
          <ul className="location-list">
            {events.map((event) => (
              <li className="location-row" key={event.seq}>
                <div>
                  <p>{describeEvent(event, devices)}</p>
                  <p className="quiet small">
                    {event.principal} ·{" "}
                    <time dateTime={new Date(event.at).toISOString()}>{formatAuditTime(event.at)}</time>
                  </p>
                </div>
                <span className="quiet small">
                  {event.revision === null ? "Denied" : `Revision ${event.revision}`}
                </span>
              </li>
            ))}
          </ul>
          {nextBefore !== null && (
            <div className="plc-actions plc-mt-md">
              <button type="button" className="button" disabled={loadingMore} onClick={loadOlder}>
                {loadingMore ? "Loading…" : "Load older"}
              </button>
            </div>
          )}
        </>
      )}
    </section>
  );
}

/** Catalogue management view (#/locations?manage=1). */
function ManageCatalogView({
  catalog,
  devices,
  canEdit,
  refreshing,
  edit,
  index,
  undo,
  busy,
  onUndoMove,
  onDismissUndo,
}: {
  catalog: Catalog & { can_manage: true };
  devices: Device[];
  canEdit: boolean;
  refreshing: boolean;
  edit: (editor: LocationEditor) => void;
  index: LocationIndex;
  undo: UndoMoveState | null;
  busy: boolean;
  onUndoMove: () => void;
  onDismissUndo: () => void;
}) {
  const { sites, rooms, placements } = catalog;
  const siteActions = (site: Site) => {
    const lock = placeDeleteLockReason({ siteId: site.id, roomId: null }, catalog);
    const lockId = `plc-lock-site-${site.id}`;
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
          aria-describedby={lock ? lockId : undefined}
          title={lock || undefined}
          disabled={!canEdit || Boolean(lock)}
          onClick={() => edit({ op: "delete_site", site })}
        >
          Delete
        </button>
        {lock && (
          <span id={lockId} className="quiet small">
            {lock}
          </span>
        )}
      </div>
    );
  };
  const roomActions = (site: Site, room: Room) => {
    const label = `${site.name} / ${room.name}`;
    const lock = placeDeleteLockReason({ siteId: site.id, roomId: room.id }, catalog);
    const lockId = `plc-lock-room-${room.id}`;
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
          aria-describedby={lock ? lockId : undefined}
          title={lock || undefined}
          disabled={!canEdit || Boolean(lock)}
          onClick={() => edit({ op: "delete_room", room })}
        >
          Delete
        </button>
        {lock && (
          <span id={lockId} className="quiet small">
            {lock}
          </span>
        )}
      </div>
    );
  };

  return (
    <div className="plc-stack">
      <nav className="plc-crumbs" aria-label="Locations navigation">
        <a href={locationsIndexHash()}>
          <PlaceIcon name="locations" size={14} /> Locations
        </a>
        <PlaceIcon name="next" size={13} />
        <span aria-current="page">Manage</span>
      </nav>
      <header className="page-title">
        <div>
          <h1 tabIndex={-1}>Manage locations</h1>
          <p className="quiet">
            {plural(sites.length, "site")} · {plural(rooms.length, "room")}
            {refreshing && <span role="status"> · Refreshing…</span>}
          </p>
        </div>
        <div className="location-actions">
          <a className="button" href={auditLocationsHash()}>
            View audit
          </a>
          <button
            type="button"
            className="button button-primary"
            disabled={!canEdit}
            onClick={() => edit({ op: "create_site" })}
          >
            New site
          </button>
        </div>
      </header>

      <MoveUndoBanner
        undo={undo}
        busy={busy}
        onUndo={onUndoMove}
        onDismiss={onDismissUndo}
        placeHref={(path) => placeHash(path)}
      />

      <p className="quiet small">Only empty sites and rooms can be deleted. Move assigned devices and remove rooms first.</p>

      <div className="stack">
        {sites.length === 0 && (
          <section className="panel">
            <h2>No sites yet</h2>
            <p className="quiet">Create a site, then add rooms or assign devices directly to the site.</p>
          </section>
        )}
        {sites.map((site) => {
          const children = rooms.filter((r) => r.site_id === site.id);
          const assigned = placements.filter((p) => p.site_id === site.id);
          return (
            <section className="panel location-site" key={site.id}>
              <header className="panel-head">
                <div>
                  <h2 tabIndex={-1}>
                    <a href={placeHash(String(site.id))}>{site.name}</a>
                  </h2>
                  <p className="quiet">{plural(assigned.length, "device")}</p>
                </div>
                {siteActions(site)}
              </header>
              {children.length > 0 && (
                <ul className="location-list">
                  {children.map((room) => {
                    const roomCount = placements.filter((p) => p.room_id === room.id).length;
                    return (
                      <li className="location-row" key={room.id}>
                        <div>
                          <a href={placeHash(`${site.id}/${room.id}`)}>{room.name}</a>
                          <p className="quiet small">{plural(roomCount, "device")}</p>
                        </div>
                        {roomActions(site, room)}
                      </li>
                    );
                  })}
                </ul>
              )}
              <button
                type="button"
                className="button"
                aria-label={`Add room to ${site.name}`}
                disabled={!canEdit}
                onClick={() => edit({ op: "create_room", site })}
              >
                Add room
              </button>
            </section>
          );
        })}

        <section className="panel">
          <header className="panel-head">
            <div>
              <h2>Device locations</h2>
            </div>
          </header>
          <ul className="location-list">
            {devices.map((device) => {
              const loc = index.get(device.id);
              return (
                <li className="location-row" key={device.id}>
                  <div>
                    <a href={deviceHash(device.id)}>{device.name}</a>
                    <p className="quiet small">{loc?.label ?? "Location pending"}</p>
                  </div>
                  {sites.length > 0 && (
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
                </li>
              );
            })}
          </ul>
        </section>
      </div>
    </div>
  );
}

export function LocationsPage({
  token,
  devices,
  route,
  now,
  connected,
  healthOf,
  onUnauthorized,
  onNavigateHash,
  onReplaceHash,
}: {
  token: string;
  devices: Device[];
  route: Extract<
    AppRoute,
    { kind: "locations_index" | "locations_manage" | "locations_audit" | "place" | "place_unknown" }
  >;
  now: number;
  connected: boolean;
  healthOf: (d: Device) => HostHealth | undefined;
  onUnauthorized: () => void;
  onNavigateHash: (hash: string) => void;
  onReplaceHash: (hash: string) => void;
}) {
  const {
    catalog,
    edit,
    canEdit,
    refreshing,
    revalidatingAccess,
    index,
    error,
    reload,
    auditForbidden,
    busy,
    dialogError,
    clearDialogError,
    rememberedTraces,
    setRememberedTrace,
    requestFocusHeading,
    consumeFocusHeading,
    undo,
    refreshKey,
    moveMany,
    undoMove,
    dismissUndo,
    saveCatalogChange,
  } = useLocations();

  const routeKey = route.kind === "place" ? `place:${route.place.path}` : route.kind;
  // Restore focus to destination main heading after local room/site deletion navigation (A11).
  useEffect(() => {
    if (!catalog) return;
    if (consumeFocusHeading()) {
      focusMainHeading();
    }
  }, [routeKey, catalog, consumeFocusHeading]);

  if (!catalog) {
    return (
      <section className="panel">
        <h1 tabIndex={-1}>Locations</h1>
        {revalidatingAccess ? (
          <p role="status">Checking location permissions…</p>
        ) : error ? (
          <>
            <h2>Placements could not be loaded</h2>
            <p role="alert">{formatLocationProblem(error)}</p>
            <div className="plc-actions plc-mt-sm">
              <button type="button" className="button" onClick={reload}>
                Retry
              </button>
              <a className="plc-link" href="#/devices">
                All devices <PlaceIcon name="arrow" size={14} />
              </a>
            </div>
          </>
        ) : (
          <p>Loading locations…</p>
        )}
      </section>
    );
  }

  if (route.kind === "locations_audit") {
    if (!catalog.can_manage) {
      return (
        <section className="panel empty">
          <h1 tabIndex={-1}>Locations</h1>
          <p className="quiet">Administrator access required. Browse rooms and device data in the read-only view.</p>
          <a className="plc-link" href={locationsIndexHash()}>
            Browse locations <PlaceIcon name="arrow" size={14} />
          </a>
        </section>
      );
    }
    return (
      <div className="plc-stack">
        <nav className="plc-crumbs" aria-label="Locations navigation">
          <a href={locationsIndexHash()}>
            <PlaceIcon name="locations" size={14} /> Locations
          </a>
          <PlaceIcon name="next" size={13} />
          <span aria-current="page">Audit</span>
        </nav>
        <header className="page-title">
          <div>
            <h1 tabIndex={-1}>Location audit</h1>
            <p className="quiet">
              {plural(catalog.sites.length, "site")} · {plural(catalog.rooms.length, "room")}
            </p>
          </div>
          <div className="location-actions">
            <a className="button" href={manageLocationsHash()}>
              Manage
            </a>
          </div>
        </header>
        <AuditView
          token={token}
          devices={devices}
          onUnauthorized={onUnauthorized}
          onForbidden={auditForbidden}
        />
      </div>
    );
  }

  if (route.kind === "locations_manage") {
    if (!catalog.can_manage) {
      return (
        <section className="panel empty">
          <h1 tabIndex={-1}>Locations</h1>
          <p className="quiet">Administrator access required. Browse rooms and device data in the read-only view.</p>
          <a className="plc-link" href={locationsIndexHash()}>
            Browse locations <PlaceIcon name="arrow" size={14} />
          </a>
        </section>
      );
    }
    return (
      <ManageCatalogView
        catalog={catalog}
        devices={devices}
        canEdit={canEdit}
        refreshing={refreshing}
        edit={edit}
        index={index}
        undo={undo}
        busy={busy}
        onUndoMove={() => void undoMove()}
        onDismissUndo={dismissUndo}
      />
    );
  }

  if (route.kind === "place_unknown") {
    return (
      <section className="panel empty">
        <h1 tabIndex={-1}>Place unavailable</h1>
        <p className="quiet">This place could not be found. It may have been deleted, or the saved link may be out of date.</p>
        <a className="plc-link" href={locationsIndexHash()}>
          All locations <PlaceIcon name="arrow" size={14} />
        </a>
      </section>
    );
  }

  if (route.kind === "place") {
    return (
      <PlacePage
        key={route.place.path}
        token={token}
        catalog={catalog}
        devices={devices}
        placePath={route.place.path}
        view={route.view}
        urlHostId={route.hostId}
        now={now}
        connected={connected}
        healthOf={healthOf}
        canEdit={canEdit}
        busy={busy}
        dialogError={dialogError}
        undo={undo}
        refreshKey={refreshKey}
        rememberedTraceKey={rememberedTraces[route.place.path] ?? ""}
        onRememberTraceKey={(key) => setRememberedTrace(route.place.path, key)}
        onClearDialogError={clearDialogError}
        onRequestFocusHeading={requestFocusHeading}
        onMoveMany={moveMany}
        onUndoMove={() => void undoMove()}
        onDismissUndo={dismissUndo}
        onSaveCatalogChange={saveCatalogChange}
        onUnauthorized={onUnauthorized}
        onAuditForbidden={auditForbidden}
        onNavigateHash={onNavigateHash}
        onReplaceHash={onReplaceHash}
      />
    );
  }

  return (
    <PlaceIndex
      token={token}
      catalog={catalog}
      devices={devices}
      view={route.view}
      now={now}
      connected={connected}
      healthOf={healthOf}
      canEdit={canEdit}
      busy={busy}
      dialogError={dialogError}
      undo={undo}
      refreshKey={refreshKey}
      onClearDialogError={clearDialogError}
      onMoveMany={moveMany}
      onUndoMove={() => void undoMove()}
      onDismissUndo={dismissUndo}
      onEditCatalog={edit}
      onUnauthorized={onUnauthorized}
      onReplaceHash={onReplaceHash}
    />
  );
}
