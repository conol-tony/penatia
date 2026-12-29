import { useCallback, useEffect, useMemo, useState } from "react";
import { api, ApiError, type Device } from "../api";
import { type HostHealth, isHost } from "../host";
import type { Catalog, LocationEditor } from "../locations";
import {
  ALL_CLIMATE_CAPABILITIES,
  CLIMATE_METRIC_SPECS,
  HOST_METRIC_SPECS,
  HOST_METRICS,
  type HostMetricKey,
  type PlaceHours,
  scaleMetricValue,
  seriesColorForDevice,
} from "./metrics";
import {
  buildBucketWindow,
  climateSensorState,
  readCurrentDeviceMetric,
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
): (number | null)[] {
  const arr = Array<number | null>(bucketCount).fill(null);
  if (!resp) return arr;
  const dev = resp.devices.find((d) => d.device === deviceId);
  if (!dev) return arr;
  const s = dev.series.find((x) => x.capability === capability);
  if (!s) return arr;
  for (const pt of s.points) {
    const idx = pt[0];
    if (idx >= 0 && idx < bucketCount) {
      arr[idx] = scaleMetricValue(pt[1], s.kind);
    }
  }
  return arr;
}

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
  onMoveMany: (
    placements: PlaceManyEntry[],
    destinationLabel: string,
    destinationPath: string,
    deviceNames: string[],
  ) => Promise<boolean>;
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
  const placedCount = devices.length - unassignedPlace.deviceIds.length;

  // Climate coverage: rooms with current fresh climate data (excludes site-only sensors).
  const climateRoomsFresh = useMemo(() => {
    let count = 0;
    for (const room of catalog.rooms) {
      const p = resolvePlace(catalog, `${room.site_id}/${room.id}`, visibleIds);
      if (!p) continue;
      const hasFresh = p.deviceIds.some((id) => {
        const d = deviceById.get(id);
        return d ? climateSensorState(d, now).fresh : false;
      });
      if (hasFresh) count++;
    }
    return count;
  }, [catalog, visibleIds, deviceById, now]);

  // All occupied tiles (rooms, direct-with-devices, and unassigned-with-devices) for ONE C2 call per tile.
  const occupiedTilePlaces = useMemo(() => {
    const list: ResolvedPlace[] = [];
    for (const site of catalog.sites) {
      for (const room of catalog.rooms.filter((r) => r.site_id === site.id)) {
        const rp = resolvePlace(catalog, `${site.id}/${room.id}`, visibleIds);
        if (rp && rp.deviceIds.length > 0) list.push(rp);
      }
      const dp = resolvePlace(catalog, `${site.id}/direct`, visibleIds);
      if (dp && dp.deviceIds.length > 0) list.push(dp);
    }
    if (unassignedPlace.deviceIds.length > 0) list.push(unassignedPlace);
    return list;
  }, [catalog, visibleIds, unassignedPlace]);

  const occupiedPathsKey = occupiedTilePlaces.map((p) => p.path).join(",");
  const bucketMs = view.hours === 1 ? 300_000 : 3_600_000;
  const alignedWindowTo = Math.ceil(now / bucketMs) * bucketMs;
  const bucketWindow = useMemo(
    () => buildBucketWindow(alignedWindowTo - 1, view.hours),
    [alignedWindowTo, view.hours],
  );

  const [tileBuckets, setTileBuckets] = useState<Map<string, PlaceTelemetryBucketsResponse>>(() => new Map());

  // Fetch ONE C2 bucket request per occupied place shown (never one per device).
  useEffect(() => {
    if (occupiedTilePlaces.length === 0) {
      setTileBuckets(new Map());
      return;
    }
    const controller = new AbortController();
    const spec = HOST_METRIC_SPECS[view.metric];

    Promise.all(
      occupiedTilePlaces.map(async (p) => {
        const tileDevs = p.deviceIds.map((id) => deviceById.get(id)).filter((d): d is Device => Boolean(d));
        const hasHost = tileDevs.some((d) => isHost(d));
        const hasClim = tileDevs.some((d) => climateSensorState(d, now).hasClimate);
        const caps: string[] = [];
        const ratios: string[] = [];
        if (hasHost) {
          if (spec.kind === "capability") caps.push(spec.capability);
          else ratios.push(spec.capability);
        }
        if (hasClim) {
          caps.push(...ALL_CLIMATE_CAPABILITIES);
        }
        if (caps.length === 0 && ratios.length === 0) return null;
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
          return [p.path, res] as const;
        } catch (e) {
          if (controller.signal.aborted) return null;
          if (e instanceof ApiError && e.status === 401) onUnauthorized();
          return null;
        }
      }),
    ).then((pairs) => {
      if (controller.signal.aborted) return;
      const next = new Map<string, PlaceTelemetryBucketsResponse>();
      for (const pair of pairs) {
        if (pair) next.set(pair[0], pair[1]);
      }
      setTileBuckets(next);
    });

    return () => controller.abort();
  }, [
    token,
    occupiedPathsKey,
    view.metric,
    bucketWindow.from,
    bucketWindow.to,
    bucketWindow.buckets,
    refreshKey,
    onUnauthorized,
  ]);

  const [showFind, setShowFind] = useState(false);
  const [moveDevice, setMoveDevice] = useState<Device | null>(null);
  const [bulkTarget, setBulkTarget] = useState<{ mode: "in" | "out"; place: ResolvedPlace } | null>(null);

  const updateView = useCallback(
    (patch: Partial<PlaceViewQuery>) => {
      onReplaceHash(locationsIndexHash({ ...view, ...patch }));
    },
    [view, onReplaceHash],
  );

  const hostDevices = devices.filter((d) => isHost(d));
  const reportingHosts = hostDevices.filter((d) => {
    const st = summarizeDevicePlaceStatus(d, connected, healthOf(d), now);
    return !st.offline && !st.noData;
  });
  const climateDevices = devices.filter((d) => climateSensorState(d, now).hasClimate);
  const anyStaleClimate = climateDevices.some((d) => !climateSensorState(d, now).fresh);

  const hostSpec = HOST_METRIC_SPECS[view.metric];

  const renderDevicePreview = (device: Device, p: ResolvedPlace) => {
    const st = summarizeDevicePlaceStatus(device, connected, healthOf(device), now);
    const host = isHost(device);
    const climate = climateSensorState(device, now);
    const resp = tileBuckets.get(p.path);

    if (climate.hasClimate && !host) {
      return (
        <a key={device.id} href={deviceHash(device.id, view)} className="plc-sensors-link">
          <div className="plc-between">
            <span>{device.name}</span>
            {st.hasIssue && <StatusBadge tone={st.tone} label={st.label} />}
          </div>
          {st.staleClimate ? (
            <small className="quiet">No current climate readings</small>
          ) : (
            climate.endpoints.map((ep) => (
              <div key={ep.endpoint}>
                {ep.temp && (
                  <div className="plc-sensors-row">
                    <span>{climate.endpoints.length > 1 ? `${ep.label} · Temp` : "Temperature"}</span>
                    <MiniSpark
                      values={sparkValuesFromBuckets(
                        resp,
                        device.id,
                        CLIMATE_METRIC_SPECS.temperature.capability,
                        bucketWindow.buckets,
                      )}
                      color="var(--temperature)"
                    />
                    <b className="num">
                      {ep.temp.value.toFixed(1)}&nbsp;{ep.temp.unit}
                    </b>
                  </div>
                )}
                {ep.humidity && (
                  <div className="plc-sensors-row">
                    <span>{climate.endpoints.length > 1 ? `${ep.label} · Humidity` : "Humidity"}</span>
                    <MiniSpark
                      values={sparkValuesFromBuckets(
                        resp,
                        device.id,
                        CLIMATE_METRIC_SPECS.humidity.capability,
                        bucketWindow.buckets,
                      )}
                      color="var(--humidity)"
                    />
                    <b className="num">
                      {Math.round(ep.humidity.value)}
                      {ep.humidity.unit}
                    </b>
                  </div>
                )}
              </div>
            ))
          )}
        </a>
      );
    }

    const curVal = readCurrentDeviceMetric(device, view.metric);
    const missing = st.offline || st.noData || curVal === null;
    const spark = sparkValuesFromBuckets(resp, device.id, hostSpec.capability, bucketWindow.buckets);
    return (
      <a key={device.id} className="plc-peek" data-host={device.id} href={deviceHash(device.id, view)}>
        <span>
          <span>{device.name}</span>
          {st.hasIssue && (
            <div>
              <StatusBadge tone={st.tone} label={st.label} />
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
            <MiniSpark values={spark} color={seriesColorForDevice(device.id)} domain={[0, 100]} />
            <b className="num">
              {Math.round(curVal.value)}
              {curVal.unit === "%" ? "%" : ` ${curVal.unit}`}
            </b>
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
              onClick={() => setBulkTarget({ mode: "in", place: p })}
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
      return !st.offline && !st.noData;
    });
    const missingSomeHosts = tileHosts.length > 0 && reportingTileHosts.length < tileHosts.length;

    return (
      <section className="panel plc-room-tile" key={p.path}>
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
            {view.hours}h trend · {tileHosts.length > 0 ? `${view.metric} now` : "Now"}
          </span>
        </div>
        {tileDevs.map((d) => renderDevicePreview(d, p))}
        {missingSomeHosts && (
          <p className="plc-tile-note">
            {reportingTileHosts.length} of {tileHosts.length} hosts reporting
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
                {reportingHosts.length} of {hostDevices.length} hosts reporting ·{" "}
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
              onClick={() => setBulkTarget({ mode: "out", place: unassignedPlace })}
            >
              <PlaceIcon name="move" size={15} /> Move devices
            </button>
          )}
        </div>

        {unassignedPlace.deviceIds.map((id) => {
          const device = deviceById.get(id);
          if (!device) return null;
          const st = summarizeDevicePlaceStatus(device, connected, healthOf(device), now);
          const host = isHost(device);
          const curVal = host ? readCurrentDeviceMetric(device, view.metric) : null;
          const spark = sparkValuesFromBuckets(
            tileBuckets.get("unassigned"),
            device.id,
            hostSpec.capability,
            bucketWindow.buckets,
          );
          return (
            <div className="plc-unassigned-row" key={device.id}>
              <a className="plc-device-title" href={deviceHash(device.id, view)}>
                <span>{device.name}</span>
                <StatusBadge tone={st.tone} label={st.label} />
              </a>
              <div className="plc-actions">
                <div className="plc-unread">
                  {st.offline || st.noData ? (
                    <span>—</span>
                  ) : host && curVal !== null ? (
                    <>
                      <span>{view.metric}</span>
                      <MiniSpark values={spark} color={seriesColorForDevice(device.id)} domain={[0, 100]} />
                      <b className="num">
                        {Math.round(curVal.value)}
                        {curVal.unit === "%" ? "%" : ` ${curVal.unit}`}
                      </b>
                    </>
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
                    onClick={() => setMoveDevice(device)}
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
          Online means connected to the gateway. Trends only include readings during placement · {formatClock(now)}.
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
          onSubmit={async (placements, destLabel, destPath, names) => {
            const ok = await onMoveMany(placements, destLabel, destPath, names);
            if (ok) setMoveDevice(null);
          }}
          onClose={() => setMoveDevice(null)}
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
          onSubmit={async (placements, destLabel, destPath, names) => {
            const ok = await onMoveMany(placements, destLabel, destPath, names);
            if (ok) setBulkTarget(null);
          }}
          onClose={() => setBulkTarget(null)}
        />
      )}
    </div>
  );
}
