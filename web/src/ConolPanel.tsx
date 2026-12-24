import { Fragment, type ReactNode } from "react";
import type { Capability, Point } from "./api";
import { CONOL, type Environment, HARNESSES, type Line, type Scope, scopeIds, sessions } from "./conol";
import { reading } from "./host";
import { type ChartSeries, type Cursor, TimeChart, type ValueAxis, type Window } from "./TimeChart";

/**
 * "3 working · 1 waiting", or one line per environment. Lines break between
 * the role and its counts and between counts, never inside "3 working", and a
 * separator stays at the end of the phrase before it.
 */
export function Lead({ lines }: { lines: Line[] }) {
  const counts = (list: string[]) =>
    list.map((part, i) => (
      <Fragment key={part}>
        {i > 0 && " "}
        <span className="phrase">
          {part}
          {i < list.length - 1 && " ·"}
        </span>
      </Fragment>
    ));
  if (lines.length === 1 && !lines[0]!.role) return <>{counts(lines[0]!.counts)}</>;
  return (
    <>
      {lines.map((line) => (
        <span key={line.role} className={`lead-line${line.unavailable ? " lead-unavailable" : ""}`}>
          {line.role} {counts(line.counts)}
        </span>
      ))}
    </>
  );
}

interface Props {
  caps: Map<string, Capability>;
  /** Configured environments, empty when the values are not current. */
  envs: Environment[];
  scope: Scope;
  scopes: { scope: Scope; label: string }[];
  onScope: (scope: Scope) => void;
  points: (id: string) => Point[];
  lockedOf: (id: string) => Point | null | undefined;
  peak: (list: Point[]) => number;
  axis: (max: number) => ValueAxis;
  rangeName: string;
  chart: {
    window: Window;
    cursor: Cursor | null;
    onCursor: (cursor: Cursor | null) => void;
    historyStart: number | null;
    live: boolean;
    fetchedAt: number | undefined;
    lockedPartialThrough: number | null | undefined;
  };
}

export function ConolPanel(props: Props) {
  const { caps, envs, scope, points, peak } = props;
  const ids = scopeIds(scope);
  const working = points(ids.working);
  const waiting = points(ids.waiting);
  const scopeLabel = props.scopes.find((s) => s.scope === scope)?.label ?? "All";

  const line = (id: string, label: string, tone: string, extra: Partial<ChartSeries> = {}): ChartSeries => {
    const now = reading(caps, id);
    return {
      key: id,
      label,
      points: points(id),
      tone,
      form: "step",
      format: sessions,
      // A value from before a disconnect is not "now".
      now: props.chart.live ? (now === null ? "–" : String(now)) : undefined,
      lockedPoint: props.lockedOf(id),
      ...extra,
    };
  };
  const { from, to, bucketMs } = props.chart.window;
  const intervals = Math.round((to - from) / bucketMs);
  // On dense 24h views (6-min averages), draw the waiting overlay as a lighter polyline to avoid a stepped comb.
  const waitingLine = line(ids.waiting, "Waiting", "waiting", {
    form: intervals >= 200 ? "line" : "step",
    weight: 2,
    pattern: "long-dash",
    overlay: true,
  });
  const active = HARNESSES.filter((h) => peak(points(h.id)) > 0 || (reading(caps, h.id) ?? 0) > 0);
  const stacked = scope === "all" && active.length > 0;
  const series = stacked
    ? [...active.map((h) => line(h.id, h.label, h.tone)), waitingLine]
    : [line(ids.working, "Working", "s1", { fill: true }), waitingLine];

  // Coverage of this scope's own buckets: CPU coverage says nothing about sessions.
  const inWindow = (list: Point[]) => list.filter((p) => p.t >= from && p.t <= to);
  const reportedIn = (id: { working: string; waiting: string }) =>
    new Set([...inWindow(points(id.working)), ...inWindow(points(id.waiting))].map((p) => Math.floor((p.t - from) / bucketMs))).size;
  const reported = reportedIn(ids);
  const quiet = reported > 0 && peak(working) === 0 && peak(waiting) === 0;
  const activeNow = props.chart.live && ((reading(caps, ids.working) ?? 0) > 0 || (reading(caps, ids.waiting) ?? 0) > 0);
  const withHistory = props.scopes.filter((s) => s.scope !== "all" && reportedIn(scopeIds(s.scope)) > 0).map((s) => s.label);
  const down = envs.filter((e) => e.state === "unavailable").map((e) => e.role);
  const firsts = [working[0]?.t, waiting[0]?.t].filter((t): t is number => t !== undefined);
  const historyStart = firsts.length ? Math.min(...firsts) - bucketMs / 2 : null;

  const coverage = [`${scope === "all" ? "All engines" : scopeLabel} · ${reported} of ${intervals} intervals reported.`];
  if (quiet) coverage.push(activeNow ? "Current activity has not reached the history yet." : reported < intervals ? "No activity in those samples." : "");
  else if (reported > 0 && reported < intervals)
    coverage.push(
      scope === "all" && down.length
        ? `Combined counts stop while ${down.join(" and ")} ${down.length > 1 ? "are" : "is"} unavailable.`
        : "Blank stretches had no report.",
    );
  const emptyNote =
    scope === "all" && withHistory.length && props.scopes.length > 2
      ? { head: "Combined history unavailable.", detail: `Select ${withHistory.join(" or ")} to see its readings.` }
      : { head: "No session history in this range.", detail: "Try a longer time range." };

  return (
    <section className="panel chart-panel chart-panel-wide" id="chart-conol">
      <header className="panel-head">
        <div>
          <h2>Coding agents</h2>
          <p className="quiet">Conol sessions with a turn in progress, and those waiting on a person.</p>
        </div>
        {props.scopes.length > 2 && (
          <div className="chips" role="group" aria-label="Environment">
            {props.scopes.map((s) => (
              <button
                key={s.scope}
                type="button"
                className="chip"
                aria-pressed={s.scope === scope}
                onClick={() => props.onScope(s.scope)}
              >
                {s.label}
              </button>
            ))}
          </div>
        )}
      </header>
      <p className="quiet small figures conol-coverage">{coverage.filter(Boolean).join(" ")}</p>
      <TimeChart
        {...props.chart}
        historyStart={historyStart}
        id="conol"
        name={`${scope === "all" ? "Conol" : scopeLabel} sessions, ${props.rangeName}`}
        series={series}
        stacked={stacked}
        axis={props.axis(Math.max(peak(working), peak(waiting)))}
        height={170}
        zeroNote={quiet && !activeNow ? "No activity recorded in sampled intervals." : undefined}
        emptyNote={emptyNote}
        summary={
          working.length > 0 &&
          !quiet && (
            <>
              Interval averages
              {stacked
                ? ", working stacked by agent"
                : props.scopes.length > 2 && scope !== "all"
                  ? ", total working (per-agent split is under All)"
                  : ""}
              . Sampled peak {peak(working)} working · {peak(waiting)} waiting
            </>
          )
        }
      />
      <Environments caps={caps} envs={envs} />
    </section>
  );
}

function Environments({ caps, envs }: { caps: Map<string, Capability>; envs: Environment[] }) {
  if (!envs.length) return <p className="quiet small conol-none">No current session counts.</p>;
  const cell = (n: number | null, muted = false): ReactNode => (
    <td className={`figures${muted ? " quiet" : ""}`}>{n ?? "–"}</td>
  );
  const total = reading(caps, CONOL.working);
  return (
    <table className="conol-envs">
      <thead>
        <tr>
          <th scope="col">Now</th>
          <th scope="col">Working</th>
          <th scope="col">Waiting</th>
          <th scope="col">Idle</th>
        </tr>
      </thead>
      <tbody>
        {envs.map((e) => {
          const stopped = e.state === "stopped";
          return (
            <tr key={e.slot}>
              <th scope="row">
                {e.role}
                <span className="quiet small">
                  {e.state === "ok" ? e.agents : stopped ? "Stopped" : `Unavailable · ${e.reason}`}
                </span>
              </th>
              {cell(stopped ? (e.working ?? 0) : e.working, stopped)}
              {cell(stopped ? (e.waiting ?? 0) : e.waiting, stopped)}
              {cell(stopped ? (e.idle ?? 0) : e.idle, stopped)}
            </tr>
          );
        })}
        {envs.length > 1 && (
          <tr>
            <th scope="row">
              All
              {total === null && <span className="quiet small">Incomplete while an environment is unavailable</span>}
            </th>
            {cell(total)}
            {cell(reading(caps, CONOL.waiting))}
            {cell(reading(caps, CONOL.idle))}
          </tr>
        )}
      </tbody>
    </table>
  );
}
