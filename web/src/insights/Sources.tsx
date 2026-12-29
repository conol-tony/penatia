// Top-bar controls ("Sources · N to check" and "Hide amounts") and the Source status dialog.

import type { Device } from "../api";
import type { HostHealth } from "../host";
import { formatDayLong, formatDayTimeInOffset, formatOffsetLabel, formatTimeInOffset } from "./dates";
import { getShellHost } from "./host/shell";
import {
  buildBrowserIssues,
  combineUnifiedIssues,
  formatSourceStatus,
} from "./issues";
import { insightsStore, useInsightsStore } from "./store";
import { Dialog, Icon, StatusPill } from "./ui";

export function SourcesButton({ label = "As of", asOf, offsetMinutes }: { label?: string; asOf?: number; offsetMinutes?: number }) {
  const tz = formatOffsetLabel(offsetMinutes ?? 480);
  const text = asOf ? `${label} ${formatTimeInOffset(asOf, offsetMinutes ?? 480)} ${tz}` : "Source status";
  return (
    <button
      type="button"
      className="ins-btn ins-ghost"
      onClick={() => insightsStore.setSourcesDialogOpen(true)}
    >
      <Icon name="clock" size={16} />
      <span>{text}</span>
      <Icon name="down" size={14} />
    </button>
  );
}

export function TopBarControls(props: {
  token: string;
  devices: Device[] | undefined;
  healthOf: (device: Device) => HostHealth | undefined;
  connected: boolean;
  now: number;
  onGone: () => void;
}) {
  const store = useInsightsStore();
  const { useLocations } = getShellHost();
  const { catalog, error: catalogError } = useLocations();
  const offset = store.sources?.today.utc_offset_minutes ?? 480;

  const browserInput = {
    connected: props.connected,
    devices: props.devices,
    healthOf: props.healthOf,
    catalog,
    catalogError,
    now: props.now,
    offsetMinutes: offset,
  };

  const summary = combineUnifiedIssues(store.sources, browserInput, store.sourcesError);
  const browserIssues = buildBrowserIssues(browserInput);
  const issueKeySet = new Set(summary.items.map((x) => x.key));
  // §5.2 does not count these as issues, so a count of zero says nothing about them.
  const unknownDevices = props.connected ? (props.devices ?? []).filter((d) => d.availability === "unknown") : [];
  const unknownNote =
    unknownDevices.length > 0
      ? ` ${unknownDevices.length} ${unknownDevices.length === 1 ? "device is" : "devices are"} unknown.`
      : "";

  const pillTone: "ok" | "warn" | "crit" | "info" = summary.failed
    ? "crit"
    : summary.checking
      ? "info"
      : summary.count > 0
        ? summary.worst
        : summary.staleRefresh
          ? "warn"
          : "ok";
  const pillText = summary.failed
    ? "Sources unavailable"
    : summary.checking
      ? "Checking…"
      : summary.count > 0
        ? `${summary.count} to check${summary.staleRefresh ? " · refresh failed" : ""}`
        : summary.staleRefresh
          ? "Refresh failed"
          : "Sources current";

  return (
    <div className="ins-top-tools">
      <button
        type="button"
        className="ins-btn ins-ghost ins-sources-btn"
        aria-label={`Source status · ${pillText}`}
        aria-haspopup="dialog"
        onClick={() => insightsStore.setSourcesDialogOpen(true)}
      >
        <span className="ins-hide-sm">Sources</span>
        <StatusPill tone={pillTone}>{pillText}</StatusPill>
      </button>

      <button
        type="button"
        className="ins-btn ins-ghost ins-privacy-btn"
        aria-label={store.hide ? "Show amounts" : "Hide amounts"}
        aria-pressed={store.hide}
        onClick={() => insightsStore.toggleHide()}
      >
        <Icon name={store.hide ? "hidden" : "eye"} size={18} />
        <span className="ins-hide-sm">{store.hide ? "Show amounts" : "Hide amounts"}</span>
      </button>

      <Dialog
        open={store.sourcesDialogOpen}
        title="Source status"
        onClose={() => insightsStore.setSourcesDialogOpen(false)}
      >
        <p className="quiet small">
          {store.sources
            ? `${formatDayLong(store.sources.today.local)} · Times in ${formatOffsetLabel(offset)}`
            : `Times in ${formatOffsetLabel(offset)}`}
        </p>

        {store.sourcesError ? (
          <div className="ins-box ins-warn ins-between">
            <StatusPill tone="warn">
              {store.sources
                ? `Could not refresh sources · showing data from ${formatTimeInOffset(store.sources.as_of, offset)} ${formatOffsetLabel(offset)}`
                : "Could not load source status"}
            </StatusPill>
            <button type="button" className="ins-link" onClick={() => void insightsStore.refreshSources()}>
              Retry
            </button>
          </div>
        ) : null}

        {store.review?.unavailable ? (
          <div className="ins-box ins-warn ins-between ins-space-sm" role="alert">
            <StatusPill tone="warn">Review queue unavailable</StatusPill>
            <button type="button" className="ins-link" onClick={() => void insightsStore.refreshSources()}>
              Retry
            </button>
          </div>
        ) : null}

        <div className="ins-rows ins-space-sm">
          {/* Gateway connection row */}
          <div
            className="ins-row"
            data-to-check={issueKeySet.has("gateway") ? "1" : undefined}
            data-issue-key={issueKeySet.has("gateway") ? "gateway" : undefined}
          >
            <div className="ins-grow">
              <strong>Gateway</strong>
            </div>
            <StatusPill tone={props.connected ? "ok" : "crit"}>
              {props.connected
                ? `Connected · ${formatTimeInOffset(props.now, offset)}`
                : "Unreachable"}
            </StatusPill>
          </div>

          {/* Server Insights sources in catalogue order */}
          {(store.sources?.sources ?? []).map((src) => {
            const st = formatSourceStatus(src, offset);
            const issueKey = issueKeySet.has(`source:${src.id}`)
              ? `source:${src.id}`
              : issueKeySet.has(`import:${src.id}`)
                ? `import:${src.id}`
                : src.id.startsWith("manual:") && issueKeySet.has(`balance:${src.id.slice("manual:".length)}`)
                  ? `balance:${src.id.slice("manual:".length)}`
                  : undefined;
            const flagged = Boolean(issueKey);
            return (
              <div
                key={src.id}
                className="ins-row"
                data-source-id={src.id}
                data-to-check={flagged ? "1" : undefined}
                data-issue-key={issueKey}
              >
                <div className="ins-grow">
                  <strong>{src.name}</strong>
                  {src.note ? <small>{src.note}</small> : null}
                  {src.status === "error" && src.error ? (
                    <small className="ins-crit-text">
                      {src.error.kind === "auth" ? "Check the token. " : ""}
                      {src.error.message}
                      {src.next_attempt_at
                        ? ` · Next attempt ${formatDayTimeInOffset(src.next_attempt_at, offset)}`
                        : ""}
                    </small>
                  ) : null}
                </div>
                <StatusPill tone={st.tone}>{st.text}</StatusPill>
              </div>
            );
          })}

          {/* Holding price issues (distinct keys from server /sources.issues) */}
          {(store.sources?.issues ?? [])
            .filter((iss) => iss.key.startsWith("price:"))
            .map((iss) => (
              <div key={iss.key} className="ins-row" data-to-check="1" data-issue-key={iss.key}>
                <div className="ins-grow">
                  <strong>{iss.reason}</strong>
                </div>
                <StatusPill tone={iss.level}>Price missing</StatusPill>
              </div>
            ))}

          {/* Locations catalogue status */}
          <div
            className="ins-row"
            data-to-check={issueKeySet.has("locations") ? "1" : undefined}
            data-issue-key={issueKeySet.has("locations") ? "locations" : undefined}
          >
            <div className="ins-grow">
              <strong>Locations</strong>
            </div>
            {catalogError ? (
              <StatusPill tone="warn">Catalogue unavailable</StatusPill>
            ) : catalog ? (
              <StatusPill tone="ok">Loaded</StatusPill>
            ) : (
              <StatusPill tone="info">Checking…</StatusPill>
            )}
          </div>

          {/* Browser device issues */}
          {browserIssues
            .filter((b) => b.key.startsWith("device:"))
            .map((b) => (
              <div key={b.key} className="ins-row" data-to-check="1" data-issue-key={b.key}>
                <div className="ins-grow">
                  <strong>{b.title}</strong>
                  {b.detail ? <small>{b.detail}</small> : null}
                </div>
                <StatusPill tone={b.level}>{b.level === "crit" ? "Critical" : "Attention"}</StatusPill>
              </div>
            ))}

          {/* Devices that have not reported and have no issue of their own */}
          {unknownDevices
            .filter((d) => !issueKeySet.has(`device:${d.id}`))
            .map((d) => (
              <div key={`unknown:${d.id}`} className="ins-row">
                <div className="ins-grow">
                  <strong>{d.name}</strong>
                  <small>Has not reported yet</small>
                </div>
                <StatusPill tone="info">Unknown</StatusPill>
              </div>
            ))}
        </div>

        <div className="ins-topline ins-between">
          <small>
            {summary.failed
              ? "Could not load server source status."
              : summary.checking
                ? "Checking all sources…"
                : summary.staleRefresh
                  ? `Could not refresh · showing ${summary.count} ${summary.count === 1 ? "item" : "items"} from cached status.${unknownNote}`
                  : summary.count === 0
                    ? unknownNote
                      ? `All sources are current.${unknownNote}`
                      : "All sources and devices are current."
                    : `${summary.count} ${summary.count === 1 ? "item" : "items"} to check.${unknownNote}`}
          </small>
          <button
            type="button"
            className="ins-btn"
            onClick={() => void insightsStore.refreshSources()}
          >
            Refresh
          </button>
        </div>
      </Dialog>
    </div>
  );
}
