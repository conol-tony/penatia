import { useMemo } from "react";
import type { Device } from "../api";
import { type HostHealth, isHost } from "../host";
import type { Catalog } from "../locations";
import {
  climateSensorState,
  computeCurrentExtremes,
  placementPathOf,
  readCurrentDeviceMetric,
  resolvePlace,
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

export function Roster({
  place,
  catalog,
  devices,
  now,
  connected,
  healthOf,
  canEdit,
  view,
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
    () => devices.filter((d) => climateSensorState(d, now).hasClimate).length,
    [devices, now],
  );
  const extremes = useMemo(() => computeCurrentExtremes(devices), [devices]);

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
      else if (s?.noData) notes.push(`${d.name} connected, telemetry unavailable`);
    }
    return notes;
  }, [devices, statusList]);

  const sheetClass = `plc-device-sheet${
    !editable ? " plc-readonly-sheet" : place.unassigned ? " plc-unplaced-sheet" : ""
  }`;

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

      {hosts.length > 0 && (
        <div className="plc-read-now">
          <div className="plc-extreme">
            <small>Highest CPU now</small>
            <div className="plc-extreme-val">
              <b className="num">
                {extremes.highestCpu.value !== null ? `${Math.round(extremes.highestCpu.value)}%` : "—"}
              </b>
              {extremes.highestCpu.leaders.length > 0 ? (
                extremes.highestCpu.leaders.map((leader) => (
                  <a key={leader.deviceId} className="plc-link" href={deviceHash(leader.deviceId, view)}>
                    {leader.name}
                  </a>
                ))
              ) : (
                <small>No report</small>
              )}
              {extremes.highestCpu.incomparable.map((inc) => (
                <small key={inc.deviceId} className="quiet">
                  {inc.name} ({inc.value} {inc.unit}, different unit, not compared)
                </small>
              ))}
            </div>
          </div>

          <div className="plc-extreme">
            <small>Fullest disk</small>
            <div className="plc-extreme-val">
              <b className="num">
                {extremes.fullestDisk.value !== null ? `${Math.round(extremes.fullestDisk.value)}%` : "—"}
              </b>
              {extremes.fullestDisk.leaders.length > 0 ? (
                extremes.fullestDisk.leaders.map((leader) => (
                  <a key={leader.deviceId} className="plc-link" href={deviceHash(leader.deviceId, view)}>
                    {leader.name}
                  </a>
                ))
              ) : (
                <small>No report</small>
              )}
            </div>
          </div>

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
          const climate = climateSensorState(device, now);
          const devPath = placementPathOf(placementByDevice.get(device.id));
          const devPlace = resolvePlace(catalog, devPath);

          const cpu = host ? readCurrentDeviceMetric(device, "CPU") : null;
          const ram = host ? readCurrentDeviceMetric(device, "RAM") : null;
          const disk = host ? readCurrentDeviceMetric(device, "Disk") : null;
          const hasHostBars = host && !st.offline && !st.noData && (cpu !== null || ram !== null || disk !== null);
          const actionText = placementByDevice.get(device.id)?.site_id != null ? "Move" : "Set location";

          return (
            <div className="plc-member" role="row" key={device.id} data-member={device.id}>
              <div className="plc-member-name" role="rowheader">
                <a className="plc-device-title" href={deviceHash(device.id, view)}>
                  <PlaceIcon name={climate.hasClimate && !host ? "climate" : "devices"} size={15} />
                  <span>{device.name}</span>
                  <PlaceIcon name="next" size={14} />
                </a>
                {wholeSite && devPlace && (
                  <a className="plc-link" href={placeHash(devPlace.path, view)}>
                    {devPlace.name}
                  </a>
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
                    ).map(([metricLabel, readingVal]) => (
                      <div className="plc-reading" role="cell" key={metricLabel} data-metric={metricLabel}>
                        <span className="plc-reading-label" aria-hidden="true">
                          {metricLabel}
                        </span>
                        <span className="num">
                          {readingVal !== null ? `${Math.round(readingVal.value)}${readingVal.unit === "%" ? "%" : ` ${readingVal.unit}`}` : "—"}
                        </span>
                        <TrackBar percent={readingVal !== null && readingVal.unit === "%" ? readingVal.value : 0} />
                      </div>
                    ))}
                  </>
                ) : (
                  <span className="plc-no-host" role="cell" aria-colspan={3}>
                    {st.offline ? (
                      "No current readings"
                    ) : st.noData ? (
                      "No data · connected, telemetry unavailable"
                    ) : climate.hasClimate ? (
                      st.staleClimate ? (
                        "No current climate readings"
                      ) : (
                        climate.endpoints.map((ep) => (
                          <span key={ep.endpoint} className="plc-inline">
                            {climate.endpoints.length > 1 && <span>{ep.label}</span>}
                            {ep.temp && (
                              <span>
                                Temperature{" "}
                                <span className="num">
                                  {ep.temp.value.toFixed(1)}&nbsp;{ep.temp.unit}
                                </span>
                              </span>
                            )}
                            {ep.humidity && (
                              <span>
                                Humidity{" "}
                                <span className="num">
                                  {Math.round(ep.humidity.value)}
                                  {ep.humidity.unit}
                                </span>
                              </span>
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
                      disabled={!canEdit}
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
