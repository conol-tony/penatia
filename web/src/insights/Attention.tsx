// Today's Needs attention panel: merges server Attention items with browser device/catalogue issues.

import type { Device } from "../api";
import type { HostHealth } from "../host";
import { formatOffsetLabel, formatTimeInOffset } from "./dates";
import { getShellHost } from "./host/shell";
import {
  buildBrowserIssues,
  canClaimNothingNeedsYou,
  combineUnifiedIssues,
  mergeAttentionItems,
} from "./issues";
import { spokenText } from "./money";
import { insightsStore, useInsightsStore } from "./store";
import type { Attention, Source } from "./types";
import { BlockErrorCard, Icon, StatusPill } from "./ui";

export function AttentionPanel({
  attention,
  sources,
  todayErrors,
  devices,
  healthOf,
  connected,
  now,
  offsetMinutes,
  hide,
  onRetry,
}: {
  attention: Attention[] | null;
  sources: Source[] | undefined;
  todayErrors: Record<string, string>;
  devices: Device[] | undefined;
  healthOf: (device: Device) => HostHealth | undefined;
  connected: boolean;
  now: number;
  offsetMinutes: number;
  hide: boolean;
  onRetry: () => void;
}) {
  const store = useInsightsStore();
  const { useLocations } = getShellHost();
  const { catalog, error: catalogError } = useLocations();

  if (todayErrors.attention) {
    return <BlockErrorCard title="Needs attention" onRetry={onRetry} />;
  }

  const browserInput = {
    connected,
    devices,
    healthOf,
    catalog,
    catalogError,
    now,
    offsetMinutes,
  };
  const browserIssues = buildBrowserIssues(browserInput);
  const unified = combineUnifiedIssues(store.sources, browserInput, store.sourcesError);
  const merged = mergeAttentionItems(attention, browserIssues, hide, store.sources, store.review);

  const reviewUnavailable = store.review?.unavailable ?? false;
  const sourcesUnavailable = unified.failed;

  const silentDevices = connected ? (devices ?? []).filter((d) => d.availability === "unknown") : [];
  const isClear = canClaimNothingNeedsYou({
    checking: unified.checking,
    connected,
    catalogError,
    sourcesError: store.sourcesError,
    todayErrors,
    sources: store.sources?.sources ?? sources,
    attention,
    review: store.review,
    attentionCount: merged.length,
    issueCount: unified.count,
    unknownDevices: silentDevices.length,
  });

  const retrySources = () => void insightsStore.refreshSources();
  /** The latest answer can be from either report, so both are read again. */
  const retryReview = () => {
    retrySources();
    onRetry();
  };
  const failedParts = Object.keys(todayErrors).some((k) => k !== "attention" && k !== "review");
  const reported = store.sources?.sources ?? sources;
  const unreported = (reported ?? []).filter((s) => s.flags.includes("awaiting") || s.flags.includes("incomplete"));
  const staleSources =
    unified.staleRefresh && store.sources ? (
      <div className="ins-box ins-warn ins-between ins-space-bottom" role="alert">
        <StatusPill tone="warn">
          Could not refresh source status · showing {formatTimeInOffset(store.sources.as_of, offsetMinutes)}{" "}
          {formatOffsetLabel(offsetMinutes)}
        </StatusPill>
        <button type="button" className="ins-link" onClick={retrySources}>
          Retry
        </button>
      </div>
    ) : null;

  if (merged.length === 0 && !reviewUnavailable && !sourcesUnavailable) {
    if (isClear) {
      return (
        <section className="ins-panel ins-attention">
          <div className="ins-empty ins-clear-center">
            <StatusPill tone="ok">Nothing needs you</StatusPill>
            <p>
              No overdue balances, cost alerts or transactions to review. All {devices?.length ?? 0}{" "}
              {devices?.length === 1 ? "device is" : "devices are"} healthy.
            </p>
          </div>
        </section>
      );
    }
    return (
      <section className="ins-panel ins-attention" aria-label="Needs attention">
        <div className="ins-head">
          <h2>Needs attention</h2>
        </div>
        {staleSources}
        {failedParts ? (
          <div className="ins-box ins-warn ins-between ins-space-bottom" role="alert">
            <StatusPill tone="warn">Part of Today could not be loaded</StatusPill>
            <button type="button" className="ins-link" onClick={onRetry}>
              Retry
            </button>
          </div>
        ) : null}
        {unified.checking || !reported ? (
          <div className="ins-empty ins-clear-center">
            <StatusPill tone="info">Checking…</StatusPill>
            <p>Waiting for all sources, devices and locations to report before confirming status.</p>
          </div>
        ) : unified.count > 0 ? (
          <p>
            {unified.count} {unified.count === 1 ? "item" : "items"} to check in Source status.
          </p>
        ) : unreported.length > 0 ? (
          <p>Not complete yet · {unreported.map((s) => s.name).join(", ")}</p>
        ) : silentDevices.length > 0 ? (
          <p>
            {silentDevices.length} {silentDevices.length === 1 ? "device has" : "devices have"} not reported yet ·{" "}
            {silentDevices.map((d) => d.name).join(", ")}
          </p>
        ) : failedParts || staleSources ? (
          <p>No known items. This is confirmed only after everything has loaded.</p>
        ) : (attention && attention.length > 0) || todayErrors.review ? (
          <>
            <p>The latest source status has nothing open, but the rest of Today is older. Refresh it to confirm.</p>
            <div className="ins-actions ins-space-sm">
              <button type="button" className="ins-btn" onClick={onRetry}>
                Refresh Today
              </button>
            </div>
          </>
        ) : null}
      </section>
    );
  }

  return (
    <section className="ins-panel ins-attention" aria-label="Needs attention">
      <div className="ins-head">
        <h2>
          Needs attention {merged.length > 0 ? <span className="ins-count">{merged.length}</span> : null}
        </h2>
      </div>
      {staleSources}
      {reviewUnavailable ? (
        <div className="ins-box ins-warn ins-between ins-space-bottom" role="alert">
          <StatusPill tone="warn">Review queue unavailable</StatusPill>
          <button type="button" className="ins-link" onClick={retryReview}>
            Retry
          </button>
        </div>
      ) : null}
      {sourcesUnavailable ? (
        <div className="ins-box ins-warn ins-between ins-space-bottom" role="alert">
          <StatusPill tone="crit">Source status unavailable</StatusPill>
          <button type="button" className="ins-link" onClick={retrySources}>
            Retry
          </button>
        </div>
      ) : null}
      {merged.length > 0 ? (
        <div className="ins-alerts">
          {merged.map((item) => (
            <a
              key={item.key}
              data-attention-key={item.key}
              className="ins-notice"
              href={item.href}
              aria-label={spokenText(`${item.title}. ${item.detail}`)}
            >
              <span className={`ins-signal ins-sig-${item.level}`}>
                <Icon name={item.icon} size={18} />
              </span>
              <span className="ins-grow">
                <strong>{item.title}</strong>
                {item.detail ? <small>{item.detail}</small> : null}
              </span>
              <Icon name="next" size={15} />
            </a>
          ))}
        </div>
      ) : null}
    </section>
  );
}
