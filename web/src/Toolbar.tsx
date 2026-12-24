import { type MouseEvent, type ReactNode, useEffect, useLayoutEffect, useRef, useState } from "react";
import type { Point, Telemetry } from "./api";
import { time, timeWithSeconds } from "./format";

export const RANGES = [
  { key: "15m", label: "15 min", name: "last 15 minutes", ms: 15 * 60_000, buckets: 90 },
  { key: "1h", label: "1 hour", name: "last hour", ms: 60 * 60_000, buckets: 120 },
  { key: "6h", label: "6 hours", name: "last 6 hours", ms: 6 * 60 * 60_000, buckets: 180 },
  { key: "24h", label: "24 hours", name: "last 24 hours", ms: 24 * 60 * 60_000, buckets: 240 },
] as const;

export type Range = (typeof RANGES)[number];

export function RangeTabs({ range, onRange }: { range: Range; onRange: (range: Range) => void }) {
  return (
    <div className="tabs" role="group" aria-label="Time range">
      {RANGES.map((option) => (
        <button
          key={option.key}
          type="button"
          className="tab"
          aria-pressed={option.key === range.key}
          onClick={() => onRange(option)}
        >
          {option.label}
        </button>
      ))}
    </div>
  );
}

function duration(ms: number): string {
  return ms < 60_000 ? `${Math.round(ms / 1000)} s` : ms < 3_600_000 ? `${Math.round(ms / 60_000)} min` : `${Math.round(ms / 3_600_000)} h`;
}

/** The first reading across every series, or null before any arrive. */
export function historyStart(history: Telemetry | undefined): number | null {
  if (!history) return null;
  const firsts = history.series.map((s) => s.points[0]?.t).filter((t): t is number => t !== undefined);
  return firsts.length ? Math.min(...firsts) - history.bucket_ms / 2 : null;
}

interface Props {
  range: Range;
  onRange: (range: Range) => void;
  history: Telemetry | undefined;
  /** The series that best shows how much of the window has data. */
  primary: Point[];
  /** Names the primary series when other charts on the page have their own coverage: "CPU". */
  primaryLabel?: string;
  failed: boolean;
  /** When the history last loaded, for "History paused". */
  loadedAt: number | undefined;
  /** Compact single-row desktop readout leading with the selected metric. */
  inspect?: ReactNode;
  /** Expandable desktop tray of all correlated readings, never clipped. */
  inspectMore?: ReactNode;
  /** Phone bottom-dock inspection card body (selected metric + correlated values). */
  inspectPanel?: ReactNode;
  /** True when the cursor is pinned (tap/click/keyboard) rather than transient hover. */
  pinned?: boolean;
  /** Timestamp of when the pin was committed, to ignore synthetic post-tap clicks. */
  pinnedAt?: number;
  /** Chart id (`data-chart-id`) currently being inspected so phone dock keeps it visible. */
  inspectSource?: string;
  onLive?: () => void;
}

/**
 * One time range, its coverage, pause status and the inspected moment, in the
 * same place on every device page. Keeps the top sticky bar compact on phone
 * (inspection lives in a bottom dock so tapping never shifts or covers the plot)
 * and keeps pause warnings visible even while pinned.
 */
export function Toolbar(props: Props) {
  const { history, range } = props;
  const [moreOpen, setMoreOpen] = useState(false);
  const dockRef = useRef<HTMLDivElement>(null);
  // Each dock action requires a fresh pointerdown after mount (or keyboard detail === 0),
  // so a single low phone tap that creates the dock can never activate More readings or Back to live.
  const moreArmed = useRef(false);
  const liveArmed = useRef(false);
  const lastPositionedPin = useRef<string | null>(null);
  const prevMoreOpen = useRef(false);

  const hasInspect = Boolean(props.inspect);
  const hasInspectMore = Boolean(props.inspectMore);
  const hasInspectPanel = Boolean(props.inspectPanel);

  useEffect(() => {
    if (!hasInspect || !hasInspectMore) setMoreOpen(false);
  }, [hasInspect, hasInspectMore]);

  useEffect(() => {
    moreArmed.current = false;
    liveArmed.current = false;
  }, [props.pinned, props.pinnedAt]);

  // On phone, position the tapped plot once on a new pin or explicit dock expansion so it
  // clears the fixed bottom dock without interfering with subsequent manual scrolling.
  useLayoutEffect(() => {
    if (!props.pinned || !hasInspectPanel || !props.inspectSource) {
      lastPositionedPin.current = null;
      prevMoreOpen.current = moreOpen;
      return;
    }
    const pinKey = `${props.pinnedAt ?? 0}:${props.inspectSource}`;
    const isNewPin = lastPositionedPin.current !== pinKey;
    const isExpanding = !prevMoreOpen.current && moreOpen;
    prevMoreOpen.current = moreOpen;
    if (!isNewPin && !isExpanding) return;
    lastPositionedPin.current = pinKey;

    if (window.innerWidth > 767) return;
    const dock = dockRef.current;
    if (!dock) return;
    const plot = document.querySelector(`[data-chart-id="${props.inspectSource}"]`);
    if (!plot) return;
    const dockRect = dock.getBoundingClientRect();
    const tbRect = document.querySelector(".toolbar-wrap")?.getBoundingClientRect();
    const topSafe = (tbRect ? tbRect.bottom : 87) + 12;
    const bottomSafe = dockRect.top - 12;
    const plotRect = plot.getBoundingClientRect();
    if (plotRect.bottom > bottomSafe && plotRect.top < window.innerHeight) {
      const needed = plotRect.bottom - bottomSafe;
      const roomAbove = Math.max(0, plotRect.top - topSafe);
      const delta = Math.min(needed, roomAbove);
      if (delta > 2) window.scrollBy({ top: Math.ceil(delta), behavior: "instant" });
    } else if (isNewPin && plotRect.top < topSafe) {
      const delta = plotRect.top - topSafe;
      if (delta < -2) window.scrollBy({ top: Math.floor(delta), behavior: "instant" });
    }
  }, [props.pinned, props.pinnedAt, props.inspectSource, hasInspectPanel, moreOpen]);

  const intervals = history ? Math.round((history.to - history.from) / history.bucket_ms) : 0;
  const start = historyStart(history);
  const late = history && start !== null && start > history.from + history.bucket_ms * 2;
  const shorter = late ? RANGES.find((r) => r.ms < range.ms && r.ms >= history!.to - start!) : undefined;
  const pauseText =
    props.failed && history
      ? `History paused · updated ${props.loadedAt ? timeWithSeconds(props.loadedAt) : "earlier"} · retrying`
      : props.failed
        ? "History unavailable · retrying"
        : null;

  const handleToggleMore = (e: MouseEvent<HTMLButtonElement>) => {
    const armed = moreArmed.current;
    moreArmed.current = false;
    // Pointer click (detail > 0) must originate from a fresh pointerdown on this button.
    if (e.detail !== 0 && !armed) return;
    setMoreOpen((v) => !v);
  };

  const handleBackToLive = (e: MouseEvent<HTMLButtonElement>) => {
    const armed = liveArmed.current;
    liveArmed.current = false;
    if (e.detail !== 0 && !armed) return;
    props.onLive?.();
  };

  return (
    <>
      <div className="toolbar-wrap">
        <div className="toolbar">
          <div className="toolbar-info" aria-live="polite">
            {props.inspect && <div className="toolbar-inspect-desktop">{props.inspect}</div>}
            <div className={props.inspect ? "toolbar-status-fallback" : "toolbar-status"}>
              {pauseText ? (
                <span className="paused figures">{pauseText}</span>
              ) : history ? (
                <span className="quiet figures toolbar-coverage">
                  {duration(history.bucket_ms)} averages · {props.primaryLabel && `${props.primaryLabel} `}{props.primary.length} of {intervals} intervals with data
                  {late && ` · history starts ${time(start!)}`}
                  {shorter && (
                    <>
                      {" · "}
                      <button type="button" className="link toolbar-action" onClick={() => props.onRange(shorter)}>
                        Show {shorter.label}
                      </button>
                    </>
                  )}
                </span>
              ) : (
                <span className="quiet">Loading history…</span>
              )}
            </div>
          </div>
          <div className="toolbar-controls">
            {props.inspect && !props.pinned && props.inspectMore && (
              <span className="quiet small toolbar-pin-hint desktop-live">Click to pin</span>
            )}
            {props.pinned && props.inspect && props.inspectMore && (
              <button
                type="button"
                className="button button-quiet toolbar-more desktop-live"
                aria-expanded={moreOpen}
                onPointerDown={() => {
                  moreArmed.current = true;
                }}
                onPointerCancel={() => {
                  moreArmed.current = false;
                }}
                onClick={handleToggleMore}
              >
                {moreOpen ? "Less" : "More readings"}
              </button>
            )}
            {props.pinned && props.onLive && (
              <button
                type="button"
                className="button button-quiet toolbar-live desktop-live"
                onPointerDown={() => {
                  liveArmed.current = true;
                }}
                onPointerCancel={() => {
                  liveArmed.current = false;
                }}
                onClick={handleBackToLive}
              >
                Back to live
              </button>
            )}
            <RangeTabs range={range} onRange={props.onRange} />
          </div>
        </div>
        {pauseText && props.inspect && (
          <p className="paused small figures toolbar-paused" role="status">
            {pauseText}
          </p>
        )}
        {moreOpen && props.pinned && props.inspect && props.inspectMore && (
          <div className="inspect-more" role="region" aria-label="All readings at inspected interval">
            {props.inspectMore}
          </div>
        )}
      </div>
      {props.inspectPanel && (
        <div className="inspect-panel" ref={dockRef} role="status" aria-live="polite">
          {pauseText && <p className="paused small figures">{pauseText}</p>}
          <div className="inspect-panel-body">{props.inspectPanel}</div>
          {moreOpen && props.inspectMore && (
            <div className="inspect-more-dock" role="region" aria-label="All readings at inspected interval">
              {props.inspectMore}
            </div>
          )}
          <div className="inspect-panel-actions">
            {props.inspectMore && (
              <button
                type="button"
                className="button button-quiet toolbar-more"
                aria-expanded={moreOpen}
                onPointerDown={() => {
                  moreArmed.current = true;
                }}
                onPointerCancel={() => {
                  moreArmed.current = false;
                }}
                onClick={handleToggleMore}
              >
                {moreOpen ? "Less" : "More readings"}
              </button>
            )}
            {props.pinned && props.onLive && (
              <button
                type="button"
                className="button button-quiet toolbar-live"
                onPointerDown={() => {
                  liveArmed.current = true;
                }}
                onPointerCancel={() => {
                  liveArmed.current = false;
                }}
                onClick={handleBackToLive}
              >
                Back to live
              </button>
            )}
          </div>
        </div>
      )}
    </>
  );
}
