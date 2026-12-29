// Today's Machines block: summarizes connected devices and links to final place hashes (CONTRACT.md §5.2).

import type { Device } from "../api";
import { HOST, type HostHealth, hostCapabilities, isHost, reading } from "../host";
import { CAP, capabilities } from "../model";
import { getShellHost } from "./host/shell";
import { deviceClimateStale, deviceHasNoData, evaluateDeviceIssue } from "./issues";
import {
  deviceHref,
  LOCATIONS_HREF,
  placeLinkForDevice,
  readOverviewResumeHref,
} from "./placeLinks";
import { EmptyState, Icon, StatusPill } from "./ui";

function deviceCompactReading(device: Device, now: number): string {
  // Only a device that reports has a current reading; what is stored for the others is older.
  if (device.availability !== "available") return "—";
  if (deviceHasNoData(device)) return "—";
  if (isHost(device)) {
    const cpu = reading(hostCapabilities(device), HOST.cpu);
    return cpu !== null ? `${Math.round(cpu)}% CPU` : "—";
  }
  const caps = capabilities(device);
  const temp = caps.find((c) => c.id === CAP.temperature);
  const hum = caps.find((c) => c.id === CAP.humidity);
  if (temp || hum) {
    if (deviceClimateStale(device, now).stale) return "—";
    const parts: string[] = [];
    if (temp && typeof temp.value === "number") parts.push(`${temp.value.toFixed(1)} °C`);
    if (hum && typeof hum.value === "number") parts.push(`${Math.round(hum.value)}%`);
    return parts.length > 0 ? parts.join(" · ") : "—";
  }
  return "—";
}

export function Machines({
  devices,
  healthOf,
  connected,
  now,
  offsetMinutes,
}: {
  devices: Device[] | undefined;
  healthOf: (device: Device) => HostHealth | undefined;
  connected: boolean;
  now: number;
  offsetMinutes: number;
}) {
  const { useLocations } = getShellHost();
  const { catalog, error: catalogError } = useLocations();
  const overviewHref = readOverviewResumeHref();

  if (!devices) {
    return (
      <section className="ins-panel">
        <div className="ins-head">
          <div>
            <h2>Machines</h2>
            <p>{connected ? "Loading devices…" : "Gateway unreachable"}</p>
          </div>
          <a className="ins-link" href={overviewHref}>
            Overview <Icon name="arrow" size={15} />
          </a>
        </div>
        <p className="quiet small">Checking device registry…</p>
      </section>
    );
  }

  if (devices.length === 0) {
    return (
      <section className="ins-panel">
        <div className="ins-head">
          <div>
            <h2>Machines</h2>
            <p>0 devices</p>
          </div>
          <a className="ins-link" href={overviewHref}>
            Overview <Icon name="arrow" size={15} />
          </a>
        </div>
        <EmptyState
          title="No devices registered"
          description="Devices appear here once a plugin registers them."
          action={
            <a className="ins-link" href={LOCATIONS_HREF}>
              Browse locations <Icon name="arrow" size={15} />
            </a>
          }
        />
      </section>
    );
  }

  const onlineCount = devices.filter((d) => d.availability === "available").length;
  const unknownCount = devices.filter((d) => d.availability === "unknown").length;
  const issuesByDevice = new Map(
    devices
      .map((d) => {
        const iss = connected
          ? evaluateDeviceIssue(d, { healthOf, catalog, catalogError, now, offsetMinutes })
          : null;
        return [d.id, iss] as const;
      })
      .filter(([, iss]) => iss !== null),
  );
  const issueCount = issuesByDevice.size;

  // Group devices by place (when catalogue loaded), unassigned last; when catalogue unavailable, one flat group.
  const groups = new Map<
    string,
    {
      href: string | null;
      leafLabel: string;
      siteHref: string | null;
      siteLabel: string | null;
      label: string;
      isUnassigned: boolean;
      groupKey: string;
      items: Device[];
    }
  >();
  for (const d of devices) {
    const info = placeLinkForDevice(d.id, catalog, catalogError);
    let g = groups.get(info.groupKey);
    if (!g) {
      g = {
        href: info.href,
        leafLabel: info.leafLabel,
        siteHref: info.siteHref,
        siteLabel: info.siteLabel,
        label: info.label,
        isUnassigned: info.isUnassigned,
        groupKey: info.groupKey,
        items: [],
      };
      groups.set(info.groupKey, g);
    }
    g.items.push(d);
  }

  const orderedGroups = [...groups.values()].sort((a, b) => {
    if (a.isUnassigned !== b.isUnassigned) return a.isUnassigned ? 1 : -1;
    return a.label.localeCompare(b.label);
  });

  const subtitle = !connected
    ? "Gateway unreachable · showing last known devices"
    : [
        `${onlineCount} online`,
        unknownCount > 0 ? `${unknownCount} unknown` : null,
        issueCount > 0
          ? `${issueCount} ${issueCount === 1 ? "issue" : "issues"}`
          : unknownCount === 0
            ? "all current"
            : null,
      ]
        .filter(Boolean)
        .join(" · ");

  return (
    <section className="ins-panel" aria-label="Machines">
      <div className="ins-head">
        <div>
          <h2>Machines</h2>
          <p>{subtitle}</p>
        </div>
        <a className="ins-link" href={overviewHref}>
          Overview <Icon name="arrow" size={15} />
        </a>
      </div>

      {!connected ? (
        <div className="ins-box ins-warn ins-space-bottom" role="status">
          <StatusPill tone="crit">Gateway offline · device status unknown</StatusPill>
        </div>
      ) : null}

      <div className="ins-rows">
        {orderedGroups.map((g) => {
          const groupIssues = g.items
            .map((d) => ({ device: d, issue: issuesByDevice.get(d.id) }))
            .filter((x): x is { device: Device; issue: NonNullable<typeof x.issue> } => Boolean(x.issue));
          const silent = g.items.filter((d) => d.availability === "unknown" && !issuesByDevice.has(d.id));
          const named = (d: Device) => (g.items.length > 1 ? `${d.name} · ` : "");

          return (
            <div key={g.groupKey} className="ins-row ins-row-col">
              <div className="ins-between ins-machine-heading">
                <span className="ins-place-crumbs">
                  {g.siteHref && g.siteLabel ? (
                    <>
                      <a className="ins-place-link" href={g.siteHref}>
                        {g.siteLabel}
                      </a>
                      <span className="quiet" aria-hidden="true">
                        {" "}›{" "}
                      </span>
                      {g.href ? (
                        <a className="ins-place-link" href={g.href}>
                          {g.leafLabel}
                        </a>
                      ) : (
                        <span className="quiet">{g.leafLabel}</span>
                      )}
                    </>
                  ) : g.href ? (
                    <a className="ins-place-link" href={g.href}>
                      {g.label}
                    </a>
                  ) : (
                    <span className="quiet">{g.label}</span>
                  )}
                </span>
                <div className="ins-inline">
                  {!connected ? (
                    <StatusPill tone="info">Unknown</StatusPill>
                  ) : groupIssues.length + silent.length > 0 ? (
                    <>
                      {groupIssues.map(({ device, issue }) => (
                        <StatusPill key={device.id} tone={issue.level}>
                          {named(device)}
                          {device.availability === "unavailable"
                            ? "Offline"
                            : deviceHasNoData(device)
                              ? "No data"
                              : `${device.availability === "unknown" ? "Unknown · " : ""}${issue.detail}`}
                        </StatusPill>
                      ))}
                      {silent.map((device) => (
                        <StatusPill key={device.id} tone="info">
                          {named(device)}Unknown
                        </StatusPill>
                      ))}
                    </>
                  ) : (
                    <StatusPill tone="ok">Online</StatusPill>
                  )}
                </div>
              </div>
              <div className="ins-machine-links">
                {g.items.map((d) => (
                  <span key={d.id}>
                    <a href={deviceHref(d.id)}>{d.name}</a>
                    <small>{deviceCompactReading(d, now)}</small>
                  </span>
                ))}
              </div>
            </div>
          );
        })}
      </div>

      <div className="ins-foot">
        <a className="ins-link" href={LOCATIONS_HREF}>
          Browse locations <Icon name="arrow" size={15} />
        </a>
      </div>
    </section>
  );
}
