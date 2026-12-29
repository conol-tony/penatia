import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { api, ApiError, type Device } from "../api";
import { type HostHealth, isHost } from "../host";
import type { Catalog, LocationChange } from "../locations";
import {
  ALL_CLIMATE_CAPABILITIES,
  HOST_METRIC_SPECS,
  type HostMetricKey,
} from "./metrics";
import {
  buildBucketWindow,
  climateSensorState,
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
import { BulkMoveDialog } from "./BulkMove";
import { ClimateHistory } from "./ClimateHistory";
import { FindDialog } from "./Find";
import { HostHistory } from "./HostHistory";
import { InspectorDialog } from "./Inspector";
import { LocalChanges } from "./LocalChanges";
import { ManageDialog } from "./ManageDialog";
import { MoveDialog } from "./MoveDialog";
import { Roster } from "./Roster";
import {
  formatClock,
  MoveUndoBanner,
  PlaceHealthSummary,
  PlaceIcon,
  plural,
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
  onMoveMany: (
    placements: PlaceManyEntry[],
    destinationLabel: string,
    destinationPath: string,
    deviceNames: string[],
  ) => Promise<boolean>;
  onUndoMove: () => void;
  onDismissUndo: () => void;
  onSaveCatalogChange: (change: LocationChange) => Promise<boolean>;
  onUnauthorized: () => void;
  onAuditForbidden: () => void;
  onNavigateHash: (hash: string) => void;
  onReplaceHash: (hash: string) => void;
}) {
  const visibleIds = useMemo(() => new Set(devices.map((d) => d.id)), [devices]);
  const deviceById = useMemo(() => new Map(devices.map((d) => [d.id, d])), [devices]);

  const place = useMemo(
    () => resolvePlace(catalog, placePath, visibleIds),
    [catalog, placePath, visibleIds],
  );

  // Align window once per bucket boundary so telemetry doesn't refetch every 1s tick.
  const bucketMs = view.hours === 1 ? 300_000 : 3_600_000;
  const alignedWindowTo = Math.ceil(now / bucketMs) * bucketMs;
  const bucketWindow = useMemo(
    () => buildBucketWindow(alignedWindowTo - 1, view.hours),
    [alignedWindowTo, view.hours],
  );

  const [placementsResp, setPlacementsResp] = useState<PlacePlacementsResponse | null>(null);
  const [bucketsResp, setBucketsResp] = useState<PlaceTelemetryBucketsResponse | null>(null);
  const [telemetryErr, setTelemetryErr] = useState("");

  // Modal state
  const [showFind, setShowFind] = useState(false);
  const [showManage, setShowManage] = useState(false);
  const [moveDevice, setMoveDevice] = useState<Device | null>(null);
  const [bulkMode, setBulkMode] = useState<"in" | "out" | null>(null);
  const [inspector, setInspector] = useState<{
    at: number;
    metric?: HostMetricKey | "Temperature" | "Humidity";
  } | null>(null);

  const readingsRef = useRef<HTMLDivElement>(null);

  // Fetch C1 placement history for this place (visits, known_since, ever_occupied)
  useEffect(() => {
    if (!place) return;
    const controller = new AbortController();
    api
      .locationPlacements(
        token,
        { place: place.path, from: bucketWindow.from, to: bucketWindow.to },
        controller.signal,
      )
      .then((res) => {
        if (!controller.signal.aborted) setPlacementsResp(res);
      })
      .catch((e) => {
        if (controller.signal.aborted) return;
        if (e instanceof ApiError && e.status === 401) onUnauthorized();
      });
    return () => controller.abort();
  }, [token, place?.path, bucketWindow.from, bucketWindow.to, refreshKey, onUnauthorized]);

  // Fetch C2 bucket telemetry (ONE call for this place per active metric + climate capabilities)
  useEffect(() => {
    if (!place) return;
    const controller = new AbortController();
    setTelemetryErr("");
    setBucketsResp((prev) => (prev && prev.place === place.path ? prev : null));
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
        if (!controller.signal.aborted) setBucketsResp(res);
      })
      .catch((e) => {
        if (controller.signal.aborted) return;
        if (e instanceof ApiError && e.status === 401) onUnauthorized();
        else setTelemetryErr(e instanceof Error ? e.message : "Telemetry could not be loaded.");
      });
    return () => controller.abort();
  }, [
    token,
    place?.path,
    view.metric,
    bucketWindow.from,
    bucketWindow.to,
    bucketWindow.buckets,
    refreshKey,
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

  const currentHostIds = useMemo(
    () => new Set(currentDevices.filter((d) => isHost(d)).map((d) => d.id)),
    [currentDevices],
  );

  // Drop stale `host=` from URL if that host is no longer currently in this place (Contract §5.1)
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

  if (!place) {
    return (
      <section className="panel empty">
        <h1 tabIndex={-1}>Place unavailable</h1>
        <p className="quiet">This place could not be found. It may have been deleted, or the saved link may be out of date.</p>
        <a className="plc-link" href={locationsIndexHash(view)}>
          All locations <PlaceIcon name="arrow" size={14} />
        </a>
      </section>
    );
  }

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
    devices.some((d) => {
      if (wholeSite) return !place.deviceIds.includes(d.id);
      return !place.deviceIds.includes(d.id);
    });

  const hostSpec = HOST_METRIC_SPECS[view.metric];
  const hasCurrentHosts = currentDevices.some((d) => isHost(d));
  const hasHistoricalHostSeries = Boolean(
    bucketsResp?.devices.some((d) => d.series.some((s) => s.capability === hostSpec.capability)),
  );
  const showHostHistory = hasCurrentHosts || hasHistoricalHostSeries;

  const hasCurrentClimate = currentDevices.some((d) => climateSensorState(d, now).hasClimate);
  const hasHistoricalClimateSeries = Boolean(
    bucketsResp?.devices.some((d) =>
      d.series.some((s) => (ALL_CLIMATE_CAPABILITIES as readonly string[]).includes(s.capability)),
    ),
  );
  const showClimateHistory = hasCurrentClimate || hasHistoricalClimateSeries;
  const hasAnyHistory = showHostHistory || showClimateHistory || (placementsResp?.spans.length ?? 0) > 0;

  const everOccupied = Boolean(placementsResp?.place?.ever_occupied);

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
              <span>{formatClock(now)}</span>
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
                  type="button"
                  className="button"
                  aria-haspopup="dialog"
                  disabled={!canEdit}
                  onClick={() => setShowManage(true)}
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
                onClick={() => setBulkMode("in")}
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
          <nav aria-label="Rooms and site-only devices">
            {childPlaces.map((child) => (
              <a key={child.path} href={placeHash(child.path, view)}>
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
              onClick={() => setShowManage(true)}
            >
              <PlaceIcon name="plus" size={14} /> Add room
            </button>
          )}
        </div>
      )}

      {telemetryErr && (
        <p className="notice notice-problem" role="alert">
          {telemetryErr}
        </p>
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
          onCompareNow={() => setInspector({ at: now, metric: hasCurrentHosts ? view.metric : "Temperature" })}
          onMoveDevice={(dev) => setMoveDevice(dev)}
          onBulkMoveOut={() => setBulkMode("out")}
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
              : hasAnyHistory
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
              onClick={() => setBulkMode("in")}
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
        {showHostHistory && (
          <HostHistory
            place={place}
            devices={devices}
            currentDevices={currentDevices}
            bucketsResponse={bucketsResp}
            knownSince={placementsResp?.known_since ?? null}
            now={now}
            connected={connected}
            healthOf={healthOf}
            view={view}
            urlHostId={validHostId}
            onChangeMetric={(metric) => updateView({ metric })}
            onChangeHours={(hours) => updateView({ hours })}
            onChangeHostId={(hostId) => updateView({}, hostId)}
            onInspectAt={(at, metric) => setInspector({ at, metric })}
          />
        )}

        {showClimateHistory && (
          <ClimateHistory
            devices={devices}
            currentDevices={currentDevices}
            bucketsResponse={bucketsResp}
            knownSince={placementsResp?.known_since ?? null}
            now={now}
            view={view}
            onChangeClimate={(climate) => updateView({ climate })}
            onChangeHours={(hours) => updateView({ hours })}
            onInspectAt={(at, metric) => setInspector({ at, metric })}
          />
        )}
      </div>

      {catalog.can_manage && (
        <LocalChanges
          token={token}
          placePath={place.path}
          devices={devices}
          refreshKey={refreshKey}
          onUnauthorized={onUnauthorized}
          onAuditForbidden={onAuditForbidden}
        />
      )}

      <div className="plc-place-foot">
        <p>{hasAnyHistory ? "Readings during placement only." : `Checked ${formatClock(now)}`}</p>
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
          busy={busy}
          error={dialogError}
          onSave={async (change, afterDeletePath) => {
            const ok = await onSaveCatalogChange(change);
            if (ok) {
              setShowManage(false);
              if (afterDeletePath !== undefined) {
                onNavigateHash(afterDeletePath ? placeHash(afterDeletePath, view) : locationsIndexHash(view));
              }
            }
          }}
          onClose={() => setShowManage(false)}
        />
      )}

      {moveDevice && catalog.can_manage && (
        <MoveDialog
          device={moveDevice}
          catalog={catalog}
          busy={busy}
          error={dialogError}
          onSubmit={async (placements, destLabel, destPath, names) => {
            const ok = await onMoveMany(placements, destLabel, destPath, names);
            if (ok) setMoveDevice(null);
          }}
          onClose={() => setMoveDevice(null)}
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
          onSubmit={async (placements, destLabel, destPath, names) => {
            const ok = await onMoveMany(placements, destLabel, destPath, names);
            if (ok) setBulkMode(null);
          }}
          onClose={() => setBulkMode(null)}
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
          onUnauthorized={onUnauthorized}
          onClose={() => setInspector(null)}
        />
      )}
    </div>
  );
}
