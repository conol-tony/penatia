import type { ReactNode } from "react";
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
  failed: boolean;
  /** When the history last loaded, for "History paused". */
  loadedAt: number | undefined;
  /** Compact single-row desktop readout when inspecting. */
  inspect?: ReactNode;
  /** Phone in-flow inspection card body (time, values, extrema, count) so no floating tooltip is needed. */
  inspectPanel?: ReactNode;
  /** True when the cursor is pinned (tap/click/keyboard) rather than transient hover. */
  pinned?: boolean;
  onLive?: () => void;
}

/**
 * One time range, its coverage, pause status and the inspected moment, in the
 * same place on every device page. Keeps height steady while hovering and
 * always surfaces paused-history warnings even while pinned.
 */
export function Toolbar(props: Props) {
  const { history, range } = props;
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

  return (
    <div className="toolbar-wrap">
      <div className="toolbar">
        <div className="toolbar-info" aria-live="polite">
          {props.inspect ? (
            <div className="toolbar-inspect-desktop">{props.inspect}</div>
          ) : pauseText ? (
            <span className="paused figures">{pauseText}</span>
          ) : history ? (
            <span className="quiet figures toolbar-coverage">
              {duration(history.bucket_ms)} averages · {props.primary.length} of {intervals} intervals with data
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
        <div className="toolbar-controls">
          {props.pinned && props.onLive && (
            <button type="button" className="button button-quiet toolbar-live desktop-live" onClick={props.onLive}>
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
      {props.inspectPanel && (
        <div className="inspect-panel" role="status" aria-live="polite">
          <div className="inspect-panel-body">{props.inspectPanel}</div>
          {props.pinned && props.onLive && (
            <button type="button" className="button button-quiet toolbar-live" onClick={props.onLive}>
              Back to live
            </button>
          )}
        </div>
      )}
    </div>
  );
}
