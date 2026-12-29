import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { api, ApiError, type Device } from "../api";
import { type HostHealth, isHost } from "../host";
import type { Catalog, LocationChange } from "../locations";
import {
  ALL_CLIMATE_CAPABILITIES,
  DEFAULT_MAX_AGE_MS,
  HOST_METRIC_SPECS,
  type HostMetricKey,
  type PlaceHours,
} from "./metrics";
import {
  buildBucketWindow,
  catalogVersionKey,
  climateSensorState,
  placementPathOf,
  resolvePlace,
  type PlaceManyEntry,
  type PlacePlacementsResponse,
  type PlaceTelemetryBucketsResponse,
  type ResolvedPlace,
} from "./placeModel";
import {
  locationsIndexHash,
  manageLocationsHash,
  overviewHash,
  placeHash,
  resolvePlaceHostParam,
  type PlaceViewQuery,
} from "./routes";
import { BucketLoadNotice, type BucketLoadState } from "./BucketChart";
import { BulkMoveDialog } from "./BulkMove";
import { ClimateHistory } from "./ClimateHistory";
import { FindDialog } from "./Find";
import { HostHistory } from "./HostHistory";
import { InspectorDialog } from "./Inspector";
import { LocalChanges } from "./LocalChanges";
import { ManageDialog } from "./ManageDialog";
import { MoveDialog } from "./MoveDialog";
import { Roster, type DeviceMeasurementsState } from "./Roster";
import {
  buildC1VisitNotes,
  formatClockWithTz,
  MoveUndoBanner,
  PlaceHealthSummary,
  PlaceIcon,
  plural,
  SegmentedControl,
  type UndoMoveState,
} from "./ui";

export function PlacePage({
  token,
  catalog,
  devices,
  placePath,
  view,
  urlHostId,
  now,
  connected,
  healthOf,
  canEdit,
  busy,
  dialogError,
  undo,
  refreshKey,
  rememberedTraceKey,
  onRememberTraceKey,
  onClearDialogError,
  onRequestFocusHeading,
  onMoveMany,
  onUndoMove,
  onDismissUndo,
  onSaveCatalogChange,
  onUnauthorized,
  onAuditForbidden,
  onNavigateHash,
  onReplaceHash,
}: {
  token: string;
  catalog: Catalog;
  devices: readonly Device[];
  placePath: string;
  view: PlaceViewQuery;
  urlHostId: number | null;
  now: number;
  connected: boolean;
  healthOf: (d: Device) => HostHealth | undefined;
  canEdit: boolean;
  busy: boolean;
  dialogError: string;
  undo: UndoMoveState | null;
  refreshKey: number;
  rememberedTraceKey: string;
  onRememberTraceKey: (key: string) => void;
  onClearDialogError: () => void;
  onRequestFocusHeading: () => void;
  onMoveMany: (
    placements: PlaceManyEntry[],
    destinationLabel: string,
    destinationPath: string,
    deviceNames: string[],
    expectedRevision: number,
  ) => Promise<{ ok: boolean; conflict?: boolean }>;
  onUndoMove: () => void;
  onDismissUndo: () => void;
  onSaveCatalogChange: (
    change: LocationChange,
    expectedRevision: number,
  ) => Promise<{ ok: boolean; conflict?: boolean; id?: number }>;
  onUnauthorized: () => void;
  onAuditForbidden: () => void;
  onNavigateHash: (hash: string) => void;
  onReplaceHash: (hash: string) => void;
}) {
  const visibleIds = useMemo(() => new Set(devices.map((d) => d.id)), [devices]);
  const visibleIdsKey = useMemo(
    () => devices.map((d) => d.id).sort((a, b) => a - b).join(","),
    [devices],
  );
  const deviceById = useMemo(() => new Map(devices.map((d) => [d.id, d])), [devices]);

  const place = useMemo(
    () => resolvePlace(catalog, placePath, visibleIds),
    [catalog, placePath, visibleIds],
  );

  // Align window once per bucket boundary; partial bucket refreshes at most once per minute.
  const bucketMs = view.hours === 1 ? 300_000 : 3_600_000;
  const alignedWindowTo = Math.ceil(now / bucketMs) * bucketMs;
  const minuteEpoch = Math.floor(now / 60_000);
  const bucketWindow = useMemo(
    () => buildBucketWindow(alignedWindowTo - 1, view.hours),
    [alignedWindowTo, view.hours],
  );

  const catKey = useMemo(() => catalogVersionKey(catalog), [catalog]);
  // Request-bound state for C1 placements and C2 buckets (A3: never display mismatched window/scope data).
  const placementsReqKey = place
    ? `${place.path}|${bucketWindow.from}|${bucketWindow.to}|${catKey}|${visibleIdsKey}`
    : "";
  const [placementsRetry, setPlacementsRetry] = useState(0);
  const [placementsData, setPlacementsData] = useState<{
    key: string;
    state: BucketLoadState;
    resp: PlacePlacementsResponse | null;
  }>({ key: "", state: "loading", resp: null });

  const bucketsReqKey = place
    ? `${place.path}|${view.hours}|${view.metric}|${bucketWindow.from}|${bucketWindow.to}|${catKey}|${visibleIdsKey}`
    : "";
  const [bucketsRetry, setBucketsRetry] = useState(0);
  const [bucketsData, setBucketsData] = useState<{
    key: string;
    state: BucketLoadState;
    resp: PlaceTelemetryBucketsResponse | null;
    asOf: number | null;
  }>({ key: "", state: "loading", resp: null, asOf: null });

  const [measurementsByDevice, setMeasurementsByDevice] = useState<Map<number, DeviceMeasurementsState>>(
    () => new Map(),
  );
  const measurementControllersRef = useRef<Map<number, AbortController>>(new Map());

  // Modal state
  const [showFind, setShowFind] = useState(false);
  const [showManage, setShowManage] = useState(false);
  const [moveDevice, setMoveDevice] = useState<Device | null>(null);
  const [bulkMode, setBulkMode] = useState<"in" | "out" | null>(null);
  const [inspector, setInspector] = useState<{
    at: number;
    metric?: HostMetricKey | "Temperature" | "Humidity";
    exact?: boolean;
  } | null>(null);

  const readingsRef = useRef<HTMLDivElement>(null);
  const manageBtnRef = useRef<HTMLButtonElement>(null);
  const roomsNavRef = useRef<HTMLElement>(null);
  const pendingFocusRef = useRef<
    { kind: "manage" } | { kind: "room"; id?: number; name: string } | { kind: "heading" } | null
  >(null);

  // Restore focus cleanly after management save/refresh (A11).
  useEffect(() => {
    const pending = pendingFocusRef.current;
    if (!pending) return;
    if (pending.kind === "manage") {
      if (manageBtnRef.current && !manageBtnRef.current.disabled) {
        manageBtnRef.current.focus({ preventScroll: true });
        pendingFocusRef.current = null;
      }
    } else if (pending.kind === "room") {
      const nav = roomsNavRef.current;
      let target: HTMLAnchorElement | null = null;
      if (nav && pending.id !== undefined) {
        target = nav.querySelector<HTMLAnchorElement>(`a[data-room-id="${pending.id}"]`);
      }
      if (!target && nav) {
        const links = [...nav.querySelectorAll<HTMLAnchorElement>("a")];
        target =
          links.find((a) => a.dataset.roomName === pending.name) ??
          links.find((a) => a.textContent?.trim() === pending.name) ??
          null;
      }
      if (target) {
        target.focus({ preventScroll: true });
        pendingFocusRef.current = null;
      }
    } else if (pending.kind === "heading") {
      const h1 = document.querySelector<HTMLElement>("main h1");
      if (h1) {
        h1.focus({ preventScroll: true });
        pendingFocusRef.current = null;
      }
    }
  }, [catalog, placePath]);

  // Fetch C1 placement history for this place (bound to placementsReqKey).
  useEffect(() => {
    if (!place || !placementsReqKey) return;
    const controller = new AbortController();
    setPlacementsData((prev) =>
      prev.key === placementsReqKey && prev.state === "loaded"
        ? prev
        : { key: placementsReqKey, state: "loading", resp: null },
    );
    api
      .locationPlacements(
        token,
        { place: place.path, from: bucketWindow.from, to: bucketWindow.to },
        controller.signal,
      )
      .then((res) => {
        if (!controller.signal.aborted) {
          setPlacementsData({ key: placementsReqKey, state: "loaded", resp: res });
        }
      })
      .catch((e) => {
        if (controller.signal.aborted) return;
        if (e instanceof ApiError && e.status === 401) onUnauthorized();
        else setPlacementsData({ key: placementsReqKey, state: "error", resp: null });
      });
    return () => controller.abort();
  }, [
    token,
    place?.path,
    bucketWindow.from,
    bucketWindow.to,
    placementsReqKey,
    placementsRetry,
    refreshKey,
    onUnauthorized,
  ]);

  // Fetch C2 bucket telemetry (ONE call for this place per active metric + climate capabilities).
  // Bound strictly to bucketsReqKey: switching hours/metric/place/revision immediately enters "loading".
  useEffect(() => {
    if (!place || !bucketsReqKey) return;
    const controller = new AbortController();
    setBucketsData((prev) =>
      prev.key === bucketsReqKey && prev.state === "loaded"
        ? prev
        : { key: bucketsReqKey, state: "loading", resp: null, asOf: null },
    );
    const spec = HOST_METRIC_SPECS[view.metric];
    const caps: string[] = [...ALL_CLIMATE_CAPABILITIES];
    const ratios: string[] = [];
    if (spec.kind === "capability") caps.unshift(spec.capability);
    else ratios.push(spec.capability);

    api
      .placeTelemetryBuckets(
        token,
        {
          place: place.path,
          capabilities: caps,
          ratios: ratios.length > 0 ? ratios : undefined,
          from: bucketWindow.from,
          to: bucketWindow.to,
          buckets: bucketWindow.buckets,
        },
        controller.signal,
      )
      .then((res) => {
        if (!controller.signal.aborted) {
          setBucketsData({ key: bucketsReqKey, state: "loaded", resp: res, asOf: Date.now() });
        }
      })
      .catch((e) => {
        if (controller.signal.aborted) return;
        if (e instanceof ApiError && e.status === 401) onUnauthorized();
        else setBucketsData({ key: bucketsReqKey, state: "error", resp: null, asOf: null });
      });
    return () => controller.abort();
  }, [
    token,
    place?.path,
    view.metric,
    bucketWindow.from,
    bucketWindow.to,
    bucketWindow.buckets,
    bucketsReqKey,
    bucketsRetry,
    refreshKey,
    minuteEpoch,
    onUnauthorized,
  ]);

  const currentDevices = useMemo(() => {
    if (!place) return [];
    const whole = place.site !== null && place.room === null && !place.direct;
    if (whole) {
      const rooms = catalog.rooms.filter((r) => r.site_id === place.site!.id);
      const orderedIds = [
        ...rooms.flatMap((r) => resolvePlace(catalog, `${place.site!.id}/${r.id}`, visibleIds)?.deviceIds ?? []),
        ...(resolvePlace(catalog, `${place.site!.id}/direct`, visibleIds)?.deviceIds ?? []),
      ];
      return orderedIds.map((id) => deviceById.get(id)).filter((d): d is Device => Boolean(d));
    }
    return place.deviceIds.map((id) => deviceById.get(id)).filter((d): d is Device => Boolean(d));
  }, [place, catalog, visibleIds, deviceById]);

  // Fetch C3 measurements per current host with keyed loading/error/loaded state and individual retry (A3).
  const currentHostIdsKey = useMemo(
    () =>
      currentDevices
        .filter((d) => isHost(d))
        .map((d) => d.id)
        .sort((a, b) => a - b)
        .join(","),
    [currentDevices],
  );

  const fetchSingleMeasurements = useCallback(
    (id: number) => {
      measurementControllersRef.current.get(id)?.abort();
      const controller = new AbortController();
      measurementControllersRef.current.set(id, controller);
      setMeasurementsByDevice((prev) => {
        const next = new Map(prev);
        next.set(id, { status: "loading", resp: null });
        return next;
      });
      api
        .deviceMeasurements(token, id, {}, controller.signal)
        .then((res) => {
          if (controller.signal.aborted) return;
          if (Array.isArray(res?.measurements)) {
            setMeasurementsByDevice((prev) => {
              const next = new Map(prev);
              next.set(id, { status: "loaded", resp: res });
              return next;
            });
          } else {
            setMeasurementsByDevice((prev) => {
              const next = new Map(prev);
              next.set(id, { status: "error", resp: null });
              return next;
            });
          }
        })
        .catch((e) => {
          if (controller.signal.aborted) return;
          if (e instanceof ApiError && e.status === 401) onUnauthorized();
          setMeasurementsByDevice((prev) => {
            const next = new Map(prev);
            next.set(id, { status: "error", resp: null });
            return next;
          });
        })
        .finally(() => {
          if (measurementControllersRef.current.get(id) === controller) {
            measurementControllersRef.current.delete(id);
          }
        });
    },
    [token, onUnauthorized],
  );

  useEffect(() => {
    const controllers = measurementControllersRef.current;
    for (const c of controllers.values()) c.abort();
    controllers.clear();
    if (!currentHostIdsKey) {
      setMeasurementsByDevice(new Map());
      return;
    }
    const ids = currentHostIdsKey.split(",").map(Number);
    const loadingMap = new Map<number, DeviceMeasurementsState>();
    for (const id of ids) loadingMap.set(id, { status: "loading", resp: null });
    setMeasurementsByDevice(loadingMap);
    for (const id of ids) {
      fetchSingleMeasurements(id);
    }
    return () => {
      for (const c of controllers.values()) c.abort();
      controllers.clear();
    };
  }, [currentHostIdsKey, refreshKey, fetchSingleMeasurements]);

  // Keep ALL hooks above any conditional return so removing the open place on refresh never crashes React (New #1).
  const placementByDevice = useMemo(
    () => new Map(catalog.placements.map((p) => [p.device_id, p])),
    [catalog.placements],
  );

  const currentHostIds = useMemo(
    () => new Set(currentDevices.filter((d) => isHost(d)).map((d) => d.id)),
    [currentDevices],
  );

  // Drop stale `host=` from URL if that host is no longer currently in this place (Contract §5.1).
  const validHostId = resolvePlaceHostParam(urlHostId, currentHostIds);
  useEffect(() => {
    if (place && urlHostId !== null && validHostId === null) {
      onReplaceHash(placeHash(place.path, view, null));
    }
  }, [place, urlHostId, validHostId, view, onReplaceHash]);

  const updateView = useCallback(
    (patch: Partial<PlaceViewQuery>, nextHostId?: number | null) => {
      if (!place) return;
      const merged: PlaceViewQuery = { ...view, ...patch };
      const hostVal = nextHostId !== undefined ? nextHostId : validHostId;
      onReplaceHash(placeHash(place.path, merged, hostVal));
    },
    [place, view, validHostId, onReplaceHash],
  );

  // When the open place disappears, whatever had focus in it is gone: continue at the heading that explains it.
  const unavailableRef = useRef<HTMLHeadingElement>(null);
  const hadPlaceRef = useRef(false);
  const hasPlace = place !== null;
  useEffect(() => {
    if (hadPlaceRef.current && !hasPlace) {
      const active = document.activeElement;
      if (!active || active === document.body) unavailableRef.current?.focus({ preventScroll: true });
    }
    hadPlaceRef.current = hasPlace;
  }, [hasPlace]);

  if (!place) {
    return (
      <section className="panel empty">
        <h1 ref={unavailableRef} tabIndex={-1}>Place unavailable</h1>
        <p className="quiet" role="status">
          This place no longer exists or is no longer visible to you.
        </p>
        <a className="plc-link" href={locationsIndexHash(view)}>
          All locations <PlaceIcon name="arrow" size={14} />
        </a>
      </section>
    );
  }

  const activePlacements = placementsData.key === placementsReqKey ? placementsData : { key: placementsReqKey, state: "loading" as const, resp: null };
  const activeBuckets = bucketsData.key === bucketsReqKey ? bucketsData : { key: bucketsReqKey, state: "loading" as const, resp: null, asOf: null };

  const placementsResp = activePlacements.resp;
  const bucketsResp = activeBuckets.resp;
  const bucketsState = activeBuckets.state;

  const wholeSite = place.site !== null && place.room === null && !place.direct;
  const siteRooms = place.site ? catalog.rooms.filter((r) => r.site_id === place.site!.id) : [];
  const childPlaces: ResolvedPlace[] = wholeSite
    ? [
        ...siteRooms
          .map((r) => resolvePlace(catalog, `${place.site!.id}/${r.id}`, visibleIds))
          .filter((p): p is ResolvedPlace => Boolean(p)),
        ...(resolvePlace(catalog, `${place.site!.id}/direct`, visibleIds)
          ? [resolvePlace(catalog, `${place.site!.id}/direct`, visibleIds)!]
          : []),
      ]
    : [];

  const canAddCandidates =
    catalog.can_manage &&
    place.site !== null &&
    devices.some(
      (d) => placementPathOf(placementByDevice.get(d.id)) !== null && !place.deviceIds.includes(d.id),
    );

  const hostSpec = HOST_METRIC_SPECS[view.metric];
  const hasCurrentHosts = currentDevices.some((d) => isHost(d));
  const hasHistoricalHostSeries = Boolean(
    bucketsResp?.devices.some((d) =>
      d.series.some((s) => s.capability === hostSpec.capability && s.points.length > 0),
    ),
  );
  const showHostHistory =
    hasCurrentHosts ||
    hasHistoricalHostSeries ||
    (bucketsState === "error" && currentDevices.length === 0);

  const hasCurrentClimate = currentDevices.some(
    (d) => climateSensorState(d, now, DEFAULT_MAX_AGE_MS, connected).hasClimate,
  );
  const hasHistoricalClimateSeries = Boolean(
    bucketsResp?.devices.some((d) =>
      d.series.some(
        (s) => (ALL_CLIMATE_CAPABILITIES as readonly string[]).includes(s.capability) && s.points.length > 0,
      ),
    ),
  );
  const showClimateHistory = hasCurrentClimate || hasHistoricalClimateSeries;
  // Promise "Past readings remain available below." ONLY when actual telemetry samples exist (A8).
  const hasActualPastReadings = hasHistoricalHostSeries || hasHistoricalClimateSeries;
  const currentDeviceIdsSet = new Set(currentDevices.map((d) => d.id));
  // Every C1 occupant is noted exactly once: beside the chart of its kind when that chart exists, otherwise on its own.
  // Notes compare C1 spans with C1's own clipped window and wait for the readings, because they speak about them.
  const noteOwner = (id: number): "host" | "climate" | "none" => {
    const d = deviceById.get(id);
    if (showHostHistory && (!d || isHost(d))) return "host";
    if (showClimateHistory && (!d || climateSensorState(d, now, DEFAULT_MAX_AGE_MS, connected).hasClimate)) return "climate";
    return "none";
  };
  const windowNoteOwner = showHostHistory ? "host" : showClimateHistory ? "climate" : "none";
  const idsWithReadings = new Set(
    (bucketsResp?.devices ?? []).filter((d) => d.series.some((x) => x.samples > 0)).map((d) => d.device),
  );
  const visitNotesFor = (owner: "host" | "climate" | "none") =>
    bucketsState === "loaded"
      ? buildC1VisitNotes(
          placementsResp,
          currentDeviceIdsSet,
          (id) => deviceById.get(id)?.name ?? `Device #${id}`,
          placementsResp?.from ?? bucketWindow.from,
          idsWithReadings,
          (id) => noteOwner(id) === owner,
          windowNoteOwner === owner,
        )
      : [];
  const standaloneVisitNotes = visitNotesFor("none");
  // Without a chart nobody else states that the readings are still loading or have failed, so the page does.
  const standaloneReadingsState = windowNoteOwner === "none" && bucketsState !== "loaded" ? bucketsState : null;
  const historyChecked = bucketsState === "loaded" && activePlacements.state === "loaded";
  const historyFailed = bucketsState === "error" || activePlacements.state === "error";
  const standalonePlacementError = windowNoteOwner === "none" && activePlacements.state === "error";

  // Only a boolean counts: an absent flag is "not known" and keeps Delete locked with Retry (A11).
  const occupancyFlag: unknown = activePlacements.state === "loaded" ? placementsResp?.place?.ever_occupied : null;
  const everOccupied = typeof occupancyFlag === "boolean" ? occupancyFlag : null;

  return (
    <div className="plc-stack">
      <div>
        <nav className="plc-crumbs" aria-label="Place hierarchy">
          <a href={locationsIndexHash(view)}>
            <PlaceIcon name="locations" size={14} /> Locations
          </a>
          {(place.room || place.direct) && place.site && (
            <>
              <PlaceIcon name="next" size={13} />
              <a href={placeHash(String(place.site.id), view)}>{place.site.name}</a>
            </>
          )}
          <PlaceIcon name="next" size={13} />
          <span aria-current="page">{place.name}</span>
        </nav>

        <header className="page-title">
          <div>
            <h1 tabIndex={-1}>{place.name}</h1>
            <div className="plc-fragments">
              <span>{plural(currentDevices.length, "device")}</span>
              <span>
                <PlaceHealthSummary
                  devices={currentDevices}
                  connected={connected}
                  healthOf={healthOf}
                  now={now}
                />
              </span>
              {wholeSite && <span>{plural(siteRooms.length, "room")}</span>}
              <span>{formatClockWithTz(now)}</span>
            </div>
          </div>
          <div className="plc-actions">
            <button
              type="button"
              className="button"
              aria-label="Find a place or device"
              aria-haspopup="dialog"
              onClick={() => setShowFind(true)}
            >
              <PlaceIcon name="find" size={15} /> Find
            </button>
            {catalog.can_manage &&
              (place.site && !place.direct ? (
                <button
                  ref={manageBtnRef}
                  type="button"
                  className="button"
                  aria-haspopup="dialog"
                  disabled={!canEdit}
                  onClick={() => {
                    onClearDialogError();
                    setShowManage(true);
                  }}
                >
                  <PlaceIcon name="room" size={15} /> Manage
                </button>
              ) : (
                <a className="button" href={manageLocationsHash()}>
                  <PlaceIcon name="room" size={15} /> Manage
                </a>
              ))}
            {canAddCandidates && (
              <button
                type="button"
                className="button button-primary"
                disabled={!canEdit}
                aria-label={`Add devices · ${place.label}`}
                onClick={() => {
                  onClearDialogError();
                  setBulkMode("in");
                }}
              >
                <PlaceIcon name="plus" size={15} /> Add devices
              </button>
            )}
          </div>
        </header>
      </div>

      <MoveUndoBanner
        undo={undo}
        busy={busy}
        onUndo={onUndoMove}
        onDismiss={onDismissUndo}
        placeHref={(path) => placeHash(path, view)}
      />

      {wholeSite && (
        <div className="plc-rooms-nav">
          <nav ref={roomsNavRef} aria-label="Rooms and site-only devices">
            {childPlaces.map((child) => (
              <a
                key={child.path}
                href={placeHash(child.path, view)}
                data-room-id={child.room?.id}
                data-room-name={child.name}
              >
                <PlaceIcon name={child.direct ? "home" : "door"} size={15} />
                <span>{child.name}</span>
                <span className="plc-count">{child.deviceIds.length}</span>
              </a>
            ))}
          </nav>
          {catalog.can_manage && (
            <button
              type="button"
              className="plc-link-btn"
              disabled={!canEdit}
              onClick={() => {
                onClearDialogError();
                setShowManage(true);
              }}
            >
              <PlaceIcon name="plus" size={14} /> Add room
            </button>
          )}
        </div>
      )}

      {currentDevices.length > 0 ? (
        <Roster
          place={place}
          catalog={catalog}
          devices={currentDevices}
          now={now}
          connected={connected}
          healthOf={healthOf}
          canEdit={canEdit}
          view={view}
          measurementsByDevice={measurementsByDevice}
          onRetryMeasurements={fetchSingleMeasurements}
          onCompareNow={() => setInspector({ at: now, metric: hasCurrentHosts ? view.metric : "Temperature" })}
          onMoveDevice={(dev) => {
            onClearDialogError();
            setMoveDevice(dev);
          }}
          onBulkMoveOut={() => {
            onClearDialogError();
            setBulkMode("out");
          }}
          onJumpHistory={() => {
            const el = document.getElementById("plc-readings") ?? readingsRef.current;
            el?.focus({ preventScroll: true });
            el?.scrollIntoView({ block: "start" });
          }}
        />
      ) : (
        <section className="panel empty">
          <h2>{place.unassigned ? "All devices assigned" : "No devices here"}</h2>
          <p className="quiet">
            {place.unassigned
              ? "Every device has a site."
              : hasActualPastReadings
                ? "Past readings remain available below."
                : place.direct
                  ? "Devices assigned to this site without a room appear here."
                  : "Add a device to start recording here."}
          </p>
          {place.site && catalog.can_manage ? (
            <button
              type="button"
              className="button"
              disabled={!canEdit || !canAddCandidates}
              onClick={() => {
                onClearDialogError();
                setBulkMode("in");
              }}
            >
              Move devices here
            </button>
          ) : (
            <a className="plc-link" href={locationsIndexHash(view)}>
              All locations <PlaceIcon name="arrow" size={14} />
            </a>
          )}
        </section>
      )}

      <div ref={readingsRef} className="plc-stack">
        {standaloneReadingsState !== null && (
          <section
            className="panel"
            id="plc-readings"
            tabIndex={-1}
            aria-label="Reading history"
            data-state={standaloneReadingsState}
          >
            <header className="panel-head">
              <h2>Reading history</h2>
              <SegmentedControl
                label="History window"
                value={view.hours}
                options={[
                  { value: 1 as PlaceHours, label: "1h" },
                  { value: 24 as PlaceHours, label: "24h" },
                ]}
                onChange={(hours) => updateView({ hours })}
              />
            </header>
            <BucketLoadNotice state={standaloneReadingsState} onRetry={() => setBucketsRetry((n) => n + 1)} />
          </section>
        )}
        {(standaloneVisitNotes.length > 0 || standalonePlacementError) && (
          <section className="panel" aria-label="Placement history notes">
            {standalonePlacementError ? (
              <div className="plc-box plc-between" role="alert">
                <span className="plc-err">Placement history could not be loaded.</span>
                <button type="button" className="plc-link-btn" onClick={() => setPlacementsRetry((n) => n + 1)}>
                  Retry
                </button>
              </div>
            ) : (
              standaloneVisitNotes.map((note) => (
                <p key={note} className="plc-history-note">
                  <PlaceIcon name="info" size={14} />
                  <span>{note}</span>
                </p>
              ))
            )}
          </section>
        )}

        {showHostHistory && (
          <HostHistory
            place={place}
            devices={devices}
            currentDevices={currentDevices}
            bucketsResponse={bucketsResp}
            bucketsState={bucketsState}
            requestedFrom={bucketWindow.from}
            bucketsAsOf={activeBuckets.asOf}
            onRetryBuckets={() => setBucketsRetry((n) => n + 1)}
            visitNotes={visitNotesFor("host")}
            placementsError={activePlacements.state === "error"}
            onRetryPlacements={() => setPlacementsRetry((n) => n + 1)}
            now={now}
            connected={connected}
            healthOf={healthOf}
            view={view}
            urlHostId={validHostId}
            rememberedTraceKey={rememberedTraceKey}
            onRememberTraceKey={onRememberTraceKey}
            onChangeMetric={(metric) => updateView({ metric })}
            onChangeHours={(hours) => updateView({ hours })}
            onChangeHostId={(hostId) => updateView({}, hostId)}
            onInspectAt={(at, metric, exact) => setInspector({ at, metric, exact })}
          />
        )}

        {showClimateHistory && (
          <ClimateHistory
            devices={devices}
            currentDevices={currentDevices}
            bucketsResponse={bucketsResp}
            bucketsState={bucketsState}
            requestedFrom={bucketWindow.from}
            bucketsAsOf={activeBuckets.asOf}
            onRetryBuckets={() => setBucketsRetry((n) => n + 1)}
            visitNotes={visitNotesFor("climate")}
            placementsError={activePlacements.state === "error"}
            onRetryPlacements={() => setPlacementsRetry((n) => n + 1)}
            connected={connected}
            now={now}
            view={view}
            onChangeClimate={(climate) => updateView({ climate })}
            onChangeHours={(hours) => updateView({ hours })}
            onInspectAt={(at, metric, exact) => setInspector({ at, metric, exact })}
          />
        )}
      </div>

      {catalog.can_manage && (
        <LocalChanges
          token={token}
          placePath={place.path}
          devices={devices}
          catalogRevision={catalog.revision}
          refreshKey={refreshKey}
          onUnauthorized={onUnauthorized}
          onAuditForbidden={onAuditForbidden}
        />
      )}

      <div className="plc-place-foot">
        <p>
          {windowNoteOwner !== "none"
            ? `Readings during placement only · ${formatClockWithTz(now)}`
            : historyChecked
              ? `Checked ${formatClockWithTz(now)}`
              : historyFailed
                ? "History not checked"
                : "Checking history…"}
        </p>
        <a className="plc-link" href={overviewHash(place.path)}>
          See on Overview <PlaceIcon name="arrow" size={14} />
        </a>
      </div>

      {showFind && (
        <FindDialog
          catalog={catalog}
          devices={devices}
          view={view}
          onClose={() => setShowFind(false)}
        />
      )}

      {showManage && catalog.can_manage && place.site && !place.direct && (
        <ManageDialog
          place={place}
          catalog={catalog}
          everOccupied={everOccupied}
          placementsLoading={activePlacements.state === "loading"}
          placementsError={activePlacements.state === "error"}
          onRetryPlacements={() => setPlacementsRetry((n) => n + 1)}
          busy={busy}
          error={dialogError}
          onSave={async (change, expectedRevision, meta) => {
            const res = await onSaveCatalogChange(change, expectedRevision);
            if (res.conflict) {
              onClearDialogError();
              setShowManage(false);
              return;
            }
            if (res.ok) {
              onClearDialogError();
              if (meta.createdRoomName) {
                pendingFocusRef.current = { kind: "room", id: res.id, name: meta.createdRoomName };
              } else if (meta.afterDeletePath !== undefined) {
                onRequestFocusHeading();
                pendingFocusRef.current = { kind: "heading" };
              } else {
                pendingFocusRef.current = { kind: "manage" };
              }
              setShowManage(false);
              if (meta.afterDeletePath !== undefined) {
                onNavigateHash(
                  meta.afterDeletePath ? placeHash(meta.afterDeletePath, view) : locationsIndexHash(view),
                );
              }
            }
          }}
          onClose={() => {
            onClearDialogError();
            setShowManage(false);
          }}
        />
      )}

      {moveDevice && catalog.can_manage && (
        <MoveDialog
          device={moveDevice}
          catalog={catalog}
          busy={busy}
          error={dialogError}
          onSubmit={async (placements, destLabel, destPath, names, expectedRevision) => {
            const res = await onMoveMany(placements, destLabel, destPath, names, expectedRevision);
            if (res.ok || res.conflict) {
              onClearDialogError();
              setMoveDevice(null);
            }
          }}
          onClose={() => {
            onClearDialogError();
            setMoveDevice(null);
          }}
        />
      )}

      {bulkMode && catalog.can_manage && (
        <BulkMoveDialog
          mode={bulkMode}
          place={place}
          catalog={catalog}
          devices={devices}
          busy={busy}
          error={dialogError}
          onSubmit={async (placements, destLabel, destPath, names, expectedRevision) => {
            const res = await onMoveMany(placements, destLabel, destPath, names, expectedRevision);
            if (res.ok || res.conflict) {
              onClearDialogError();
              setBulkMode(null);
            }
          }}
          onClose={() => {
            onClearDialogError();
            setBulkMode(null);
          }}
        />
      )}

      {inspector && (
        <InspectorDialog
          token={token}
          place={place}
          devices={devices}
          now={now}
          hours={view.hours}
          view={view}
          initialAt={inspector.at}
          initialMetric={inspector.metric}
          forceExact={Boolean(inspector.exact)}
          catalogKey={catKey}
          visibleIdsKey={visibleIdsKey}
          onUnauthorized={onUnauthorized}
          onClose={() => setInspector(null)}
        />
      )}
    </div>
  );
}
