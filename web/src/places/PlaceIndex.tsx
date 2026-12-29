import { useCallback, useEffect, useMemo, useState } from "react";
import { api, ApiError, type Device } from "../api";
import { type HostHealth, isHost } from "../host";
import type { Catalog, LocationEditor } from "../locations";
import {
  ALL_CLIMATE_CAPABILITIES,
  CLIMATE_METRIC_SPECS,
  DEFAULT_MAX_AGE_MS,
  HOST_LIVE_MAX_AGE_MS,
  HOST_METRIC_SPECS,
  HOST_METRICS,
  type HostMetricKey,
  type PlaceHours,
  formatMetricNumber,
  scaleMetricValue,
  seriesColorForDevice,
} from "./metrics";
import {
  buildBucketWindow,
  catalogVersionKey,
  climateSensorState,
  readCurrentHostMetric,
  resolvePlace,
  type PlaceManyEntry,
  type PlaceTelemetryBucketsResponse,
  type ResolvedPlace,
} from "./placeModel";
import {
  auditLocationsHash,
  deviceHash,
  locationsIndexHash,
  manageLocationsHash,
  placeHash,
  type PlaceViewQuery,
} from "./routes";
import { BulkMoveDialog } from "./BulkMove";
import { FindDialog } from "./Find";
import { MoveDialog } from "./MoveDialog";
import {
  formatClock,
  formatClockWithTz,
  MiniSpark,
  MoveUndoBanner,
  PlaceHealthSummary,
  PlaceIcon,
  plural,
  RoomVignette,
  SegmentedControl,
  StatusBadge,
  summarizeDevicePlaceStatus,
  type UndoMoveState,
} from "./ui";

function sparkValuesFromBuckets(
  resp: PlaceTelemetryBucketsResponse | undefined,
  deviceId: number,
  capability: string,
  bucketCount: number,
  endpoint?: number,
): (number | null)[] {
  const arr = Array<number | null>(bucketCount).fill(null);
  if (!resp) return arr;
  const dev = resp.devices.find((d) => d.device === deviceId);
  if (!dev) return arr;
  const s =
    endpoint !== undefined
      ? dev.series.find((x) => x.capability === capability && x.endpoint === endpoint)
      : dev.series.find((x) => x.capability === capability);
  if (!s) return arr;
  for (const pt of s.points) {
    const idx = pt[0];
    if (idx >= 0 && idx < bucketCount) {
      arr[idx] = scaleMetricValue(pt[1], s.kind);
    }
  }
  return arr;
}

type TileFetchState = "loading" | "error" | "loaded";

export function PlaceIndex({
  token,
  catalog,
  devices,
  view,
  now,
  connected,
  healthOf,
  canEdit,
  busy,
  dialogError,
  undo,
  refreshKey,
  onClearDialogError,
  onMoveMany,
  onUndoMove,
  onDismissUndo,
  onEditCatalog,
  onUnauthorized,
  onReplaceHash,
}: {
  token: string;
  catalog: Catalog;
  devices: readonly Device[];
  view: PlaceViewQuery;
  now: number;
  connected: boolean;
  healthOf: (d: Device) => HostHealth | undefined;
  canEdit: boolean;
  busy: boolean;
  dialogError: string;
  undo: UndoMoveState | null;
  refreshKey: number;
  onClearDialogError: () => void;
  onMoveMany: (
    placements: PlaceManyEntry[],
    destinationLabel: string,
    destinationPath: string,
    deviceNames: string[],
    expectedRevision: number,
  ) => Promise<{ ok: boolean; conflict?: boolean }>;
  onUndoMove: () => void;
  onDismissUndo: () => void;
  onEditCatalog: (editor: LocationEditor) => void;
  onUnauthorized: () => void;
  onReplaceHash: (hash: string) => void;
}) {
  const visibleIds = useMemo(() => new Set(devices.map((d) => d.id)), [devices]);
  const deviceById = useMemo(() => new Map(devices.map((d) => [d.id, d])), [devices]);

  const unassignedPlace = useMemo(
    () => resolvePlace(catalog, "unassigned", visibleIds)!,
    [catalog, visibleIds],
  );
  // Count ONLY confirmed placements with a non-null site_id (never subtract unassigned from devices.length, A9).
  const placedCount = useMemo(
    () => catalog.placements.filter((p) => visibleIds.has(p.device_id) && p.site_id !== null).length,
    [catalog.placements, visibleIds],
  );
  const pendingCount = useMemo(() => {
    const knownPlacementIds = new Set(catalog.placements.map((p) => p.device_id));
    return devices.filter((d) => !knownPlacementIds.has(d.id)).length;
  }, [catalog.placements, devices]);

  // Climate coverage: rooms with current fresh climate data (excludes site-only sensors, offline, null values).
  const climateRoomsFresh = useMemo(() => {
    let count = 0;
    for (const room of catalog.rooms) {
      const p = resolvePlace(catalog, `${room.site_id}/${room.id}`, visibleIds);
      if (!p) continue;
      const hasFresh = p.deviceIds.some((id) => {
        const d = deviceById.get(id);
        return d ? climateSensorState(d, now, DEFAULT_MAX_AGE_MS, connected).fresh : false;
      });
      if (hasFresh) count++;
    }
    return count;
  }, [catalog, visibleIds, deviceById, now, connected]);

  // Occupied tiles and their required telemetry capabilities (stable plan key so effect has exhaustive deps, F24).
  const tilePlans = useMemo(() => {
    const places: ResolvedPlace[] = [];
    for (const site of catalog.sites) {
      for (const room of catalog.rooms.filter((r) => r.site_id === site.id)) {
        const rp = resolvePlace(catalog, `${site.id}/${room.id}`, visibleIds);
        if (rp && rp.deviceIds.length > 0) places.push(rp);
      }
      const dp = resolvePlace(catalog, `${site.id}/direct`, visibleIds);
      if (dp && dp.deviceIds.length > 0) places.push(dp);
    }
    if (unassignedPlace.deviceIds.length > 0) places.push(unassignedPlace);
    return places.map((p) => {
      const tileDevs = p.deviceIds
        .map((id) => deviceById.get(id))
        .filter((d): d is Device => Boolean(d));
      const hasHost = tileDevs.some((d) => isHost(d));
      const hasClim = tileDevs.some((d) =>
        d.endpoints.some((ep) =>
          ep.capabilities.some((c) => c.id === "0x0402/0x0000" || c.id === "0x0405/0x0000"),
        ),
      );
      return { path: p.path, hasHost, hasClim };
    });
  }, [catalog, visibleIds, unassignedPlace, deviceById]);

  const tilePlansKey = useMemo(
    () => tilePlans.map((t) => `${t.path}:${t.hasHost ? 1 : 0}${t.hasClim ? 1 : 0}`).join("|"),
    [tilePlans],
  );

  const bucketMs = view.hours === 1 ? 300_000 : 3_600_000;
  const alignedWindowTo = Math.ceil(now / bucketMs) * bucketMs;
  const minuteEpoch = Math.floor(now / 60_000);
  const bucketWindow = useMemo(
    () => buildBucketWindow(alignedWindowTo - 1, view.hours),
    [alignedWindowTo, view.hours],
  );

  const catKey = useMemo(() => catalogVersionKey(catalog), [catalog]);
  const tileReqKey = `${tilePlansKey}|${view.metric}|${bucketWindow.from}|${bucketWindow.to}|${catKey}`;
  const [tileRetry, setTileRetry] = useState(0);
  const [tileState, setTileState] = useState<{
    key: string;
    data: Map<string, PlaceTelemetryBucketsResponse>;
    statusByPath: Map<string, TileFetchState>;
  }>(() => ({ key: "", data: new Map(), statusByPath: new Map() }));

  // Fetch ONE C2 bucket request per occupied place shown (never one per device).
  useEffect(() => {
    const parsedPlans = tilePlansKey
      ? tilePlansKey.split("|").map((chunk) => {
          const [path, flags] = chunk.split(":");
          return { path: path!, hasHost: flags?.[0] === "1", hasClim: flags?.[1] === "1" };
        })
      : [];

    if (parsedPlans.length === 0) {
      setTileState({ key: tileReqKey, data: new Map(), statusByPath: new Map() });
      return;
    }

    const controller = new AbortController();
    const spec = HOST_METRIC_SPECS[view.metric];

    setTileState((prev) => {
      if (prev.key === tileReqKey) return prev;
      const loadingMap = new Map<string, TileFetchState>();
      for (const p of parsedPlans) loadingMap.set(p.path, "loading");
      return { key: tileReqKey, data: new Map(), statusByPath: loadingMap };
    });

    Promise.all(
      parsedPlans.map(async (p) => {
        const caps: string[] = [];
        const ratios: string[] = [];
        if (p.hasHost) {
          if (spec.kind === "capability") caps.push(spec.capability);
          else ratios.push(spec.capability);
        }
        if (p.hasClim) {
          caps.push(...ALL_CLIMATE_CAPABILITIES);
        }
        if (caps.length === 0 && ratios.length === 0) {
          return { path: p.path, ok: true as const, res: null };
        }
        try {
          const res = await api.placeTelemetryBuckets(
            token,
            {
              place: p.path,
              capabilities: caps.length > 0 ? caps : undefined,
              ratios: ratios.length > 0 ? ratios : undefined,
              from: bucketWindow.from,
              to: bucketWindow.to,
              buckets: bucketWindow.buckets,
            },
            controller.signal,
          );
          return { path: p.path, ok: true as const, res };
        } catch (e) {
          if (controller.signal.aborted) return null;
          if (e instanceof ApiError && e.status === 401) onUnauthorized();
          return { path: p.path, ok: false as const, res: null };
        }
      }),
    ).then((results) => {
      if (controller.signal.aborted) return;
      const nextData = new Map<string, PlaceTelemetryBucketsResponse>();
      const nextStatus = new Map<string, TileFetchState>();
      for (const r of results) {
        if (!r) continue;
        if (r.ok) {
          nextStatus.set(r.path, "loaded");
          if (r.res) nextData.set(r.path, r.res);
        } else {
          nextStatus.set(r.path, "error");
        }
      }
      setTileState({ key: tileReqKey, data: nextData, statusByPath: nextStatus });
    });

    return () => controller.abort();
  }, [
    token,
    tilePlansKey,
    tileReqKey,
    view.metric,
    bucketWindow.from,
    bucketWindow.to,
    bucketWindow.buckets,
    tileRetry,
    refreshKey,
    minuteEpoch,
    onUnauthorized,
  ]);

  const activeTiles = tileState.key === tileReqKey ? tileState : null;
  const tileBuckets = activeTiles?.data ?? new Map<string, PlaceTelemetryBucketsResponse>();
  const getTileStatus = (path: string): TileFetchState =>
    activeTiles?.statusByPath.get(path) ?? "loading";

  const [showFind, setShowFind] = useState(false);
  const [moveDevice, setMoveDevice] = useState<Device | null>(null);
  const [bulkTarget, setBulkTarget] = useState<{ mode: "in" | "out"; place: ResolvedPlace } | null>(null);

  const updateView = useCallback(
    (patch: Partial<PlaceViewQuery>) => {
      onReplaceHash(locationsIndexHash({ ...view, ...patch }));
    },
    [view, onReplaceHash],
  );

  const metricOpts = useMemo(() => ({ now, connected, maxAgeMs: HOST_LIVE_MAX_AGE_MS }), [now, connected]);
  const hostDevices = devices.filter((d) => isHost(d));
  const onlineHosts = hostDevices.filter((d) => {
    const st = summarizeDevicePlaceStatus(d, connected, healthOf(d), now);
    return !st.offline && !st.unknown;
  });
  const reportingMetricHosts = hostDevices.filter((d) => {
    const st = summarizeDevicePlaceStatus(d, connected, healthOf(d), now);
    return !st.offline && !st.noData && !st.unknown && readCurrentHostMetric(d, view.metric, metricOpts) !== null;
  });
  const climateDevices = devices.filter(
    (d) => climateSensorState(d, now, DEFAULT_MAX_AGE_MS, connected).hasClimate,
  );
  const anyStaleClimate = climateDevices.some((d) => {
    const c = climateSensorState(d, now, DEFAULT_MAX_AGE_MS, connected);
    return !c.fresh || c.anyStale;
  });

  const hostSpec = HOST_METRIC_SPECS[view.metric];

  const renderClimateEndpoints = (
    device: Device,
    resp: PlaceTelemetryBucketsResponse | undefined,
    tileStatus: TileFetchState,
    st: ReturnType<typeof summarizeDevicePlaceStatus>,
  ) => {
    const climate = climateSensorState(device, now, DEFAULT_MAX_AGE_MS, connected);
    // Offline, noData, unknown, or stale climate sensors MUST NOT show old values under "Now" (F6, A2, A10).
    if (st.offline) {
      return (
        <small className="quiet">
          {st.reportAt ? `Offline · last report ${formatClock(st.reportAt)}` : "Offline"}
        </small>
      );
    }
    if (st.unknown) {
      return <small className="quiet">Availability unknown</small>;
    }
    if (st.noData || !climate.fresh) {
      return (
        <small className="quiet">
          {climate.latestAt
            ? `No current climate readings · last report ${formatClock(climate.latestAt)}`
            : "No current climate readings"}
        </small>
      );
    }
    return climate.endpoints.map((ep) => {
      if (!ep.fresh) {
        return (
          <div key={ep.endpoint} className="quiet small">
            {climate.endpoints.length > 1 ? `${ep.label} · ` : ""}
            {ep.latestAt ? `Stale · last report ${formatClock(ep.latestAt)}` : "No current climate readings"}
          </div>
        );
      }
      return (
        <div key={ep.endpoint}>
          {ep.temp &&
            (ep.temp.fresh ? (
              <div className="plc-sensors-row">
                <span>{climate.endpoints.length > 1 ? `${ep.label} · Temp` : "Temperature"}</span>
                {tileStatus === "loaded" ? (
                  <MiniSpark
                    values={sparkValuesFromBuckets(
                      resp,
                      device.id,
                      CLIMATE_METRIC_SPECS.temperature.capability,
                      bucketWindow.buckets,
                      ep.endpoint,
                    )}
                    color="var(--temperature)"
                    ariaLabel={`${device.name} temperature ${view.hours}h bucket average`}
                  />
                ) : (
                  <span className="quiet small">{tileStatus === "loading" ? "…" : ""}</span>
                )}
                <b className="num">{formatMetricNumber(ep.temp.value, ep.temp.unit)}</b>
              </div>
            ) : (
              <div className="plc-sensors-row">
                <span>{climate.endpoints.length > 1 ? `${ep.label} · Temp` : "Temperature"}</span>
                <span className="quiet small">
                  {ep.temp.reportedAt !== null ? `Stale · ${formatClock(ep.temp.reportedAt)}` : "Stale"}
                </span>
                <b className="num">—</b>
              </div>
            ))}
          {ep.humidity &&
            (ep.humidity.fresh ? (
              <div className="plc-sensors-row">
                <span>{climate.endpoints.length > 1 ? `${ep.label} · Humidity` : "Humidity"}</span>
                {tileStatus === "loaded" ? (
                  <MiniSpark
                    values={sparkValuesFromBuckets(
                      resp,
                      device.id,
                      CLIMATE_METRIC_SPECS.humidity.capability,
                      bucketWindow.buckets,
                      ep.endpoint,
                    )}
                    color="var(--humidity)"
                    ariaLabel={`${device.name} humidity ${view.hours}h bucket average`}
                  />
                ) : (
                  <span className="quiet small">{tileStatus === "loading" ? "…" : ""}</span>
                )}
                <b className="num">{formatMetricNumber(ep.humidity.value, ep.humidity.unit)}</b>
              </div>
            ) : (
              <div className="plc-sensors-row">
                <span>{climate.endpoints.length > 1 ? `${ep.label} · Humidity` : "Humidity"}</span>
                <span className="quiet small">
                  {ep.humidity.reportedAt !== null ? `Stale · ${formatClock(ep.humidity.reportedAt)}` : "Stale"}
                </span>
                <b className="num">—</b>
              </div>
            ))}
        </div>
      );
    });
  };

  const renderDevicePreview = (device: Device, p: ResolvedPlace) => {
    const st = summarizeDevicePlaceStatus(device, connected, healthOf(device), now);
    const host = isHost(device);
    const climate = climateSensorState(device, now, DEFAULT_MAX_AGE_MS, connected);
    const resp = tileBuckets.get(p.path);
    const tStatus = getTileStatus(p.path);

    if (climate.hasClimate && !host) {
      return (
        <a key={device.id} href={deviceHash(device.id, view, true)} className="plc-sensors-link">
          <div className="plc-between">
            <span>{device.name}</span>
            {st.hasIssue && <StatusBadge tone={st.tone} label={st.label} />}
          </div>
          {renderClimateEndpoints(device, resp, tStatus, st)}
        </a>
      );
    }

    const curVal = readCurrentHostMetric(device, view.metric, metricOpts);
    const missing = st.offline || st.noData || st.unknown || curVal === null;
    const spark = sparkValuesFromBuckets(resp, device.id, hostSpec.capability, bucketWindow.buckets);
    return (
      <a key={device.id} className="plc-peek" data-host={device.id} href={deviceHash(device.id, view, true)}>
        <span>
          <span>{device.name}</span>
          {st.hasIssue && (
            <div>
              <StatusBadge tone={st.tone} label={st.offline && st.reportAt ? `Offline · ${formatClock(st.reportAt)}` : st.label} />
            </div>
          )}
          {climate.hasClimate && (
            <div className="quiet small">
              {climate.endpoints.map((ep) => (
                <span key={ep.endpoint} className="plc-inline">
                  {ep.label}:{" "}
                  {st.offline ? (
                    "Offline"
                  ) : !ep.temp && !ep.humidity ? (
                    "No current climate"
                  ) : (
                    <>
                      {ep.temp &&
                        (ep.temp.fresh
                          ? formatMetricNumber(ep.temp.value, ep.temp.unit)
                          : ep.temp.reportedAt !== null
                            ? `Temp stale · ${formatClock(ep.temp.reportedAt)}`
                            : "Temp stale")}
                      {ep.temp && ep.humidity ? " · " : ""}
                      {ep.humidity &&
                        (ep.humidity.fresh
                          ? formatMetricNumber(ep.humidity.value, ep.humidity.unit)
                          : ep.humidity.reportedAt !== null
                            ? `Humidity stale · ${formatClock(ep.humidity.reportedAt)}`
                            : "Humidity stale")}
                    </>
                  )}
                </span>
              ))}
            </div>
          )}
        </span>
        {missing ? (
          <>
            <span />
            <b className="num">—</b>
          </>
        ) : (
          <>
            {tStatus === "loaded" ? (
              <MiniSpark
                values={spark}
                color={seriesColorForDevice(device.id)}
                domain={curVal.unit === "%" ? [0, 100] : undefined}
                ariaLabel={`${device.name} ${view.metric} ${view.hours}h bucket average`}
              />
            ) : (
              <span className="quiet small">{tStatus === "loading" ? "Loading…" : ""}</span>
            )}
            <b className="num">{formatMetricNumber(curVal.value, curVal.unit)}</b>
          </>
        )}
      </a>
    );
  };

  const renderRoomTile = (p: ResolvedPlace) => {
    const tileDevs = p.deviceIds.map((id) => deviceById.get(id)).filter((d): d is Device => Boolean(d));
    if (tileDevs.length === 0) {
      return (
        <div className="plc-empty-room" key={p.path}>
          <a className="plc-empty-room-head" href={placeHash(p.path, view)}>
            <PlaceIcon name="door" size={16} />
            <h3>
              {p.name} <PlaceIcon name="next" size={14} />
            </h3>
            <small className="quiet">Empty</small>
          </a>
          {catalog.can_manage && devices.length > 0 && (
            <button
              type="button"
              className="plc-link-btn"
              disabled={!canEdit}
              aria-label={`Add devices · ${p.label}`}
              onClick={() => {
                onClearDialogError();
                setBulkTarget({ mode: "in", place: p });
              }}
            >
              <PlaceIcon name="plus" size={14} /> Add devices
            </button>
          )}
        </div>
      );
    }

    const tileHosts = tileDevs.filter((d) => isHost(d));
    const reportingTileHosts = tileHosts.filter((d) => {
      const st = summarizeDevicePlaceStatus(d, connected, healthOf(d), now);
      return !st.offline && !st.noData && !st.unknown && readCurrentHostMetric(d, view.metric, metricOpts) !== null;
    });
    const missingSomeHosts = tileHosts.length > 0 && reportingTileHosts.length < tileHosts.length;
    const tStatus = getTileStatus(p.path);

    return (
      <section className="panel plc-room-tile" key={p.path} data-tile-state={tStatus}>
        <a className="plc-room-head" href={placeHash(p.path, view)}>
          <div>
            <h3>
              {p.name} <PlaceIcon name="next" size={15} />
            </h3>
            <PlaceHealthSummary devices={tileDevs} connected={connected} healthOf={healthOf} now={now} />
          </div>
          <RoomVignette name={p.name} />
        </a>
        <div className="plc-tile-label">
          <span>{tileHosts.length > 0 ? (tileHosts.length !== tileDevs.length ? "Device" : "Host") : "Climate"}</span>
          <span>
            {view.hours}h bucket avg · {tileHosts.length > 0 ? `${view.metric} now` : "Now"}
          </span>
        </div>
        {tStatus === "error" && (
          <div className="plc-between plc-tile-note" role="alert">
            <span className="plc-err">Readings could not be loaded.</span>
            <button type="button" className="plc-link-btn" onClick={() => setTileRetry((n) => n + 1)}>
              Retry
            </button>
          </div>
        )}
        {tileDevs.map((d) => renderDevicePreview(d, p))}
        {missingSomeHosts && (
          <p className="plc-tile-note">
            {reportingTileHosts.length} of {tileHosts.length} hosts reporting {view.metric}
          </p>
        )}
      </section>
    );
  };

  return (
    <div className="plc-home">
      <header className="page-title">
        <div>
          <h1 tabIndex={-1}>Locations</h1>
          <div className="plc-fragments">
            <span>{plural(catalog.sites.length, "site")}</span>
            <span>{plural(catalog.rooms.length, "room")}</span>
            <span>
              <PlaceHealthSummary devices={devices} connected={connected} healthOf={healthOf} now={now} />
            </span>
            <span>
              {placedCount} of {devices.length} placed
            </span>
            {pendingCount > 0 && <span>{plural(pendingCount, "pending placement")}</span>}
            {catalog.rooms.length > 0 && (
              <span>
                {climateRoomsFresh} of {catalog.rooms.length} rooms with current climate data
              </span>
            )}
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
          {catalog.can_manage && (
            <a className="button" href={manageLocationsHash()}>
              <PlaceIcon name="room" size={15} /> Manage
            </a>
          )}
          {unassignedPlace.deviceIds.length > 0 && (
            <a className="button plc-un-quick" href={placeHash("unassigned", view)}>
              Unassigned · {unassignedPlace.deviceIds.length}
            </a>
          )}
        </div>
      </header>

      <MoveUndoBanner
        undo={undo}
        busy={busy}
        onUndo={onUndoMove}
        onDismiss={onDismissUndo}
        placeHref={(path) => placeHash(path, view)}
      />

      {catalog.sites.length === 0 ? (
        <section className="panel empty">
          <h2>No sites yet</h2>
          <p className="quiet">
            {catalog.can_manage
              ? "Devices can be assigned once a site exists."
              : "No sites are visible to you."}
          </p>
          {catalog.can_manage && (
            <button
              type="button"
              className="button button-primary"
              disabled={!canEdit}
              onClick={() => onEditCatalog({ op: "create_site" })}
            >
              New site
            </button>
          )}
        </section>
      ) : (
        <>
          <div className="plc-signals">
            <div>
              <h2>Device readings</h2>
              <p>
                {onlineHosts.length} of {hostDevices.length} hosts online ·{" "}
                {reportingMetricHosts.length} of {hostDevices.length} reporting {view.metric} ·{" "}
                {climateDevices.length === 0
                  ? "No climate sensors"
                  : anyStaleClimate
                    ? "Climate stale"
                    : plural(climateDevices.length, "climate sensor")}
              </p>
            </div>
            <div className="plc-actions">
              <SegmentedControl
                label="Host metric"
                value={view.metric}
                options={HOST_METRICS.map((m) => ({ value: m, label: m }))}
                onChange={(metric: HostMetricKey) => updateView({ metric })}
              />
              <SegmentedControl
                label="History window"
                value={view.hours}
                options={[
                  { value: 1 as PlaceHours, label: "1h" },
                  { value: 24 as PlaceHours, label: "24h" },
                ]}
                onChange={(hours: PlaceHours) => updateView({ hours })}
              />
            </div>
          </div>

          {catalog.sites.map((site) => {
            const sitePlace = resolvePlace(catalog, String(site.id), visibleIds)!;
            const rooms = catalog.rooms
              .filter((r) => r.site_id === site.id)
              .map((r) => resolvePlace(catalog, `${site.id}/${r.id}`, visibleIds)!)
              .filter(Boolean);
            const direct = resolvePlace(catalog, `${site.id}/direct`, visibleIds)!;
            const children = direct.deviceIds.length > 0 ? [...rooms, direct] : rooms;
            const occupied = children.filter((c) => c.deviceIds.length > 0);
            const emptyRooms = children.filter((c) => c.deviceIds.length === 0);

            return (
              <section className="plc-site-set" key={site.id}>
                <div className="plc-site-head">
                  <a href={placeHash(sitePlace.path, view)}>
                    <PlaceIcon name="home" size={20} />
                    <h2>{site.name}</h2>
                    <PlaceIcon name="next" size={16} />
                  </a>
                  <span className="quiet small">
                    {plural(rooms.length, "room")} · {plural(sitePlace.deviceIds.length, "device")}
                  </span>
                  <a className="plc-link plc-site-end" href={placeHash(sitePlace.path, view)}>
                    View site <PlaceIcon name="arrow" size={14} />
                  </a>
                </div>
                {children.length > 0 ? (
                  <div className="plc-room-grid">
                    {occupied.map(renderRoomTile)}
                    {emptyRooms.map(renderRoomTile)}
                  </div>
                ) : (
                  <section className="panel empty">
                    <h3>No rooms yet</h3>
                    <p className="quiet">Assign a device directly or create a room.</p>
                    <a className="plc-link" href={placeHash(sitePlace.path, view)}>
                      Open site <PlaceIcon name="arrow" size={14} />
                    </a>
                  </section>
                )}
              </section>
            );
          })}
        </>
      )}

      <section className="panel">
        <div className="plc-site-head">
          <a href={placeHash("unassigned", view)}>
            <PlaceIcon name="pending" size={19} />
            <h2>Unassigned</h2>
            <PlaceIcon name="next" size={16} />
          </a>
          <span className="quiet small">
            {unassignedPlace.deviceIds.length > 0
              ? `${plural(unassignedPlace.deviceIds.length, "device")} · Outside all sites`
              : "All devices assigned"}
          </span>
          {catalog.can_manage && unassignedPlace.deviceIds.length > 1 && catalog.sites.length > 0 && (
            <button
              type="button"
              className="button plc-site-end"
              disabled={!canEdit}
              onClick={() => {
                onClearDialogError();
                setBulkTarget({ mode: "out", place: unassignedPlace });
              }}
            >
              <PlaceIcon name="move" size={15} /> Move devices
            </button>
          )}
        </div>

        {unassignedPlace.deviceIds.length > 0 && getTileStatus("unassigned") === "error" && (
          <div className="plc-between plc-tile-note" role="alert">
            <span className="plc-err">Readings could not be loaded.</span>
            <button type="button" className="plc-link-btn" onClick={() => setTileRetry((n) => n + 1)}>
              Retry
            </button>
          </div>
        )}

        {unassignedPlace.deviceIds.map((id) => {
          const device = deviceById.get(id);
          if (!device) return null;
          const st = summarizeDevicePlaceStatus(device, connected, healthOf(device), now);
          const host = isHost(device);
          const climate = climateSensorState(device, now, DEFAULT_MAX_AGE_MS, connected);
          const curVal = host ? readCurrentHostMetric(device, view.metric, metricOpts) : null;
          const unStatus = getTileStatus("unassigned");
          const spark = sparkValuesFromBuckets(
            tileBuckets.get("unassigned"),
            device.id,
            hostSpec.capability,
            bucketWindow.buckets,
          );
          return (
            <div className="plc-unassigned-row" key={device.id}>
              <a className="plc-device-title" href={deviceHash(device.id, view, true)}>
                <span>{device.name}</span>
                <StatusBadge
                  tone={st.tone}
                  label={st.offline && st.reportAt ? `Offline · ${formatClock(st.reportAt)}` : st.label}
                />
              </a>
              <div className="plc-actions">
                <div className="plc-unread">
                  {st.offline || st.noData || st.unknown ? (
                    <span>—</span>
                  ) : host && curVal !== null ? (
                    <>
                      <span>{view.metric}</span>
                      {unStatus === "loaded" && (
                        <MiniSpark
                          values={spark}
                          color={seriesColorForDevice(device.id)}
                          domain={curVal.unit === "%" ? [0, 100] : undefined}
                          ariaLabel={`${device.name} ${view.metric} ${view.hours}h bucket average`}
                        />
                      )}
                      <b className="num">{formatMetricNumber(curVal.value, curVal.unit)}</b>
                    </>
                  ) : climate.hasClimate ? (
                    climate.fresh ? (
                      climate.endpoints.map((ep) => (
                        <span key={ep.endpoint} className="plc-inline">
                          {climate.endpoints.length > 1 && <span>{ep.label}</span>}
                          {ep.temp &&
                            (ep.temp.fresh ? (
                              <b className="num">{formatMetricNumber(ep.temp.value, ep.temp.unit)}</b>
                            ) : (
                              <span className="quiet small">
                                {ep.temp.reportedAt !== null
                                  ? `Temp stale · ${formatClock(ep.temp.reportedAt)}`
                                  : "Temp stale"}
                              </span>
                            ))}
                          {ep.humidity &&
                            (ep.humidity.fresh ? (
                              <b className="num">{formatMetricNumber(ep.humidity.value, ep.humidity.unit)}</b>
                            ) : (
                              <span className="quiet small">
                                {ep.humidity.reportedAt !== null
                                  ? `Humidity stale · ${formatClock(ep.humidity.reportedAt)}`
                                  : "Humidity stale"}
                              </span>
                            ))}
                        </span>
                      ))
                    ) : (
                      <span className="quiet small">No current climate readings</span>
                    )
                  ) : (
                    <span>—</span>
                  )}
                </div>
                {catalog.can_manage && catalog.sites.length > 0 && (
                  <button
                    type="button"
                    className="button"
                    disabled={!canEdit}
                    aria-label={`Set location for ${device.name}`}
                    onClick={() => {
                      onClearDialogError();
                      setMoveDevice(device);
                    }}
                  >
                    Set location
                  </button>
                )}
              </div>
            </div>
          );
        })}
      </section>

      <div className="plc-place-foot">
        <p>
          Online means connected to the gateway. Trends show bucket averages during placement · {formatClockWithTz(now)}.
        </p>
        {catalog.can_manage && (
          <a className="plc-link" href={auditLocationsHash()}>
            <PlaceIcon name="history" size={14} /> View audit
          </a>
        )}
      </div>

      {showFind && (
        <FindDialog
          catalog={catalog}
          devices={devices}
          view={view}
          onClose={() => setShowFind(false)}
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

      {bulkTarget && catalog.can_manage && (
        <BulkMoveDialog
          mode={bulkTarget.mode}
          place={bulkTarget.place}
          catalog={catalog}
          devices={devices}
          busy={busy}
          error={dialogError}
          onSubmit={async (placements, destLabel, destPath, names, expectedRevision) => {
            const res = await onMoveMany(placements, destLabel, destPath, names, expectedRevision);
            if (res.ok || res.conflict) {
              onClearDialogError();
              setBulkTarget(null);
            }
          }}
          onClose={() => {
            onClearDialogError();
            setBulkTarget(null);
          }}
        />
      )}
    </div>
  );
}
