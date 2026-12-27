// Standalone GPU monitoring section rendered from App.tsx after <HostView> (Penatia #13).

import { useEffect, useMemo, useState } from "react";
import type { Device, Point } from "./api";
import { zeroAxis } from "./chart";
import { bytes, byteTicks, percent } from "./format";
import {
  type Gpu,
  type GpuLoadSeriesKind,
  formatVramPair,
  gpuHistoryIds,
  gpuLoadSeriesKind,
  readGpus,
  rememberHostGpuLoadKinds,
} from "./gpu";
import { type HostHealth, type Level, hostCapabilities, signal } from "./host";
import { Mark, points, windowOf } from "./HostView";
import { type ChartSeries, type Cursor, TimeChart, type ValueAxis } from "./TimeChart";
import { type Range, historyStart } from "./Toolbar";
import { useTelemetryWindow } from "./useTelemetryWindow";

interface Props {
  device: Device;
  token: string;
  range: Range;
  now: number;
  live: boolean;
  health?: HostHealth;
  onAccessLoss?: (status: number) => void;
}

const PERCENT_AXIS: ValueAxis = {
  max: 100,
  ticks: [0, 25, 50, 75, 100],
  labels: ["0%", "25%", "50%", "75%", "100%"],
};

function byteAxis(max: number): ValueAxis {
  const axis = zeroAxis(Math.max(max, 1024 ** 2), { base: 1024 });
  return { max: axis.hi, ticks: axis.ticks, labels: byteTicks(axis.ticks, "B", true) };
}

function tempAxis(max: number): ValueAxis {
  const axis = zeroAxis(Math.max(max, 100));
  return { max: axis.hi, ticks: axis.ticks, labels: axis.ticks.map((t) => `${t}\u00a0°C`) };
}

function peak(...lists: Point[][]): number {
  return Math.max(0, ...lists.flatMap((l) => l.map((p) => p.max)));
}

function formatClock(clock: number | null, max: number | null): string {
  if (clock === null) return "—";
  if (clock === 0) {
    return max !== null ? `0\u00a0MHz · idle (max ${Math.round(max)}\u00a0MHz)` : "0\u00a0MHz · idle";
  }
  return max !== null ? `${Math.round(clock)} / ${Math.round(max)}\u00a0MHz` : `${Math.round(clock)}\u00a0MHz`;
}

function formatPower(power: number | null, limit: number | null): string {
  if (power === null) return "—";
  return limit !== null
    ? `${Math.round(power)}\u00a0W of ${Math.round(limit)}\u00a0W limit`
    : `${Math.round(power)}\u00a0W`;
}

export function GpuSection({ device, token, range, live, health, onAccessLoss }: Props) {
  const caps = hostCapabilities(device);
  const { scan, gpus } = useMemo(() => readGpus(caps), [caps]);
  const loadKinds = useMemo(() => rememberHostGpuLoadKinds(device.id, gpus), [device.id, gpus]);
  const historyIds = useMemo(() => gpuHistoryIds(gpus, loadKinds), [gpus, loadKinds]);
  const idSet = useMemo(() => new Set(historyIds), [historyIds]);
  const membershipKey = device.endpoints
    .flatMap((e) => e.capabilities.filter((c) => idSet.has(c.id)).map((c) => `${e.number}:${c.id}`))
    .join(",");

  const telemetry = useTelemetryWindow({
    token,
    deviceId: device.id,
    stream: "gpu",
    rangeKey: range.key,
    membershipKey,
    capabilities: historyIds,
    buckets: range.buckets,
    bucketMs: range.ms / range.buckets,
    everyMs: 10_000,
    enabled: scan !== null && historyIds.length > 0,
    allowThreeBucketTail: range.key === "15m",
    hideOnFailure: false,
    onAccessLoss,
  });

  const [cursor, setCursor] = useState<Cursor | null>(null);
  useEffect(() => {
    setCursor(null);
  }, [device.id, range.key]);

  if (scan === null) return null;

  const history = telemetry.data;
  const w = history && windowOf(history);
  const hStart = historyStart(history);
  const fetchedAt = telemetry.dispatchAt ?? telemetry.loadedAt;

  return (
    <section
      className={`gpu-section${live ? "" : " stale"}${telemetry.failed ? " paused-history" : ""}`}
      aria-labelledby="gpu-heading"
    >
      <header className="gpu-section-head">
        <h2 id="gpu-heading">Graphics</h2>
        <a
          className="gpu-help quiet small"
          href="https://github.com/conol-tony/penatia/blob/main/docs/gpu-monitoring.md"
          target="_blank"
          rel="noreferrer"
        >
          About GPU readings
        </a>
      </header>

      {scan.n === 0 && scan.more === 0 ? (
        <p className="quiet gpu-empty">No GPU detected.</p>
      ) : gpus.length === 0 && scan.n > 0 ? (
        <p className="quiet gpu-empty">GPU readings incomplete.</p>
      ) : gpus.length > 0 ? (
        <div className="gpu-cards">
          {gpus.map((gpu) => {
            const evaluatedLevel = live
              ? signal(health?.signals ?? [], `gpu-${gpu.id}-temperature`)?.level
              : undefined;
            const tempLevel: Level | undefined =
              evaluatedLevel && evaluatedLevel !== "ok" ? evaluatedLevel : undefined;
            return (
              <GpuCard
                key={gpu.id}
                gpu={gpu}
                loadSeriesKind={gpuLoadSeriesKind(gpu, loadKinds[gpu.id])}
                live={live}
                tempLevel={tempLevel}
                range={range}
                window={w}
                history={history}
                historyStart={hStart}
                fetchedAt={fetchedAt}
                cursor={cursor}
                onCursor={setCursor}
              />
            );
          })}
        </div>
      ) : null}

      {scan.more > 0 && (
        <p className="quiet small gpu-more">
          {scan.more} more {scan.more === 1 ? "GPU" : "GPUs"} not shown.
        </p>
      )}
    </section>
  );
}

function GpuCard(props: {
  gpu: Gpu;
  loadSeriesKind: GpuLoadSeriesKind;
  live: boolean;
  tempLevel: Level | undefined;
  range: Range;
  window: ReturnType<typeof windowOf> | undefined;
  history: ReturnType<typeof useTelemetryWindow>["data"];
  historyStart: number | null;
  fetchedAt: number | undefined;
  cursor: Cursor | null;
  onCursor: (c: Cursor | null) => void;
}) {
  const {
    gpu,
    loadSeriesKind,
    live,
    tempLevel,
    range,
    window: w,
    history,
    historyStart: hStart,
    fetchedAt,
    cursor,
    onCursor,
  } = props;
  const kindChip = gpu.kind === "integrated" ? "Integrated" : gpu.kind === "discrete" ? "Discrete" : null;

  const loadCapId =
    loadSeriesKind === "awake"
      ? `x.host.gpu-${gpu.id}-awake`
      : `x.host.gpu-${gpu.id}-utilization`;
  const memCapId =
    gpu.mem === "dedicated"
      ? `x.host.gpu-${gpu.id}-vram-used`
      : gpu.vendor === "apple"
        ? `x.host.gpu-${gpu.id}-shared-used`
        : null;
  const tempCapId =
    gpu.vendor !== "intel" && gpu.vendor !== "apple"
      ? `x.host.gpu-${gpu.id}-temperature`
      : null;

  const loadPts = loadCapId ? points(history, loadCapId) : [];
  const memPts = memCapId ? points(history, memCapId) : [];
  const tempPts = tempCapId ? points(history, tempCapId) : [];

  const loadSeries: ChartSeries[] = loadCapId
    ? [
        {
          key: loadCapId,
          label: loadSeriesKind === "awake" ? "Powered up" : "Utilization",
          points: loadPts,
          tone: "s1",
          form: "area",
          band: true,
          format: (v) => percent(v, 1),
          now:
            loadSeriesKind === "awake"
              ? gpu.awake !== null
                ? percent(gpu.awake, 1)
                : undefined
              : gpu.utilization !== null
                ? percent(gpu.utilization, 1)
                : undefined,
        },
      ]
    : [];

  const memSeries: ChartSeries[] = memCapId
    ? [
        {
          key: memCapId,
          label: memCapId.endsWith("-vram-used") ? "VRAM used" : "Shared memory",
          points: memPts,
          tone: "s3",
          form: "area",
          format: (v) => bytes(v, "B", true),
          now:
            gpu.vramUsed !== null
              ? bytes(gpu.vramUsed, "B", true)
              : gpu.sharedUsed !== null
                ? bytes(gpu.sharedUsed, "B", true)
                : undefined,
        },
      ]
    : [];

  const tempSeries: ChartSeries[] = tempCapId
    ? [
        {
          key: tempCapId,
          label: "Temperature",
          points: tempPts,
          tone: "temperature",
          form: "line",
          band: true,
          format: (v) => `${v.toFixed(1)}\u00a0°C`,
          now: gpu.temperature !== null ? `${gpu.temperature.toFixed(1)}\u00a0°C` : undefined,
        },
      ]
    : [];

  return (
    <article className="panel gpu-card" data-gpu-id={gpu.id}>
      <header className="gpu-card-head">
        <div className="gpu-title-wrap">
          <h3 className="gpu-model">{gpu.label}</h3>
          <div className="gpu-chips">
            {kindChip && <span className="gpu-chip">{kindChip}</span>}
            {gpu.state === "asleep" && <span className="gpu-chip gpu-chip-asleep">Asleep</span>}
          </div>
        </div>
        {gpu.driver && <p className="quiet small gpu-driver">{gpu.driver}</p>}
      </header>

      {gpu.state === "asleep" ? (
        <p className="quiet gpu-state-note">Runtime suspended · metrics paused to keep the GPU asleep.</p>
      ) : gpu.state === "unavailable" ? (
        <p className="quiet gpu-state-note">Readings unavailable</p>
      ) : (
        <>
          <div className="gpu-meters">
            {gpu.loadKind === "utilization" && gpu.utilization !== null ? (
              <div className="gpu-meter-block">
                <div className="gpu-meter-head">
                  <span>Utilization</span>
                  <span className="figures gpu-meter-val">{percent(gpu.utilization)}</span>
                </div>
                <div
                  className="gpu-bar"
                  role="meter"
                  aria-valuenow={Math.round(gpu.utilization)}
                  aria-valuemin={0}
                  aria-valuemax={100}
                  aria-label={`${gpu.label} utilization is ${percent(gpu.utilization)}`}
                >
                  <span style={{ width: `${Math.min(100, Math.max(0, gpu.utilization))}%` }} />
                </div>
              </div>
            ) : gpu.loadKind === "awake" && gpu.awake !== null ? (
              <div className="gpu-meter-block">
                <div className="gpu-meter-head">
                  <span>Powered up</span>
                  <span className="figures gpu-meter-val">{percent(gpu.awake)}</span>
                </div>
                <div
                  className="gpu-bar"
                  role="meter"
                  aria-valuenow={Math.round(gpu.awake)}
                  aria-valuemin={0}
                  aria-valuemax={100}
                  aria-label={`${gpu.label} powered up ${percent(gpu.awake)} of the interval`}
                >
                  <span style={{ width: `${Math.min(100, Math.max(0, gpu.awake))}%` }} />
                </div>
                <p className="quiet small gpu-note">
                  Share of time the GPU was out of standby. This driver does not expose utilization to unprivileged users.
                </p>
              </div>
            ) : (
              <p className="quiet small gpu-note">
                Utilization unavailable · Driver did not report this reading
              </p>
            )}

            {gpu.mem === "dedicated" &&
            gpu.vramUsed !== null &&
            gpu.vramTotal !== null &&
            gpu.vramPercent !== null ? (
              <div className="gpu-meter-block">
                <div className="gpu-meter-head">
                  <span>VRAM</span>
                  <span className="figures gpu-meter-val">
                    {formatVramPair(gpu.vramUsed, gpu.vramTotal)} ({percent(gpu.vramPercent)})
                  </span>
                </div>
                <div
                  className="gpu-bar gpu-bar-mem"
                  role="meter"
                  aria-valuenow={Math.round(gpu.vramPercent)}
                  aria-valuemin={0}
                  aria-valuemax={100}
                  aria-label={`${gpu.label} VRAM is ${formatVramPair(gpu.vramUsed, gpu.vramTotal)}, ${percent(gpu.vramPercent)} used`}
                >
                  <span style={{ width: `${Math.min(100, Math.max(0, gpu.vramPercent))}%` }} />
                </div>
              </div>
            ) : gpu.sharedUsed !== null ? (
              <div className="gpu-meter-block">
                <div className="gpu-meter-head">
                  <span>Memory</span>
                  <span className="figures gpu-meter-val">
                    {bytes(gpu.sharedUsed, "B", true)} in use · shared system memory
                  </span>
                </div>
              </div>
            ) : null}
          </div>

          <dl className="gpu-metrics figures">
            <div>
              <dt>
                Temperature <Mark level={tempLevel} />
              </dt>
              <dd className={tempLevel ? `level-${tempLevel}` : undefined}>
                {gpu.temperature !== null ? `${gpu.temperature.toFixed(1)}\u00a0°C` : "—"}
              </dd>
            </div>
            <div>
              <dt>Power</dt>
              <dd>{formatPower(gpu.power, gpu.powerLimit)}</dd>
            </div>
            <div>
              <dt>Clock</dt>
              <dd>{formatClock(gpu.clock, gpu.clockMax)}</dd>
            </div>
          </dl>
        </>
      )}

      {w &&
        (gpu.state === "ok" ||
          gpu.state === "partial" ||
          loadPts.length > 0 ||
          memPts.length > 0 ||
          tempPts.length > 0) &&
        (loadSeries.length > 0 || memSeries.length > 0 || tempSeries.length > 0) && (
          <div className="gpu-charts">
            {loadSeries.length > 0 && (
              <TimeChart
                id={`gpu-${gpu.id}-load`}
                name={`${gpu.label} ${loadSeries[0]!.label.toLowerCase()}, ${range.name}`}
                window={w}
                series={loadSeries}
                axis={PERCENT_AXIS}
                height={140}
                cursor={cursor}
                onCursor={onCursor}
                historyStart={hStart}
                live={live}
                fetchedAt={fetchedAt}
              />
            )}
            {memSeries.length > 0 && (
              <TimeChart
                id={`gpu-${gpu.id}-mem`}
                name={`${gpu.label} memory, ${range.name}`}
                window={w}
                series={memSeries}
                axis={byteAxis(Math.max(peak(memPts), gpu.vramTotal ?? 0, gpu.sharedUsed ?? 0))}
                height={140}
                cursor={cursor}
                onCursor={onCursor}
                historyStart={hStart}
                live={live}
                fetchedAt={fetchedAt}
              />
            )}
            {tempSeries.length > 0 && (
              <TimeChart
                id={`gpu-${gpu.id}-temp`}
                name={`${gpu.label} temperature, ${range.name}`}
                window={w}
                series={tempSeries}
                axis={tempAxis(peak(tempPts))}
                rules={[{ value: 90, label: "90 °C warn" }]}
                height={140}
                cursor={cursor}
                onCursor={onCursor}
                historyStart={hStart}
                live={live}
                fetchedAt={fetchedAt}
              />
            )}
          </div>
        )}
    </article>
  );
}
