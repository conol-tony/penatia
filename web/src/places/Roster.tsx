import { useMemo } from "react";
import type { Device } from "../api";
import { type HostHealth, isHost } from "../host";
import type { Catalog } from "../locations";
import {
  DEFAULT_MAX_AGE_MS,
  HOST_LIVE_MAX_AGE_MS,
  HOST_METRIC_SPECS,
  formatMetricNumber,
  type HostMetricKey,
} from "./metrics";
import {
  climateSensorState,
  computeCurrentExtremes,
  placementPathOf,
  readCurrentHostMetric,
  resolvePlace,
  type DeviceMeasurementsResponse,
  type ResolvedPlace,
} from "./placeModel";
import { deviceHash, placeHash, type PlaceViewQuery } from "./routes";
import {
  formatClock,
  PlaceIcon,
  plural,
  StatusBadge,
  summarizeDevicePlaceStatus,
  TrackBar,
} from "./ui";

export type DeviceMeasurementsState = {
  status: "loading" | "error" | "loaded";
  resp: DeviceMeasurementsResponse | null;
};

export function Roster({
  place,
  catalog,
  devices,
  now,
  connected,
  healthOf,
  canEdit,
  view,
  measurementsByDevice,
  onRetryMeasurements,
  onCompareNow,
  onMoveDevice,
  onBulkMoveOut,
  onJumpHistory,
}: {
  place: ResolvedPlace;
  catalog: Catalog;
  devices: readonly Device[];
  now: number;
  connected: boolean;
  healthOf: (d: Device) => HostHealth | undefined;
  canEdit: boolean;
  view: PlaceViewQuery;
  measurementsByDevice?: ReadonlyMap<number, DeviceMeasurementsState>;
  onRetryMeasurements?: (deviceId: number) => void;
  onCompareNow: () => void;
  onMoveDevice: (device: Device) => void;
  onBulkMoveOut: () => void;
  onJumpHistory: () => void;
}) {
  const wholeSite = place.site !== null && place.room === null && !place.direct;
  const placementByDevice = useMemo(
    () => new Map(catalog.placements.map((p) => [p.device_id, p])),
    [catalog.placements],
  );

  const hosts = useMemo(() => devices.filter((d) => isHost(d)), [devices]);
  const climateCount = useMemo(
    () => devices.filter((d) => climateSensorState(d, now, DEFAULT_MAX_AGE_MS, connected).hasClimate).length,
    [devices, now, connected],
  );
  const metricOpts = useMemo(() => ({ now, connected, maxAgeMs: HOST_LIVE_MAX_AGE_MS }), [now, connected]);
  const extremes = useMemo(() => computeCurrentExtremes(devices, metricOpts), [devices, metricOpts]);

  const editable = catalog.can_manage;
  const headers = editable
    ? ["Device", "Health", "CPU", "RAM", "Disk", "Report", "Actions"]
    : ["Device", "Health", "CPU", "RAM", "Disk", "Report"];

  const statusList = useMemo(
    () => new Map(devices.map((d) => [d.id, summarizeDevicePlaceStatus(d, connected, healthOf(d), now)])),
    [devices, connected, healthOf, now],
  );

  const issueNotes = useMemo(() => {
    const notes: string[] = [];
    for (const d of devices) {
      const s = statusList.get(d.id);
      if (s?.offline) notes.push(`${d.name} offline${s.reportAt ? ` since ${formatClock(s.reportAt)}` : ""}`);
      else if (s?.unknown) notes.push(`${d.name} availability unknown`);
      else if (s?.noData) notes.push(`${d.name} connected, telemetry unavailable`);
      else if (s?.staleClimate) notes.push(`${d.name} climate stale${s.reportAt ? ` since ${formatClock(s.reportAt)}` : ""}`);
    }
    return notes;
  }, [devices, statusList]);

  const sheetClass = `plc-device-sheet${
    !editable ? " plc-readonly-sheet" : place.unassigned ? " plc-unplaced-sheet" : ""
  }`;

  // Use keyed per-device C3 measurement state before claiming a host metric is missing or unsupported (A3).
  const missingMetricReason = (
    device: Device,
    metric: HostMetricKey,
  ): { text: string; retryable?: boolean } => {
    const entry = measurementsByDevice?.get(device.id);
    if (!entry || entry.status === "loading") {
      return { text: "Checking…" };
    }
    if (entry.status === "error" || !entry.resp) {
      return { text: "Unavailable", retryable: true };
    }
    const c3 = entry.resp;
    const hasCapInC3 = (id: string) =>
      c3.measurements.some((m) => m.capability === id);
    if (metric === "Disk") {
      const supported = hasCapInC3("x.host.disk-used") && hasCapInC3("x.host.disk-total");
      return { text: supported ? "No reading" : "Not measured by this device" };
    }
    const capId = HOST_METRIC_SPECS[metric].capability;
    return { text: hasCapInC3(capId) ? "No reading" : "Not measured by this device" };
  };

  return (
    <section className="panel plc-roster">
      <header className="panel-head">
        <div>
          <h2>Devices</h2>
          <p className="plc-fragments">
            <span>{plural(hosts.length, "host")}</span>
            <span>{climateCount > 0 ? plural(climateCount, "climate sensor") : "No climate sensors"}</span>
            {place.direct && <span>No room assigned</span>}
            {place.unassigned && <span>Outside all sites</span>}
          </p>
        </div>
        <div className="plc-actions">
          {devices.length > 0 && (
            <button type="button" className="button" onClick={onCompareNow}>
              <PlaceIcon name="history" size={15} /> Compare readings
            </button>
          )}
          {devices.length > 1 && editable && catalog.sites.length > 0 && (
            <button type="button" className="button" disabled={!canEdit} onClick={onBulkMoveOut}>
              <PlaceIcon name="move" size={15} /> Move devices
            </button>
          )}
        </div>
      </header>

      {/* Always show CPU coverage (including sensor-only rooms: "0 of 1 devices here report CPU", A2). */}
      {devices.length > 0 && (
        <div className="plc-read-now">
          {hosts.length > 0 && (
            <>
              <div className="plc-extreme">
                <small>Highest CPU now</small>
                <div className="plc-extreme-val">
                  <b className="num">
                    {extremes.highestCpu.value !== null
                      ? formatMetricNumber(extremes.highestCpu.value, extremes.highestCpu.unit)
                      : "—"}
                  </b>
                  {extremes.highestCpu.leaders.length > 0 ? (
                    extremes.highestCpu.leaders.map((leader) => (
                      <a key={leader.deviceId} className="plc-link" href={deviceHash(leader.deviceId, view, true)}>
                        {leader.name}
                      </a>
                    ))
                  ) : (
                    <small>No report</small>
                  )}
                  {extremes.highestCpu.incomparable.map((inc) => (
                    <small key={inc.deviceId} className="quiet">
                      {inc.name} ({formatMetricNumber(inc.value, inc.unit)}, different unit, not compared)
                    </small>
                  ))}
                </div>
              </div>

              <div className="plc-extreme">
                <small>Fullest disk</small>
                <div className="plc-extreme-val">
                  <b className="num">
                    {extremes.fullestDisk.value !== null
                      ? formatMetricNumber(extremes.fullestDisk.value, extremes.fullestDisk.unit)
                      : "—"}
                  </b>
                  {extremes.fullestDisk.leaders.length > 0 ? (
                    extremes.fullestDisk.leaders.map((leader) => (
                      <a key={leader.deviceId} className="plc-link" href={deviceHash(leader.deviceId, view, true)}>
                        {leader.name}
                      </a>
                    ))
                  ) : (
                    <small>No report</small>
                  )}
                </div>
              </div>
            </>
          )}

          <p className="plc-read-now-cov">
            {extremes.reportingCpuCount} of {extremes.totalDevices} devices here report CPU
            {issueNotes.length > 0 ? ` · ${issueNotes.join(" · ")}` : ""}
          </p>

          <button type="button" className="plc-link-btn" onClick={onJumpHistory}>
            History
            <PlaceIcon name="down" size={14} />
          </button>
        </div>
      )}

      <div className={sheetClass} role="table" aria-label="Current devices and latest readings">
        <div className="plc-member plc-member-head" role="row">
          {headers.map((h) => (
            <span key={h} role="columnheader">
              {h}
            </span>
          ))}
        </div>

        {devices.map((device) => {
          const st = statusList.get(device.id)!;
          const host = isHost(device);
          const climate = climateSensorState(device, now, DEFAULT_MAX_AGE_MS, connected);
          const placement = placementByDevice.get(device.id);
          const devPath = placementPathOf(placement);
          const devPlace = devPath ? resolvePlace(catalog, devPath) : null;

          const cpu = host ? readCurrentHostMetric(device, "CPU", metricOpts) : null;
          const ram = host ? readCurrentHostMetric(device, "RAM", metricOpts) : null;
          const disk = host ? readCurrentHostMetric(device, "Disk", metricOpts) : null;
          const hasHostBars = host && !st.offline && !st.noData && !st.unknown && (cpu !== null || ram !== null || disk !== null);
          const actionText = placement?.site_id != null ? "Move" : "Set location";

          return (
            <div className="plc-member" role="row" key={device.id} data-member={device.id}>
              <div className="plc-member-name" role="rowheader">
                <a className="plc-device-title" href={deviceHash(device.id, view, true)}>
                  <PlaceIcon name={climate.hasClimate && !host ? "climate" : "devices"} size={15} />
                  <span>{device.name}</span>
                  <PlaceIcon name="next" size={14} />
                </a>
                {wholeSite && devPlace && (
                  <a className="plc-link" href={placeHash(devPlace.path, view)}>
                    {devPlace.name}
                  </a>
                )}
                {host && climate.hasClimate && (
                  <div className="plc-hybrid-climate quiet small">
                    {climate.endpoints.map((ep) => (
                      <span key={ep.endpoint} className="plc-inline">
                        <span>{ep.label}:</span>
                        {st.offline ? (
                          <span>Offline</span>
                        ) : !ep.temp && !ep.humidity ? (
                          <span>No current climate readings</span>
                        ) : (
                          <>
                            {ep.temp &&
                              (ep.temp.fresh ? (
                                <span className="num">{formatMetricNumber(ep.temp.value, ep.temp.unit)}</span>
                              ) : (
                                <span>
                                  {ep.temp.reportedAt !== null
                                    ? `Temp stale · ${formatClock(ep.temp.reportedAt)}`
                                    : "Temp stale"}
                                </span>
                              ))}
                            {ep.humidity &&
                              (ep.humidity.fresh ? (
                                <span className="num">{formatMetricNumber(ep.humidity.value, ep.humidity.unit)}</span>
                              ) : (
                                <span>
                                  {ep.humidity.reportedAt !== null
                                    ? `Humidity stale · ${formatClock(ep.humidity.reportedAt)}`
                                    : "Humidity stale"}
                                </span>
                              ))}
                          </>
                        )}
                      </span>
                    ))}
                  </div>
                )}
              </div>

              <div className="plc-member-health" role="cell">
                <StatusBadge tone={st.tone} label={st.label} />
              </div>

              <div className="plc-member-readings" role="presentation">
                {hasHostBars ? (
                  <>
                    {(
                      [
                        ["CPU", cpu],
                        ["RAM", ram],
                        ["Disk", disk],
                      ] as const
                    ).map(([metricLabel, readingVal]) => {
                      const reason = readingVal === null ? missingMetricReason(device, metricLabel) : null;
                      return (
                        <div className="plc-reading" role="cell" key={metricLabel} data-metric={metricLabel}>
                          <span className="plc-reading-label" aria-hidden="true">
                            {metricLabel}
                          </span>
                          <span className="num" title={reason?.text}>
                            {readingVal !== null ? formatMetricNumber(readingVal.value, readingVal.unit) : "—"}
                          </span>
                          {readingVal !== null && readingVal.unit === "%" ? (
                            <TrackBar percent={readingVal.value} />
                          ) : reason ? (
                            <span className="plc-roster-sub quiet">
                              {reason.text}
                              {reason.retryable && onRetryMeasurements && (
                                <>
                                  {" "}
                                  <button
                                    type="button"
                                    className="plc-link-btn"
                                    aria-label={`Retry ${metricLabel} availability for ${device.name}`}
                                    onClick={() => onRetryMeasurements(device.id)}
                                  >
                                    Retry
                                  </button>
                                </>
                              )}
                            </span>
                          ) : null}
                        </div>
                      );
                    })}
                  </>
                ) : (
                  <span className="plc-no-host" role="cell" aria-colspan={3}>
                    {st.offline ? (
                      "No current readings"
                    ) : st.unknown ? (
                      "Availability unknown"
                    ) : st.noData ? (
                      "No data · connected, telemetry unavailable"
                    ) : climate.hasClimate ? (
                      !climate.fresh ? (
                        climate.latestAt
                          ? `No current climate readings · last report ${formatClock(climate.latestAt)}`
                          : "No current climate readings"
                      ) : (
                        climate.endpoints.map((ep) => (
                          <span key={ep.endpoint} className="plc-inline">
                            {climate.endpoints.length > 1 && <span>{ep.label}</span>}
                            {!ep.temp && !ep.humidity ? (
                              <span className="quiet">No current readings</span>
                            ) : (
                              <>
                                {ep.temp &&
                                  (ep.temp.fresh ? (
                                    <span>
                                      Temperature{" "}
                                      <span className="num">{formatMetricNumber(ep.temp.value, ep.temp.unit)}</span>
                                    </span>
                                  ) : (
                                    <span className="quiet">
                                      {ep.temp.reportedAt !== null
                                        ? `Temperature stale · ${formatClock(ep.temp.reportedAt)}`
                                        : "Temperature stale"}
                                    </span>
                                  ))}
                                {ep.humidity &&
                                  (ep.humidity.fresh ? (
                                    <span>
                                      Humidity{" "}
                                      <span className="num">{formatMetricNumber(ep.humidity.value, ep.humidity.unit)}</span>
                                    </span>
                                  ) : (
                                    <span className="quiet">
                                      {ep.humidity.reportedAt !== null
                                        ? `Humidity stale · ${formatClock(ep.humidity.reportedAt)}`
                                        : "Humidity stale"}
                                    </span>
                                  ))}
                              </>
                            )}
                          </span>
                        ))
                      )
                    ) : (
                      "Not measured by this device"
                    )}
                  </span>
                )}
              </div>

              <span className="plc-reported" role="cell">
                {(st.offline || st.staleClimate) && <span className="plc-report-prefix">Last report · </span>}
                {st.noData ? "No report" : st.reportAt !== null ? formatClock(st.reportAt) : "No report"}
              </span>

              {editable && (
                <div className="plc-member-action" role="cell">
                  {catalog.sites.length > 0 ? (
                    <button
                      type="button"
                      className="button"
                      disabled={!canEdit || devPath === null}
                      aria-label={`${actionText} for ${device.name}`}
                      onClick={() => onMoveDevice(device)}
                    >
                      {actionText}
                    </button>
                  ) : (
                    <a className="plc-link" href="#/locations?manage=1">
                      Create site
                    </a>
                  )}
                </div>
              )}
            </div>
          );
        })}
      </div>
    </section>
  );
}
