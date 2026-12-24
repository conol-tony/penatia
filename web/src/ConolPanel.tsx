import { Fragment, type ReactNode } from "react";
import type { Capability, Point } from "./api";
import { CONOL, type Environment, HARNESSES, type Scope, scopeIds, sessions } from "./conol";
import { reading } from "./host";
import { type ChartSeries, type Cursor, TimeChart, type ValueAxis, type Window } from "./TimeChart";

/** "3 working · 1 waiting", breaking only between phrases. */
export function Lead({ parts }: { parts: string[] }) {
  return (
    <>
      {parts.map((part, i) => (
        <Fragment key={part}>
          {i > 0 && " · "}
          <span className="phrase">{part}</span>
        </Fragment>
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
  const waitingLine = line(ids.waiting, "Waiting", "waiting", { pattern: "long-dash", overlay: true });
  const active = HARNESSES.filter((h) => peak(points(h.id)) > 0 || (reading(caps, h.id) ?? 0) > 0);
  const stacked = scope === "all" && active.length > 0;
  const series = stacked
    ? [...active.map((h) => line(h.id, h.label, h.tone)), waitingLine]
    : [line(ids.working, "Working", "s1"), waitingLine];
  const quiet = working.length > 0 && peak(working) === 0 && peak(waiting) === 0;

  return (
    <section className="panel chart-panel chart-panel-wide" id="chart-conol">
      <header className="panel-head">
        <div>
          <h2>Coding agents</h2>
          <p className="quiet">Conol sessions with a turn in progress, and those waiting on a person.</p>
        </div>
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
      </header>
      <TimeChart
        {...props.chart}
        id="conol"
        name={`${scope === "all" ? "Conol" : scopeLabel} sessions, ${props.rangeName}`}
        series={series}
        stacked={stacked}
        axis={props.axis(Math.max(peak(working), peak(waiting)))}
        height={170}
        zeroNote={quiet ? "No sessions were working or waiting in this range." : undefined}
        summary={
          working.length > 0 && (
            <>
              Interval averages{stacked && ", working stacked by agent"}. Sampled peak {peak(working)} working ·{" "}
              {peak(waiting)} waiting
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
  const cell = (n: number | null): ReactNode => <td className="figures">{n ?? "–"}</td>;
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
        {envs.map((e) => (
          <tr key={e.slot}>
            <th scope="row">
              {e.role}
              <span className="quiet small">
                {e.state === "ok" ? e.agents : e.state === "stopped" ? "Stopped" : `Unavailable · ${e.reason}`}
              </span>
            </th>
            {cell(e.working)}
            {cell(e.waiting)}
            {cell(e.idle)}
          </tr>
        ))}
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
