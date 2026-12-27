import { type ReactNode, useCallback, useEffect, useState } from "react";
import { MODE_LABELS, describeAgentUpdate } from "./agentUpdates";
import type { Capability, Device, Point, Telemetry } from "./api";
import { nearest, zeroAxis } from "./chart";
import { CONOL, CONOL_SERIES, SLOTS, type Scope, byAgent, environments, scopeIds, sessions, summarize } from "./conol";
import { ConolPanel, Lead } from "./ConolPanel";
import { ago, bytes, byteTicks, percent } from "./format";
import {
  HOST,
  type HostHealth,
  LEVEL_WORD,
  type Level,
  type Signal,
  THRESHOLDS,
  VOLUME_METRIC,
  agentKindLabel,
  agentKinds,
  agentTone,
  cores,
  cpuCoverageLabel,
  hostVolumes,
  hostCapabilities,
  isMacOs,
  offenders,
  reading,
  signal,
  swapPercent,
  verdictHeadline,
  worst,
} from "./host";
import { display, label } from "./model";
import { type ChartSeries, type Cursor, MiniTrend, TimeChart, type ValueAxis, type Window, formatBucketSpan } from "./TimeChart";
import { type Range, Toolbar, historyStart } from "./Toolbar";

/** Status in a shape and a word as well as a colour. */
export function Mark({ level, quiet }: { level: Level | undefined; quiet?: boolean }) {
  if (!level || level === "ok") return null;
  return (
    <span className={`mark mark-${level}`}>
      <span aria-hidden="true">{level === "crit" ? "●" : "▲"}</span>
      {!quiet && ` ${LEVEL_WORD[level]}`}
      {quiet && <span className="visually-hidden">{LEVEL_WORD[level]}</span>}
    </span>
  );
}

/** "Under pressure: ● Disk 96% full (Critical) · ▲ RAM 84% used (High)", worst first. */
export function Verdict({ list, compact }: { list: Signal[]; compact?: boolean }) {
  const bad = offenders(list);
  if (!bad.length) return null;
  const level = worst(bad);
  return (
    <div className={`verdict verdict-${level}${compact ? " verdict-compact" : ""}`} role="status">
      <span className="verdict-head">
        <span aria-hidden="true">{level === "crit" ? "●" : "▲"}</span> {verdictHeadline(bad)}
      </span>
      <span className="verdict-items">
        {bad.map((s, i) => (
          <span key={s.key} className={`verdict-item level-${s.level}`}>
            {i > 0 && <span className="sep"> · </span>}
            <span aria-hidden="true">{s.level === "crit" ? "●" : "▲"}</span> {s.phrase}{" "}
            <span className="verdict-level">({LEVEL_WORD[s.level]})</span>
          </span>
        ))}
      </span>
    </div>
  );
}

export function points(history: Telemetry | undefined, id: string): Point[] {
  return history?.series.find((s) => s.capability === id)?.points ?? [];
}

export function windowOf(history: Telemetry): Window {
  return { from: history.from, to: history.to, bucketMs: history.bucket_ms };
}

function stats(list: Point[]) {
  if (!list.length) return null;
  let min = Infinity;
  let max = -Infinity;
  let sum = 0;
  let n = 0;
  for (const p of list) {
    min = Math.min(min, p.min);
    max = Math.max(max, p.max);
    sum += p.v * p.n;
    n += p.n;
  }
  return { min, max, avg: sum / Math.max(1, n) };
}

function Summary({ list, format }: { list: Point[]; format: (v: number) => string }) {
  const s = stats(list);
  return s ? (
    <>
      min {format(s.min)} · avg {format(s.avg)} · max {format(s.max)}
    </>
  ) : null;
}

const pct = (v: number) => percent(v);
const pct1 = (v: number) => percent(v, 1);
const load = (v: number) => v.toFixed(1);
const count = (v: number) => (Number.isInteger(v) ? String(v) : v.toFixed(1));
const gib = (v: number) => bytes(v, "B", true);
const rate = (v: number) => bytes(v, "B/s");

const PERCENT_AXIS: ValueAxis = { max: 100, ticks: [0, 25, 50, 75, 100], labels: ["0%", "25%", "50%", "75%", "100%"] };

function byteAxis(max: number, unit: string, binary = false): ValueAxis {
  const axis = zeroAxis(Math.max(max, binary ? 1024 ** 2 : 1000), { base: binary ? 1024 : 1000 });
  return { max: axis.hi, ticks: axis.ticks, labels: byteTicks(axis.ticks, unit, binary) };
}

function countAxis(max: number): ValueAxis {
  const axis = zeroAxis(Math.max(max, 2), { integer: true });
  return { max: axis.hi, ticks: axis.ticks, labels: axis.ticks.map(String) };
}

function peak(...lists: Point[][]): number {
  return Math.max(0, ...lists.flatMap((l) => l.map((p) => p.max)));
}

function Tile(props: {
  id: string;
  title: string;
  /** Border severity (highest in this group). */
  borderLevel?: Level;
  /** Badge bound directly to the headline metric itself. */
  headLevel?: Level;
  /** Colour of the headline value (same metric as headLevel). */
  valueLevel?: Level;
  value: ReactNode;
  unit?: string;
  lines: ReactNode[];
  trend?: ReactNode;
  onOpen: () => void;
}) {
  return (
    <button
      type="button"
      className={`summary-tile level-${props.borderLevel ?? props.headLevel ?? "ok"}`}
      onClick={props.onOpen}
    >
      <span className="summary-head">
        <span className="summary-title">{props.title}</span>
        <Mark level={props.headLevel} />
      </span>
      <span className={`summary-value figures level-${props.valueLevel ?? "ok"}`}>
        {props.value}
        {props.unit && (
          <>
            {" "}
            <span className="summary-unit">{props.unit}</span>
          </>
        )}
      </span>
      {props.lines.map((line, i) => (
        <span key={i} className="summary-line figures">
          {line}
        </span>
      ))}
      {props.trend}
    </button>
  );
}

/** Persistent colours by agent kind; after five active kinds, the rest fold into "Other". */
function agentStack(kinds: Capability[], history: Telemetry | undefined) {
  const ranked = kinds
    .map((c) => ({ c, points: points(history, c.id), now: typeof c.value === "number" ? c.value : 0, tone: agentTone(c.id) }))
    .map((k) => ({ ...k, peak: peak(k.points) }))
    .sort((a, b) => b.now - a.now || b.peak - a.peak || agentKindLabel(a.c).localeCompare(agentKindLabel(b.c)));
  const active = ranked.filter((k) => k.peak > 0 || k.now > 0);
  const idle = ranked.filter((k) => !(k.peak > 0 || k.now > 0));
  const shown = active.slice(0, 5);
  const rest = active.slice(5);
  const series: ChartSeries[] = shown.map((k) => ({
    key: k.c.id,
    label: agentKindLabel(k.c),
    points: k.points,
    tone: k.tone,
    format: count,
    now: String(k.now),
  }));
  if (rest.length) {
    const sum = new Map<number, Point>();
    for (const k of rest)
      for (const p of k.points) {
        const s = sum.get(p.t);
        sum.set(p.t, s ? { ...s, v: s.v + p.v, min: s.min + p.min, max: s.max + p.max } : { ...p });
      }
    series.push({
      key: "other",
      label: "Other",
      points: [...sum.values()].sort((a, b) => a.t - b.t),
      tone: "other",
      format: count,
      now: String(rest.reduce((n, k) => n + k.now, 0)),
    });
  }
  return { ranked: active, idle, series, shownIds: new Set(shown.map((k) => k.c.id)) };
}

interface PinnedSnapshot {
  t: number;
  bucketMs: number;
  partialThrough: number | null;
  points: Record<string, Point | null>;
}

interface Props {
  device: Device;
  history: Telemetry | undefined;
  /** False when the visible host capabilities have no history series to poll. */
  hasHistory?: boolean;
  /** Dedicated 1-hour telemetry for summary sparklines, independent of the selected chart range. */
  tileHistory: Telemetry | undefined;
  historyFailed: boolean;
  historyAt: number | undefined;
  /** Dispatch timestamp A of last accepted request, for "Partial · through HH:MM:SS". */
  historyDispatchAt?: number | undefined;
  /** Increments when unexpected tail or full series/metadata change forces a pin reset. */
  historyResetCount?: number;
  /** Stable ordered endpoint/capability membership key for the main telemetry stream. */
  membershipKey?: string;
  range: Range;
  onRange: (range: Range) => void;
  /** The device and gateway are both online: values are current. */
  live: boolean;
  /** Shared range-independent evaluated health (includes 300 s CPU window & hysteresis). */
  health: HostHealth;
}

export function HostView({
  device,
  history,
  hasHistory,
  tileHistory,
  historyFailed,
  historyAt,
  historyDispatchAt,
  historyResetCount = 0,
  membershipKey = "",
  range,
  onRange,
  live,
  health,
}: Props) {
  const inspectKey = `${device.id}\0${range.key}\0${membershipKey}\0${historyResetCount}`;
  const [cursorState, setCursorState] = useState<{ key: string; cursor: Cursor } | null>(null);
  const [lockedState, setLockedState] = useState<{ key: string; locked: PinnedSnapshot } | null>(null);
  const [picked, setPicked] = useState<Scope>("all");

  // Synchronously invalidate inspection state on key/schema change before displaying replacement data.
  const cursor = cursorState && cursorState.key === inspectKey ? cursorState.cursor : null;
  const locked = lockedState && lockedState.key === inspectKey ? lockedState.locked : null;

  useEffect(() => {
    setCursorState(null);
    setLockedState(null);
  }, [inspectKey]);

  useEffect(() => {
    if (!history) return;
    setCursorState((cur) =>
      cur && cur.key === inspectKey && !cur.cursor.pinned && (cur.cursor.t < history.from || cur.cursor.t > history.to)
        ? null
        : cur,
    );
  }, [history, inspectKey]);

  const partialCutoff = historyDispatchAt ?? historyAt;

  const caps = hostCapabilities(device);
  const get = (id: string) => reading(caps, id);
  const p = useCallback((id: string) => points(history, id), [history]);
  const kinds = agentKinds(caps);

  const handleCursor = useCallback(
    (next: Cursor | null) => {
      setCursorState(next ? { key: inspectKey, cursor: next } : null);
      // An empty pin is frozen too: another scope may have readings in the same bucket.
      if (!next || !next.pinned || !history) {
        setLockedState(null);
        return;
      }
      const reach = history.bucket_ms * 0.75;
      const snap: Record<string, Point | null> = {};
      const ids = [
        HOST.cpu,
        HOST.load1,
        HOST.load5,
        HOST.load15,
        HOST.memoryUsed,
        HOST.swapUsed,
        HOST.rx,
        HOST.tx,
        HOST.read,
        HOST.write,
        HOST.diskFree,
        HOST.agents,
        ...kinds.map((k) => k.id),
        ...CONOL_SERIES,
      ];
      for (const id of ids) snap[id] = nearest(points(history, id), next.t, reach);
      const effBucket = next.bucketMs ?? history.bucket_ms;
      const partialThrough = partialCutoff && next.t + effBucket / 2 > partialCutoff + 1000 ? partialCutoff : null;
      setLockedState({
        key: inspectKey,
        locked: { t: next.t, bucketMs: effBucket, partialThrough, points: snap },
      });
    },
    [inspectKey, history, partialCutoff, kinds],
  );

  const n = cores(caps);
  const list = health.signals;
  const status = (key: Signal["key"]) => (live ? signal(list, key)?.level : undefined);
  const scroll = (id: string) => document.getElementById(id)?.scrollIntoView({ behavior: "smooth", block: "start" });
  const agents = caps.get(HOST.agents);
  const agentLabel = agents ? label(agents) : "Agent CLIs";
  const stack = agentStack(kinds, history);

  // Counts are hidden while they are not current. Their history stays.
  const configured = environments(caps);
  const envs = live ? configured : [];
  const conol = live ? summarize(caps) : null;
  const scopes: { scope: Scope; label: string }[] = [
    { scope: "all", label: "All" },
    ...SLOTS.flatMap((slot) => {
      const role = configured.find((e) => e.slot === slot)?.role;
      return role || p(scopeIds(slot).working).length ? [{ scope: slot, label: role ?? `Environment ${slot + 1}` }] : [];
    }),
  ];
  const scope = scopes.some((s) => s.scope === picked) ? picked : "all";

  const cpu = get(HOST.cpu);
  const [l1, l5, l15] = [get(HOST.load1), get(HOST.load5), get(HOST.load15)];
  const memory = get(HOST.memory);
  const [memUsed, memTotal] = [get(HOST.memoryUsed), get(HOST.memoryTotal)];
  const [swapUsed, swapTotal] = [get(HOST.swapUsed), get(HOST.swapTotal)];
  const [free, total] = [get(HOST.diskFree), get(HOST.diskTotal)];
  const volumes = hostVolumes(caps);
  const swap = swapPercent(caps);
  const [rx, tx, rd, wr] = [get(HOST.rx), get(HOST.tx), get(HOST.read), get(HOST.write)];
  const diskRates = caps.has(HOST.read) || caps.has(HOST.write);
  const ratio = l5 !== null && n ? l5 / n : null;
  const direction = l1 !== null && l15 !== null && l15 > 0 ? (l1 / l15 > 1.1 ? "rising" : l1 / l15 < 0.9 ? "falling" : "steady") : null;
  const worse = (a?: Level, b?: Level): Level | undefined => (a === "crit" || b === "crit" ? "crit" : a === "warn" || b === "warn" ? "warn" : a ?? b);
  const hour = history ? windowOf(history) : null;
  const tileWin = tileHistory ? windowOf(tileHistory) : null;
  const tilePoints = (id: string) => points(tileHistory, id);
  const start = historyStart(history);
  const cpuNote = live ? cpuCoverageLabel(health.cpu) : null;

  // Positive current counts only for summary (matches Overview tile consistently).
  const runningKinds = kinds
    .filter((c) => typeof c.value === "number" && c.value > 0)
    .sort((a, b) => (b.value as number) - (a.value as number) || agentKindLabel(a).localeCompare(agentKindLabel(b)));
  const topKinds = runningKinds.slice(0, 2).map((k) => `${agentKindLabel(k)} ${k.value}`);
  const more = runningKinds.length - 2;

  const lockedOf = (id: string): Point | null | undefined => (cursor?.pinned && locked ? locked.points[id] : undefined);
  const lockedPartialThrough = cursor?.pinned && locked ? locked.partialThrough : undefined;
  const hasCpuChart = caps.has(HOST.cpu);
  const hasLoadChart = caps.has(HOST.load1) || caps.has(HOST.load5) || caps.has(HOST.load15);
  const hasHistorySeries =
    hasHistory ??
    (hasCpuChart ||
      hasLoadChart ||
      caps.has(HOST.memoryUsed) ||
      caps.has(HOST.swapUsed) ||
      caps.has(HOST.rx) ||
      caps.has(HOST.tx) ||
      diskRates ||
      caps.has(HOST.diskFree) ||
      Boolean(agents) ||
      kinds.length > 0 ||
      CONOL_SERIES.some((id) => caps.has(id)));
  const primarySeries = hasCpuChart
    ? { points: p(HOST.cpu), label: "CPU" as string | undefined }
    : caps.has(HOST.memoryUsed)
      ? { points: p(HOST.memoryUsed), label: "RAM" as string | undefined }
      : caps.has(HOST.diskFree)
        ? { points: p(HOST.diskFree), label: "Disk" as string | undefined }
        : { points: history?.series[0]?.points ?? [], label: undefined };

  const charts: ReactNode[] = [];
  if (history && hour) {
    const common = {
      window: hour,
      cursor,
      onCursor: handleCursor,
      historyStart: start,
      live,
      fetchedAt: partialCutoff,
      lockedPartialThrough,
    };
    if (hasCpuChart || hasLoadChart) {
      charts.push(
        <section className="panel chart-panel" id="chart-cpu" key="cpu">
          <header className="panel-head">
            <div>
              <h2>{hasCpuChart && hasLoadChart ? "CPU and load" : hasCpuChart ? "CPU" : "Load"}</h2>
              <p className="quiet">
                {hasCpuChart && "CPU busy across all cores."}
                {hasCpuChart && hasLoadChart && " "}
                {hasLoadChart && (
                  <>
                    Load counts runnable work and has no unit
                    {n ? `; the dashed line marks ${n} logical CPUs.` : "; this agent does not report its CPU count yet."}
                  </>
                )}
              </p>
            </div>
          </header>
          {hasCpuChart && (
            <TimeChart
              {...common}
              id="cpu"
              name={`CPU busy, ${range.name}`}
              series={[
                {
                  key: "cpu",
                  label: "CPU busy",
                  points: p(HOST.cpu),
                  tone: "s1",
                  form: "area",
                  band: true,
                  format: pct1,
                  now: cpu === null ? "–" : pct1(cpu),
                  lockedPoint: lockedOf(HOST.cpu),
                },
              ]}
              axis={PERCENT_AXIS}
              height={150}
              summary={<Summary list={p(HOST.cpu)} format={pct} />}
            />
          )}
          {hasLoadChart && (
            <TimeChart
              {...common}
              id="load"
              name={`Load average, ${range.name}`}
              series={[
                {
                  key: "l1",
                  label: "1 min",
                  points: p(HOST.load1),
                  tone: "s2",
                  weight: 2,
                  pattern: "long-dash",
                  format: load,
                  now: l1 === null ? "–" : load(l1),
                  lockedPoint: lockedOf(HOST.load1),
                },
                {
                  key: "l5",
                  label: "5 min",
                  points: p(HOST.load5),
                  tone: "s2",
                  weight: 1,
                  pattern: "solid",
                  format: load,
                  now: l5 === null ? "–" : load(l5),
                  lockedPoint: lockedOf(HOST.load5),
                },
                {
                  key: "l15",
                  label: "15 min",
                  points: p(HOST.load15),
                  tone: "s2",
                  weight: 2,
                  pattern: "dot",
                  format: load,
                  now: l15 === null ? "–" : load(l15),
                  lockedPoint: lockedOf(HOST.load15),
                },
              ]}
              axis={(() => {
                const a = zeroAxis(Math.max(peak(p(HOST.load1), p(HOST.load5), p(HOST.load15)), n ? n * 1.5 : 1));
                return { max: a.hi, ticks: a.ticks, labels: a.ticks.map(String) };
              })()}
              rules={n ? [{ value: n, label: `${n} cores` }] : undefined}
              height={130}
            />
          )}
        </section>,
      );
    }
    if (caps.has(HOST.memoryUsed) || caps.has(HOST.swapUsed)) {
      charts.push(
        <section className="panel chart-panel" id="chart-memory" key="memory">
          <header className="panel-head">
            <div>
              <h2>Memory and swap</h2>
              <p className="quiet">Swap in use is space paged out at some point. It does not show current paging.</p>
            </div>
          </header>
          <TimeChart
            {...common}
            id="memory"
            name={`Memory used, ${range.name}`}
            series={[
              {
                key: "mem",
                label: "RAM used",
                points: p(HOST.memoryUsed),
                tone: "s3",
                form: "area",
                band: true,
                format: gib,
                now: memUsed === null ? "–" : gib(memUsed),
                lockedPoint: lockedOf(HOST.memoryUsed),
              },
            ]}
            axis={byteAxis(Math.max(memTotal ?? 0, peak(p(HOST.memoryUsed))), "B", true)}
            rules={memTotal ? [{ value: memTotal, label: `${gib(memTotal)} installed` }] : undefined}
            height={150}
            summary={<Summary list={p(HOST.memoryUsed)} format={gib} />}
          />
          <TimeChart
            {...common}
            id="swap"
            name={`Swap in use, ${range.name}`}
            series={[
              {
                key: "swap",
                label: "Swap in use",
                points: p(HOST.swapUsed),
                tone: "s4",
                form: "area",
                format: gib,
                now: swapUsed === null ? "–" : gib(swapUsed),
                lockedPoint: lockedOf(HOST.swapUsed),
              },
            ]}
            axis={byteAxis(Math.max(swapTotal ?? 0, peak(p(HOST.swapUsed))), "B", true)}
            rules={swapTotal ? [{ value: swapTotal, label: `${gib(swapTotal)} swap` }] : undefined}
            height={110}
          />
        </section>,
      );
    }
    if (caps.has(HOST.rx) || caps.has(HOST.tx)) {
      charts.push(
        <section className="panel chart-panel" id="chart-network" key="network">
          <header className="panel-head">
            <div>
              <h2>Network</h2>
              <p className="quiet">All interfaces except loopback. Tunnels and bridges can count twice.</p>
            </div>
          </header>
          <TimeChart
            {...common}
            id="network"
            name={`Network throughput, ${range.name}`}
            series={[
              {
                key: "rx",
                label: "Receive",
                points: p(HOST.rx),
                tone: "s1",
                format: rate,
                band: true,
                now: rx === null ? "–" : rate(rx),
                lockedPoint: lockedOf(HOST.rx),
              },
              {
                key: "tx",
                label: "Send",
                points: p(HOST.tx),
                tone: "s5",
                pattern: "long-dash",
                format: rate,
                band: true,
                now: tx === null ? "–" : rate(tx),
                lockedPoint: lockedOf(HOST.tx),
              },
            ]}
            axis={byteAxis(peak(p(HOST.rx), p(HOST.tx)), "B/s")}
            height={170}
          />
        </section>,
      );
    }
    if (diskRates) {
      const unavailable = caps.get(HOST.read)?.value === null && !p(HOST.read).length;
      charts.push(
        <section className="panel chart-panel" id="chart-io" key="io">
          <header className="panel-head">
            <div>
              <h2>Disk throughput · all drives</h2>
              <p className="quiet">
                {unavailable ? "This machine does not expose disk counters." : "Bytes read and written across every drive, not just /."}
              </p>
            </div>
          </header>
          <TimeChart
            {...common}
            id="io"
            name={`Disk throughput, ${range.name}`}
            series={[
              {
                key: "read",
                label: "Read",
                points: p(HOST.read),
                tone: "s3",
                format: rate,
                band: true,
                now: rd === null ? "–" : rate(rd),
                lockedPoint: lockedOf(HOST.read),
              },
              {
                key: "write",
                label: "Write",
                points: p(HOST.write),
                tone: "s4",
                pattern: "long-dash",
                format: rate,
                band: true,
                now: wr === null ? "–" : rate(wr),
                lockedPoint: lockedOf(HOST.write),
              },
            ]}
            axis={byteAxis(peak(p(HOST.read), p(HOST.write)), "B/s")}
            height={170}
          />
        </section>,
      );
    }
    if (scopes.length > 1) {
      charts.push(
        <ConolPanel
          key="conol"
          caps={caps}
          envs={envs}
          scope={scope}
          scopes={scopes}
          onScope={setPicked}
          points={p}
          lockedOf={lockedOf}
          peak={peak}
          axis={countAxis}
          rangeName={range.name}
          chart={common}
        />,
      );
    }
    if (agents || kinds.length) {
      const top = Math.max(1, ...stack.ranked.map((k) => Math.max(k.now, k.peak)));
      const lockedStackSeries = stack.series.map((s) => ({
        ...s,
        lockedPoint: s.key === "other" ? undefined : lockedOf(s.key),
      }));
      const totalAgentPts = p(HOST.agents);
      const hasZeroObservations = stack.series.length === 0 && totalAgentPts.length > 0;
      const allZeroAgents = hasZeroObservations && totalAgentPts.every((pt) => pt.v === 0 && pt.max === 0);
      const zeroBaselineSeries: ChartSeries[] = hasZeroObservations
        ? [
            {
              key: "agents-total",
              label: agentLabel,
              points: totalAgentPts,
              tone: "other",
              form: "step",
              format: count,
              now: typeof agents?.value === "number" ? String(agents.value) : "0",
              lockedPoint: lockedOf(HOST.agents),
            },
          ]
        : [];
      const agentSeries = stack.series.length > 0 ? lockedStackSeries : zeroBaselineSeries;
      charts.push(
        <section className="panel chart-panel chart-panel-wide chart-agents" id="chart-agents" key="agents">
          <header className="panel-head">
            <div>
              <h2>{agentLabel}</h2>
              <p className="quiet">
                {conol && "Processes, not sessions. "}Top-level coding CLIs, including idle processes and Conol backends. Child workers and known helpers are excluded.
              </p>
            </div>
          </header>
          <div className="agents-body">
            <TimeChart
              {...common}
              id="agents"
              name={`${agentLabel} by kind, ${range.name}`}
              series={agentSeries}
              stacked={stack.series.length > 0}
              legend={false}
              axis={countAxis(peak(totalAgentPts) || stack.series.reduce((s, k) => s + peak(k.points), 0))}
              height={170}
              zeroNote={allZeroAgents ? "No Agent CLIs ran in this range." : undefined}
              summary={
                <>
                  Interval averages, stacked by kind. <Summary list={totalAgentPts} format={count} />
                </>
              }
            />
            <ol className="ranked">
              {stack.ranked.map((k) => {
                const at = cursor
                  ? cursor.pinned && locked
                    ? locked.points[k.c.id] ?? null
                    : cursor.empty
                      ? null
                      : nearest(k.points, cursor.t, (history.bucket_ms * 3) / 4)
                  : null;
                const numericValue = cursor ? (at ? at.v : 0) : k.now;
                const value = cursor ? (at ? count(at.v) : "–") : String(k.now);
                return (
                  <li key={k.c.id}>
                    <span className={`swatch tone-${stack.shownIds.has(k.c.id) ? k.tone : "other"}`} />
                    <span className="ranked-name">{agentKindLabel(k.c)}</span>
                    <b className="figures">{value}</b>
                    <span className="ranked-bar" aria-hidden="true">
                      <span style={{ width: `${Math.min(100, (numericValue / top) * 100)}%` }} />
                    </span>
                    <span className="quiet small figures ranked-peak">peak {count(k.peak)}</span>
                  </li>
                );
              })}
              {stack.idle.length > 0 && (
                <li className="ranked-idle quiet small">Not running: {stack.idle.map((k) => agentKindLabel(k.c)).join(", ")}</li>
              )}
            </ol>
          </div>
        </section>,
      );
    }
  }
  const hasDiskHistory = Boolean(history && hour && caps.has(HOST.diskFree));
  if (hasDiskHistory || volumes.length > 0) {
    const freePoints = hasDiskHistory ? p(HOST.diskFree) : [];
    const diskAxis = byteAxis(peak(freePoints) * 1.25, "B");
    const diskSummary = stats(freePoints) ? (
      <>
        {total ? `Zoomed 0–${bytes(diskAxis.max)} of ${bytes(total)} · ` : ""}
        <Summary list={freePoints} format={(v) => bytes(v)} />
      </>
    ) : undefined;
    charts.push(
      <section className="panel chart-panel chart-panel-wide" id="chart-disk" key="disk">
        <header className="panel-head">
          <div>
            <h2>Disk space</h2>
            <p className="quiet">
              {isMacOs(caps)
                ? "On APFS, free space is shared across volumes, and used includes reserved space."
                : "Space available to unprivileged users. Filesystem reserved blocks are excluded from available space."}
            </p>
          </div>
        </header>
        {volumes.map(({ key, label, used, total, free, percentUsed }) => (
          <section key={key} className={`capacity level-${status(key) ?? "ok"}`} aria-label={label}>
            <div className="volume-heading">
              <h3>{label}</h3>
              <span className="figures">{percent(percentUsed, 1)} used <Mark level={status(key)} /></span>
            </div>
            <div className="capacity-bar" role="img" aria-label={`${percent(percentUsed, 1)} used`}>
              <span style={{ width: `${percentUsed}%` }} />
            </div>
            <div className="capacity-legend figures">
              <span><b>{bytes(used)}</b> used of {bytes(total)}</span>
              <span>{bytes(free)} available</span>
            </div>
          </section>
        ))}
        {hasDiskHistory && hour && (
          <>
            {volumes.length > 1 && <h3>Available space · {volumes.find((v) => v.key === "disk")?.label ?? "/"}</h3>}
            <TimeChart
              window={hour}
              cursor={cursor}
              onCursor={handleCursor}
              historyStart={start}
              live={live}
              fetchedAt={partialCutoff}
              lockedPartialThrough={lockedPartialThrough}
              id="disk"
              name={`Disk space available on /, ${range.name}`}
              series={[
                {
                  key: "free",
                  label: "Available",
                  points: freePoints,
                  tone: "s3",
                  form: "area",
                  format: (v) => bytes(v),
                  now: free === null ? "–" : bytes(free),
                  lockedPoint: lockedOf(HOST.diskFree),
                },
              ]}
              axis={diskAxis}
              height={120}
              summary={diskSummary}
            />
          </>
        )}
      </section>,
    );
  }

  // Build selected-metric-first desktop readout, expandable correlated tray, and phone bottom dock from one snapshot.
  const inspectData =
    cursor && history
      ? (() => {
          const bucketMs = cursor.pinned && locked ? locked.bucketMs : (cursor.bucketMs ?? history.bucket_ms);
          const outsideWindow = !!cursor.pinned && (cursor.t < history.from || cursor.t > history.to);
          // A session pin is judged by the selected scope, which can change after pinning.
          if (cursor.empty && cursor.source !== "conol") {
            return { empty: true as const, timeLabel: formatBucketSpan(cursor.t, bucketMs).span, outsideWindow };
          }
          const reach = (history.bucket_ms * 3) / 4;
          const pt = (id: string) => (cursor.pinned && locked ? locked.points[id] ?? null : nearest(p(id), cursor.t, reach));
          const cpuPt = pt(HOST.cpu);
          const l1Pt = pt(HOST.load1);
          const l5Pt = pt(HOST.load5);
          const l15Pt = pt(HOST.load15);
          const memPt = pt(HOST.memoryUsed);
          const swapPt = pt(HOST.swapUsed);
          const rxPt = pt(HOST.rx);
          const txPt = pt(HOST.tx);
          const rdPt = pt(HOST.read);
          const wrPt = pt(HOST.write);
          const diskPt = pt(HOST.diskFree);
          const agPt = pt(HOST.agents);
          const workingPt = pt(scopeIds(scope).working);
          const waitingPt = pt(scopeIds(scope).waiting);
          const source = cursor.source;
          const primaryAnchor = (() => {
            switch (source) {
              case "cpu":
                return cpuPt;
              case "load":
                return l5Pt ?? l1Pt ?? l15Pt;
              case "memory":
                return memPt;
              case "swap":
                return swapPt;
              case "network":
                return rxPt ?? txPt;
              case "io":
                return rdPt ?? wrPt;
              case "disk":
                return diskPt;
              case "agents":
                return agPt;
              case "conol":
                return workingPt ?? waitingPt;
              default:
                return null;
            }
          })();
          // Session counts have real gaps: never describe one with another reading's samples.
          const anchor = source === "conol" ? primaryAnchor : primaryAnchor ?? cpuPt ?? l1Pt ?? memPt ?? rxPt ?? rdPt ?? diskPt ?? agPt;
          if (!anchor) return { empty: true as const, timeLabel: formatBucketSpan(cursor.t, bucketMs).span, outsideWindow };
          const partialRef = cursor.pinned && locked ? locked.partialThrough : partialCutoff;
          const interval = formatBucketSpan(anchor.t, bucketMs, partialRef);
          const countFmt = (v: number) => (Number.isInteger(v) ? String(v) : `avg ${v.toFixed(1)}`);
          const spreadStr = (point: Point | null, f: (v: number) => string) =>
            point && point.n > 1 && point.max > point.min ? `${f(point.min)}–${f(point.max)}` : null;
          const readingsWord = (countVal: number) => `${countVal} ${countVal === 1 ? "reading" : "readings"}`;
          const sampleSummary = (() => {
            if (source === "network" && rxPt && txPt && rxPt.n !== txPt.n) {
              return `↓ ${rxPt.n} · ↑ ${txPt.n} readings`;
            }
            if (source === "io" && rdPt && wrPt && rdPt.n !== wrPt.n) {
              return `R ${rdPt.n} · W ${wrPt.n} readings`;
            }
            return `Average of ${readingsWord(anchor.n)}`;
          })();
          const shortSample = (() => {
            if (source === "network" && rxPt && txPt && rxPt.n !== txPt.n) {
              return `↓ ${rxPt.n} · ↑ ${txPt.n} readings`;
            }
            if (source === "io" && rdPt && wrPt && rdPt.n !== wrPt.n) {
              return `R ${rdPt.n} · W ${wrPt.n} readings`;
            }
            return readingsWord(anchor.n);
          })();
          const primaryItems: { label: string; value: string; range: string | null }[] = (() => {
            switch (source) {
              case "load":
                return [
                  { label: "Load 1m", value: l1Pt ? load(l1Pt.v) : "–", range: spreadStr(l1Pt, load) },
                  { label: "5m", value: l5Pt ? load(l5Pt.v) : "–", range: spreadStr(l5Pt, load) },
                  { label: "15m", value: l15Pt ? load(l15Pt.v) : "–", range: spreadStr(l15Pt, load) },
                ];
              case "memory":
                return [
                  { label: "RAM", value: memPt ? gib(memPt.v) : "–", range: spreadStr(memPt, gib) },
                  ...(swapPt ? [{ label: "Swap", value: gib(swapPt.v), range: spreadStr(swapPt, gib) }] : []),
                ];
              case "swap":
                return [
                  { label: "Swap", value: swapPt ? gib(swapPt.v) : "–", range: spreadStr(swapPt, gib) },
                  ...(memPt ? [{ label: "RAM", value: gib(memPt.v), range: spreadStr(memPt, gib) }] : []),
                ];
              case "network":
                return [
                  { label: "Receive", value: rxPt ? rate(rxPt.v) : "–", range: spreadStr(rxPt, rate) },
                  { label: "Send", value: txPt ? rate(txPt.v) : "–", range: spreadStr(txPt, rate) },
                ];
              case "io":
                return [
                  { label: "Disk read", value: rdPt ? rate(rdPt.v) : "–", range: spreadStr(rdPt, rate) },
                  { label: "Disk write", value: wrPt ? rate(wrPt.v) : "–", range: spreadStr(wrPt, rate) },
                ];
              case "disk":
                return [{ label: "Disk / available", value: diskPt ? bytes(diskPt.v) : "–", range: spreadStr(diskPt, (v) => bytes(v)) }];
              case "agents":
                return [{ label: agentLabel, value: agPt ? countFmt(agPt.v) : "–", range: spreadStr(agPt, count) }];
              case "conol": {
                const prefix = scope === "all" ? "" : `${scopes.find((s) => s.scope === scope)?.label} `;
                return [
                  { label: `${prefix}Working`, value: workingPt ? sessions(workingPt.v) : "–", range: spreadStr(workingPt, sessions) },
                  { label: "Waiting", value: waitingPt ? sessions(waitingPt.v) : "–", range: spreadStr(waitingPt, sessions) },
                ];
              }
              default:
                return [
                  { label: "CPU", value: cpuPt ? pct1(cpuPt.v) : "–", range: spreadStr(cpuPt, pct) },
                  ...(l5Pt ? [{ label: "Load 5m", value: load(l5Pt.v), range: null }] : []),
                ];
            }
          })();
          return {
            empty: false as const,
            source,
            spanLabel: interval.span,
            partialLabel: interval.partial,
            outsideWindow,
            samples: anchor.n,
            sampleSummary,
            shortSample,
            primaryItems,
            cpuPt,
            l1Pt,
            l5Pt,
            l15Pt,
            memPt,
            swapPt,
            rxPt,
            txPt,
            rdPt,
            wrPt,
            diskPt,
            agPt,
            allWorkingPt: pt(CONOL.working),
            allWaitingPt: pt(CONOL.waiting),
            countFmt,
            spreadStr,
          };
        })()
      : null;

  const inspect = inspectData
    ? inspectData.empty
      ? (
          <span className="inspect figures">
            <span className="inspect-time">
              No readings for {inspectData.timeLabel}
              {inspectData.outsideWindow && <span className="inspect-partial"> · Outside current window</span>}
            </span>
          </span>
        )
      : (
          <span className="inspect figures">
            <span className="inspect-time">
              Avg {inspectData.spanLabel}
              {inspectData.partialLabel && <span className="inspect-partial"> · {inspectData.partialLabel}</span>}
              {inspectData.outsideWindow && <span className="inspect-partial"> · Outside current window</span>}
            </span>
            {inspectData.primaryItems.map((item) => (
              <span key={item.label} className="inspect-item">
                {item.label} <b>{item.value}</b>
                {item.range && <span className="quiet"> ({item.range})</span>}
              </span>
            ))}
            <span className="quiet inspect-samples">{inspectData.shortSample}</span>
          </span>
        )
    : undefined;

  const inspectMore =
    inspectData && !inspectData.empty ? (
      <dl className="inspect-cells figures">
        {hasCpuChart && (
          <div>
            <dt>CPU</dt>
            <dd>
              {inspectData.cpuPt ? pct1(inspectData.cpuPt.v) : "–"}
              {inspectData.spreadStr(inspectData.cpuPt, pct) && (
                <span className="quiet small"> ({inspectData.spreadStr(inspectData.cpuPt, pct)})</span>
              )}
            </dd>
          </div>
        )}
        {hasLoadChart && (
          <div>
            <dt>Load 1m / 5m / 15m</dt>
            <dd>
              {inspectData.l1Pt ? load(inspectData.l1Pt.v) : "–"} / {inspectData.l5Pt ? load(inspectData.l5Pt.v) : "–"} /{" "}
              {inspectData.l15Pt ? load(inspectData.l15Pt.v) : "–"}
            </dd>
          </div>
        )}
        {(caps.has(HOST.memoryUsed) || caps.has(HOST.swapUsed)) && (
          <div>
            <dt>RAM / Swap</dt>
            <dd>
              {inspectData.memPt ? gib(inspectData.memPt.v) : "–"} · {inspectData.swapPt ? gib(inspectData.swapPt.v) : "–"}
            </dd>
          </div>
        )}
        {(caps.has(HOST.rx) || caps.has(HOST.tx)) && (
          <div>
            <dt>Network ↓ / ↑</dt>
            <dd>
              {inspectData.rxPt ? rate(inspectData.rxPt.v) : "–"} / {inspectData.txPt ? rate(inspectData.txPt.v) : "–"}
              {(inspectData.spreadStr(inspectData.rxPt, rate) || inspectData.spreadStr(inspectData.txPt, rate)) && (
                <span className="quiet small">
                  {" "}
                  ({inspectData.spreadStr(inspectData.rxPt, rate) ?? "–"} · {inspectData.spreadStr(inspectData.txPt, rate) ?? "–"})
                </span>
              )}
            </dd>
          </div>
        )}
        {diskRates && (
          <div>
            <dt>Disk R / W</dt>
            <dd>
              {inspectData.rdPt ? rate(inspectData.rdPt.v) : "–"} / {inspectData.wrPt ? rate(inspectData.wrPt.v) : "–"}
            </dd>
          </div>
        )}
        {caps.has(HOST.diskFree) && (
          <div>
            <dt>Disk / available</dt>
            <dd>
              {inspectData.diskPt ? bytes(inspectData.diskPt.v) : "–"}
              {inspectData.spreadStr(inspectData.diskPt, (v) => bytes(v)) && (
                <span className="quiet small"> ({inspectData.spreadStr(inspectData.diskPt, (v) => bytes(v))})</span>
              )}
            </dd>
          </div>
        )}
        {scopes.length > 1 && (
          <div>
            <dt>Sessions working / waiting</dt>
            <dd>
              {inspectData.allWorkingPt ? sessions(inspectData.allWorkingPt.v) : "–"} /{" "}
              {inspectData.allWaitingPt ? sessions(inspectData.allWaitingPt.v) : "–"}
            </dd>
          </div>
        )}
        {(agents || kinds.length > 0) && (
          <div>
            <dt>{agentLabel}</dt>
            <dd>{inspectData.agPt ? inspectData.countFmt(inspectData.agPt.v) : "–"}</dd>
          </div>
        )}
      </dl>
    ) : undefined;

  const inspectPanel = inspectData
    ? inspectData.empty
      ? (
          <span className="figures">
            No readings for {inspectData.timeLabel}.
            {inspectData.outsideWindow && " Outside current window."}
          </span>
        )
      : (
          <div className="inspect-grid figures">
            <div className="inspect-grid-head">
              <span className="inspect-time">
                Avg {inspectData.spanLabel}
                {inspectData.partialLabel && <span className="inspect-partial"> · {inspectData.partialLabel}</span>}
                {inspectData.outsideWindow && <span className="inspect-partial"> · Outside current window</span>}
              </span>
              <span className="quiet small">{inspectData.sampleSummary}</span>
            </div>
            <dl className="inspect-primary">
              {inspectData.primaryItems.map((item) => (
                <div key={item.label}>
                  <dt>{item.label}</dt>
                  <dd>
                    {item.value}
                    {item.range && <span className="quiet small"> ({item.range})</span>}
                  </dd>
                </div>
              ))}
            </dl>
          </div>
        )
    : undefined;

  return (
    <div
      className={`host${live ? "" : " stale"}${historyFailed && history ? " paused-history" : ""}${inspectPanel ? " has-inspect-dock" : ""}`}
    >
      {hasHistorySeries && (
        <Toolbar
          range={range}
          onRange={onRange}
          history={history}
          primary={primarySeries.points}
          primaryLabel={primarySeries.label}
          failed={historyFailed}
          loadedAt={historyAt}
          inspect={inspect}
          inspectMore={inspectMore}
          inspectPanel={inspectPanel}
          pinned={!!cursor?.pinned}
          pinnedAt={cursor?.pinnedAt}
          inspectSource={cursor?.source}
          onLive={() => handleCursor(null)}
        />
      )}
      {live && <Verdict list={list} />}
      {(() => {
        const str = (id: string) => {
          const v = caps.get(id)?.value;
          return typeof v === "string" && v.length > 0 ? v : null;
        };
        const version = str(HOST.agentVersion);
        const mode = str(HOST.agentUpdateMode);
        const state = str(HOST.agentUpdate);
        const subject = str(HOST.agentUpdateVersion);
        const code = str(HOST.agentUpdateCode);
        const summary = describeAgentUpdate({ version, mode, state, subject, code });
        if (!version && !state && !caps.has(HOST.agentVersion)) return null;
        return (
          <p className={`host-agent-line ${summary.isWarning ? "alert-text" : "quiet"}`}>
            <span>
              Agent {version ? <code>{version}</code> : "version unknown"}
              {mode ? ` · ${MODE_LABELS[mode] ?? mode}` : ""}
            </span>
            <span>·</span>
            <span>
              {summary.headline}
              {summary.detail ? ` (${summary.detail})` : ""}
            </span>
          </p>
        );
      })()}
      <div className="summary-row">
        {caps.has(HOST.cpu) && (
          <Tile
            id="cpu"
            title="CPU"
            borderLevel={worse(status("cpu"), status("load"))}
            value={cpu === null ? "–" : pct(cpu)}
            unit="now"
            lines={[
              l1 !== null ? `Load 1/5/15m: ${load(l1)} · ${l5 === null ? "–" : load(l5)} · ${l15 === null ? "–" : load(l15)}` : "",
              ratio !== null ? (
                <>
                  5m load {ratio.toFixed(1)}× of {n} cores <Mark level={status("load")} />
                </>
              ) : direction ? (
                `Load ${direction}`
              ) : (
                ""
              ),
              cpuNote ??
                (live && health.cpu.status === "ready" && health.cpu.mean !== null ? (
                  <>
                    5m avg {pct(health.cpu.mean)} <Mark level={status("cpu")} />
                  </>
                ) : (
                  ""
                )),
            ].filter(Boolean)}
            trend={tileWin && <MiniTrend points={tilePoints(HOST.cpu)} window={tileWin} max={100} tone="s1" caption="1 h" />}
            onOpen={() => scroll("chart-cpu")}
          />
        )}
        {caps.has(HOST.memory) && (
          <Tile
            id="memory"
            title="RAM"
            borderLevel={worse(status("memory"), status("swap"))}
            headLevel={status("memory")}
            valueLevel={status("memory")}
            value={memory === null ? "–" : pct(memory)}
            lines={[
              memUsed !== null && memTotal ? `${gib(memUsed)} of ${gib(memTotal)}` : "",
              swapUsed !== null && swapTotal ? (
                <>
                  Swap {pct(swap!)} ({gib(swapUsed)}) <Mark level={status("swap")} />
                </>
              ) : (
                ""
              ),
            ].filter(Boolean)}
            trend={tileWin && <MiniTrend points={tilePoints(HOST.memory)} window={tileWin} max={100} tone="s3" caption="1 h" />}
            onOpen={() => scroll("chart-memory")}
          />
        )}
        {volumes.map(({ key, label, used, total, free, percentUsed }) => (
          <Tile
            key={key}
            id={key}
            title={label}
            borderLevel={status(key)}
            headLevel={status(key)}
            valueLevel={status(key)}
            value={pct(percentUsed)}
            unit="used"
            lines={[`${bytes(used)} / ${bytes(total)}`, `${bytes(free)} available`]}
            trend={
              <span className={`capacity-bar capacity-mini level-${status(key) ?? "ok"}`} aria-hidden="true">
                <span style={{ width: `${percentUsed}%` }} />
              </span>
            }
            onOpen={() => scroll("chart-disk")}
          />
        ))}
        {(rx !== null || tx !== null) && (
          <Tile
            id="io"
            title="Network & disk I/O"
            value={
              <span className="summary-pair">
                <span>↓ {rx === null ? "–" : rate(rx)}</span>
                <span>↑ {tx === null ? "–" : rate(tx)}</span>
              </span>
            }
            lines={[
              diskRates
                ? rd === null && wr === null
                  ? "Disk counters unavailable"
                  : `Disk read ${rd === null ? "–" : rate(rd)}`
                : "",
              diskRates && !(rd === null && wr === null) ? `Disk write ${wr === null ? "–" : rate(wr)}` : "",
            ].filter(Boolean)}
            onOpen={() => scroll("chart-network")}
          />
        )}
        {conol && (
          <Tile
            id="conol"
            title="Coding agents"
            value={
              <span className="summary-sessions">
                <Lead lines={conol.lead} />
              </span>
            }
            lines={[conol.notes.join(" · "), conol.agents].filter(Boolean)}
            trend={
              tileWin && (
                <MiniTrend
                  points={tilePoints(CONOL.working)}
                  window={tileWin}
                  max={Math.max(2, peak(tilePoints(CONOL.working)))}
                  tone="other"
                  form="step"
                  caption="1 h"
                />
              )
            }
            onOpen={() => scroll("chart-conol")}
          />
        )}
        {agents && !conol && (
          <Tile
            id="agents"
            title={agentLabel}
            value={typeof agents.value === "number" ? String(agents.value) : "–"}
            lines={[topKinds.join(" · ") + (more > 0 ? ` · +${more} more` : ""), "Processes, not sessions"].filter(Boolean)}
            trend={
              tileWin && (
                <MiniTrend
                  points={tilePoints(HOST.agents)}
                  window={tileWin}
                  max={Math.max(2, peak(tilePoints(HOST.agents)))}
                  tone="s2"
                  form="step"
                  caption="1 h"
                />
              )
            }
            onOpen={() => scroll("chart-agents")}
          />
        )}
      </div>
      {charts.length > 0 && <div className="chart-grid">{charts}</div>}
      {!history && hasHistorySeries && (
        <p className="quiet">{historyFailed ? "The history could not be loaded. Trying again." : "Loading history…"}</p>
      )}
      <p className="quiet small thresholds">
        Thresholds: disk {THRESHOLDS.disk.warn}% / {THRESHOLDS.disk.crit}% used · RAM {THRESHOLDS.memory.warn}% /{" "}
        {THRESHOLDS.memory.crit}% · swap {THRESHOLDS.swap.warn}% / {THRESHOLDS.swap.crit}% in use · CPU {THRESHOLDS.cpu.warn}% /{" "}
        {THRESHOLDS.cpu.crit}% over 5 min · 5m load {THRESHOLDS.load.warn}× / {THRESHOLDS.load.crit}× cores (high / critical).
      </p>
    </div>
  );
}

/** Every reading, with its id and age, for when the summary is not enough. */
export function AllReadings({ device, now, live }: { device: Device; now: number; live: boolean }) {
  const caps = hostCapabilities(device);
  const configured = live ? environments(caps) : [];
  const volumeNames = new Map<string, string>();
  for (const { key, label } of hostVolumes(caps)) {
    if (key === "disk") continue;
    for (const suffix of ["mount", "free", "used", "total"]) {
      volumeNames.set(`x.host.${key}-${suffix}`, `${label} · ${suffix}`);
    }
  }
  const conol = configured.length > 0;
  const raw = device.endpoints.flatMap((e) =>
    e.capabilities
      .filter((c) => conol || !c.id.startsWith("x.conol."))
      .filter((c) => !VOLUME_METRIC.test(c.id) || (volumeNames.has(c.id) && c.value !== null))
      .map((c) => ({ e, c })),
  );
  // undefined: not an environment reading; null: a slot nothing is bound to.
  const envOf = (id: string) => {
    const slot = /^x\.conol\.env(\d)-/.exec(id)?.[1];
    return slot === undefined ? undefined : configured.find((env) => env.slot === Number(slot)) ?? null;
  };
  const all = raw.filter(({ c }) => envOf(c.id) !== null);
  const name = (c: Capability) => {
    const volume = volumeNames.get(c.id);
    if (volume) return volume;
    const env = envOf(c.id);
    return env ? label(c).replace(/^Environment \d+/, env.role) : label(c);
  };
  const value = (c: Capability) => (c.id.endsWith("-by-agent") && c.value !== null ? byAgent(c.value) : display(c));
  return (
    <details className="panel readings">
      <summary>All readings ({all.length})</summary>
      <table>
        <tbody>
          {all.map(({ e, c }) => (
            <tr key={`${e.number}/${c.id}`}>
              <th scope="row">{name(c)}</th>
              <td className="figures">{value(c)}</td>
              <td className="quiet figures">{c.reported_at ? ago(c.reported_at, now) : "No reading"}</td>
              <td className="quiet small">
                <code>{c.id}</code>
              </td>
            </tr>
          ))}
        </tbody>
      </table>
      {conol && (
        <details className="readings-raw">
          <summary>Raw values ({raw.length}), including unused environment slots</summary>
          <table>
            <tbody>
              {raw.map(({ e, c }) => (
                <tr key={`${e.number}/${c.id}`}>
                  <td className="small">
                    <code>{c.id}</code>
                  </td>
                  <td className="figures small">{c.value === null ? "null" : String(c.value)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </details>
      )}
    </details>
  );
}
