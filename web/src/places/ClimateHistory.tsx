import { useMemo, useState } from "react";
import type { Device } from "../api";
import {
  CLIMATE_METRIC_SPECS,
  type ClimateMetricKey,
  type PlaceHours,
  displayUnitOf,
  formatMetricNumber,
} from "./metrics";
import {
  climateSensorState,
  describeBucketSpan,
  emptyBucketLabel,
  formatBucketAverageLabel,
  formatBucketMaximumLabel,
  groupByComparableUnit,
  type PlaceBucketDevice,
  type PlaceTelemetryBucketsResponse,
} from "./placeModel";
import { deviceHash, type PlaceViewQuery } from "./routes";
import {
  buildVisitNotes,
  formatClock,
  PlaceIcon,
  SegmentedControl,
  StatusBadge,
  Swatch,
} from "./ui";

interface PlottedClimateSeries {
  deviceId: number;
  endpoint: number;
  label: string;
  current: boolean;
  unit: string;
  comparable: boolean;
  color: string;
  dev: PlaceBucketDevice;
  byBucket: Map<number, { avg: number; min: number; max: number; n: number; peakAt: number }>;
}

export function ClimateHistory({
  devices,
  currentDevices,
  bucketsResponse,
  knownSince,
  now,
  view,
  onChangeClimate,
  onChangeHours,
  onInspectAt,
}: {
  devices: readonly Device[];
  currentDevices: readonly Device[];
  bucketsResponse: PlaceTelemetryBucketsResponse | null;
  knownSince: number | null;
  now: number;
  view: PlaceViewQuery;
  onChangeClimate: (c: ClimateMetricKey) => void;
  onChangeHours: (h: PlaceHours) => void;
  onInspectAt: (at: number, metric: "Temperature" | "Humidity") => void;
}) {
  const spec = CLIMATE_METRIC_SPECS[view.climate];
  const deviceById = useMemo(() => new Map(devices.map((d) => [d.id, d])), [devices]);
  const currentIds = useMemo(() => new Set(currentDevices.map((d) => d.id)), [currentDevices]);

  const currentClimateDevices = useMemo(
    () => currentDevices.filter((d) => climateSensorState(d, now).hasClimate),
    [currentDevices, now],
  );

  const rawSeries = useMemo(() => {
    if (!bucketsResponse) return [];
    const out: Omit<PlottedClimateSeries, "comparable">[] = [];
    for (const dev of bucketsResponse.devices) {
      const info = deviceById.get(dev.device);
      const devName = info?.name ?? `Device #${dev.device}`;
      const matching = dev.series.filter((s) => s.capability === spec.capability);
      const multiEp = matching.length > 1;
      for (const s of matching) {
        const epLabel = info?.endpoints.find((e) => e.number === s.endpoint)?.label;
        const label = multiEp ? `${devName} · ${epLabel ?? `EP ${s.endpoint}`}` : devName;
        const byBucket = new Map<number, { avg: number; min: number; max: number; n: number; peakAt: number }>();
        for (let i = 0; i < s.points.length; i++) {
          const [idx, avg, min, max, n] = s.points[i]!;
          const peakAt = s.peak_at[i] ?? bucketsResponse.from + Math.round((idx + 0.5) * bucketsResponse.bucket_ms);
          byBucket.set(idx, { avg, min, max, n, peakAt });
        }
        out.push({
          deviceId: dev.device,
          endpoint: s.endpoint,
          label,
          current: dev.current,
          unit: displayUnitOf(s.kind, s.unit, spec.defaultUnit),
          color: spec.color ?? "var(--temperature)",
          dev,
          byBucket,
        });
      }
    }
    return out;
  }, [bucketsResponse, deviceById, spec]);

  const unitGroup = useMemo(() => groupByComparableUnit(rawSeries), [rawSeries]);
  const allSeries = useMemo<PlottedClimateSeries[]>(
    () =>
      rawSeries.map((s) => ({
        ...s,
        comparable: unitGroup.groups.size <= 1 || s.unit === unitGroup.primaryUnit,
      })),
    [rawSeries, unitGroup],
  );

  // Include devices that have visits in the place even if they have 0 samples in this window (e.g. stale 1h).
  const emptyClimateDevices = useMemo(() => {
    if (!bucketsResponse) return [];
    const listed = new Set(allSeries.map((s) => s.deviceId));
    return bucketsResponse.devices.filter((d) => {
      if (listed.has(d.device)) return false;
      const info = deviceById.get(d.device);
      return info ? climateSensorState(info, now).hasClimate : false;
    });
  }, [bucketsResponse, allSeries, deviceById, now]);

  const primaryUnit = unitGroup.primaryUnit ?? spec.defaultUnit;
  const comparableSeries = allSeries.filter((s) => s.comparable);
  const bucketCount = bucketsResponse
    ? Math.round((bucketsResponse.to - bucketsResponse.from) / bucketsResponse.bucket_ms)
    : view.hours === 1
      ? 12
      : 24;
  const bucketMs = bucketsResponse?.bucket_ms ?? (view.hours === 1 ? 300_000 : 3_600_000);
  const windowFrom = bucketsResponse?.from ?? now - view.hours * 3_600_000;

  const [activeBucket, setActiveBucket] = useState<number | null>(null);

  const visitsMap = useMemo(() => {
    const map = new Map<number, PlaceBucketDevice["visits"]>();
    if (bucketsResponse) {
      for (const d of bucketsResponse.devices) map.set(d.device, d.visits);
    }
    return map;
  }, [bucketsResponse]);

  const relevantIds = useMemo(
    () => [...new Set([...allSeries.map((s) => s.deviceId), ...emptyClimateDevices.map((d) => d.device)])],
    [allSeries, emptyClimateDevices],
  );

  const visitNotes = useMemo(
    () =>
      buildVisitNotes(
        relevantIds,
        currentIds,
        (id) => deviceById.get(id)?.name ?? `Device #${id}`,
        visitsMap,
        windowFrom,
        knownSince,
      ),
    [relevantIds, currentIds, deviceById, visitsMap, windowFrom, knownSince],
  );

  // Separate Y-axis scale for Temperature (°C) vs Humidity (%)
  const [yMin, yMax] = useMemo(() => {
    const vals: number[] = [];
    for (const s of comparableSeries) {
      for (const pt of s.byBucket.values()) {
        vals.push(pt.avg, pt.min, pt.max);
      }
    }
    if (vals.length === 0) {
      return view.climate === "humidity" ? [48, 64] : [23, 26];
    }
    const lo = Math.min(...vals);
    const hi = Math.max(...vals);
    if (view.climate === "humidity") {
      const floor = Math.max(0, Math.floor((lo - 2) / 4) * 4);
      const ceil = Math.min(100, Math.ceil((hi + 2) / 4) * 4);
      return [floor, Math.max(floor + 8, ceil)];
    }
    const floor = Math.floor(lo - 1);
    const ceil = Math.ceil(hi + 1);
    return [floor, Math.max(floor + 3, ceil)];
  }, [comparableSeries, view.climate]);

  const W = 680;
  const H = 210;
  const padL = 50;
  const padR = 14;
  const padT = 14;
  const padB = 28;
  const plotW = W - padL - padR;
  const plotH = H - padT - padB;
  const slotW = plotW / Math.max(1, bucketCount);
  const xAt = (idx: number) => padL + ((idx + 0.5) / Math.max(1, bucketCount)) * plotW;
  const yAt = (v: number) => padT + plotH - ((v - yMin) / (yMax - yMin || 1)) * plotH;

  const openBucketInspector = (idx: number) => {
    const bucketEnd = windowFrom + (idx + 1) * bucketMs;
    const targetAt = Math.min(bucketEnd, now);
    onInspectAt(targetAt, view.climate === "humidity" ? "Humidity" : "Temperature");
  };

  // Current sensor summary for right column (strictly neutral numerals!)
  const primarySensor = currentClimateDevices[0];
  const primarySensorState = primarySensor ? climateSensorState(primarySensor, now) : null;
  const anyStale = currentClimateDevices.some((d) => !climateSensorState(d, now).fresh);
  const hasAnyPoints = comparableSeries.some((s) => s.byBucket.size > 0);

  const tableSeries: { label: string; dev: PlaceBucketDevice; unit: string; comparable: boolean; byBucket: PlottedClimateSeries["byBucket"] }[] =
    allSeries.length > 0
      ? allSeries
      : emptyClimateDevices.map((d) => ({
          label: deviceById.get(d.device)?.name ?? `Device #${d.device}`,
          dev: d,
          unit: spec.defaultUnit,
          comparable: true,
          byBucket: new Map(),
        }));

  return (
    <section className="panel plc-climate-history">
      <header className="panel-head">
        <div>
          <h2>Climate</h2>
          <p className="quiet">
            {currentClimateDevices.length === 0 ? (
              "Former climate sensor"
            ) : anyStale && primarySensorState?.latestAt ? (
              <StatusBadge tone="warn" label={`Stale · ${formatClock(primarySensorState.latestAt)}`} />
            ) : (
              <>
                {currentClimateDevices.length}{" "}
                {currentClimateDevices.length === 1 ? "sensor" : "sensors"} ·{" "}
                {currentClimateDevices.map((d, idx) => (
                  <span key={d.id}>
                    {idx > 0 && ", "}
                    <a className="plc-link" href={deviceHash(d.id, view)}>
                      {d.name}
                    </a>
                  </span>
                ))}
              </>
            )}
          </p>
        </div>
        <div className="plc-actions">
          <SegmentedControl
            label="Climate metric"
            value={view.climate}
            options={[
              { value: "temperature" as ClimateMetricKey, label: "Temp" },
              { value: "humidity" as ClimateMetricKey, label: "Humidity" },
            ]}
            onChange={onChangeClimate}
          />
          <SegmentedControl
            label="Climate history window"
            value={view.hours}
            options={[
              { value: 1 as PlaceHours, label: "1h" },
              { value: 24 as PlaceHours, label: "24h" },
            ]}
            onChange={onChangeHours}
          />
        </div>
      </header>

      {visitNotes.length > 0 && (
        <p className="plc-history-note">
          <PlaceIcon name="history" size={16} />
          <span>{visitNotes.join(" ")}</span>
        </p>
      )}

      <div className="plc-compare">
        <div>
          <div className="plc-legend">
            <span>
              <Swatch color={spec.color} />
              {spec.label} ({primaryUnit}, bucket average)
            </span>
            <span>
              <Swatch hatched /> Gap / outside / unknown
            </span>
          </div>

          <div className="plc-chart-wrap">
            <svg
              tabIndex={0}
              role="application"
              aria-label={`${spec.label} bucket averages over ${view.hours}h in ${primaryUnit}.`}
              viewBox={`0 0 ${W} ${H}`}
              onPointerLeave={() => setActiveBucket(null)}
              onKeyDown={(e) => {
                const cur = activeBucket ?? bucketCount - 1;
                if (e.key === "ArrowLeft") {
                  e.preventDefault();
                  setActiveBucket(Math.max(0, cur - 1));
                } else if (e.key === "ArrowRight") {
                  e.preventDefault();
                  setActiveBucket(Math.min(bucketCount - 1, cur + 1));
                } else if (e.key === "Home") {
                  e.preventDefault();
                  setActiveBucket(0);
                } else if (e.key === "End") {
                  e.preventDefault();
                  setActiveBucket(bucketCount - 1);
                } else if (e.key === "Escape") {
                  setActiveBucket(null);
                } else if (e.key === "Enter" || e.key === " ") {
                  e.preventDefault();
                  openBucketInspector(cur);
                }
              }}
            >
              <defs>
                <pattern
                  id="plc-clim-hatch"
                  width="6"
                  height="6"
                  patternUnits="userSpaceOnUse"
                  patternTransform="rotate(40)"
                >
                  <path d="M0 0V6" stroke="var(--muted)" strokeOpacity=".22" strokeWidth="2" />
                </pattern>
              </defs>

              {[0, 0.25, 0.5, 0.75, 1].map((frac) => {
                const val = yMin + (yMax - yMin) * frac;
                const y = yAt(val);
                const lbl =
                  primaryUnit === "%"
                    ? `${Math.round(val)}%`
                    : `${Number.isInteger(val) ? val : val.toFixed(1)}\u00a0${primaryUnit}`;
                return (
                  <g key={frac}>
                    <line
                      x1={padL}
                      x2={W - padR}
                      y1={y}
                      y2={y}
                      stroke="var(--line-soft)"
                      strokeDasharray={frac === 0 ? undefined : "3 3"}
                    />
                    <text x={padL - 8} y={y + 4} textAnchor="end">
                      {lbl}
                    </text>
                  </g>
                );
              })}

              {Array.from({ length: bucketCount }, (_, idx) => {
                const anyHere = comparableSeries.some((s) => s.byBucket.has(idx));
                if (anyHere) return null;
                return (
                  <rect
                    key={`gap-${idx}`}
                    x={padL + idx * slotW}
                    y={padT}
                    width={slotW}
                    height={plotH}
                    fill="url(#plc-clim-hatch)"
                  />
                );
              })}

              {comparableSeries.map((s) => {
                const segments: string[] = [];
                const dots: { cx: number; cy: number; idx: number }[] = [];
                let seg = "";
                for (let idx = 0; idx < bucketCount; idx++) {
                  const pt = s.byBucket.get(idx);
                  if (!pt) {
                    if (seg) {
                      segments.push(seg);
                      seg = "";
                    }
                    continue;
                  }
                  const cx = xAt(idx);
                  const cy = yAt(pt.avg);
                  seg += `${seg ? "L" : "M"}${cx.toFixed(1)},${cy.toFixed(1)}`;
                  if (!s.byBucket.has(idx - 1) || !s.byBucket.has(idx + 1) || idx === bucketCount - 1) {
                    dots.push({ cx, cy, idx });
                  }
                }
                if (seg) segments.push(seg);
                return (
                  <g key={`${s.deviceId}:${s.endpoint}`}>
                    {segments.map((d, si) => (
                      <path
                        key={si}
                        d={d}
                        fill="none"
                        stroke={s.color}
                        strokeWidth="2.2"
                        strokeLinecap="round"
                        strokeLinejoin="round"
                      />
                    ))}
                    {dots.map((pt) => (
                      <circle
                        key={pt.idx}
                        cx={pt.cx}
                        cy={pt.cy}
                        r={3.5}
                        fill={s.color}
                        stroke="var(--surface)"
                        strokeWidth="1.5"
                      />
                    ))}
                  </g>
                );
              })}

              {activeBucket !== null && (
                <line
                  x1={xAt(activeBucket)}
                  x2={xAt(activeBucket)}
                  y1={padT}
                  y2={padT + plotH}
                  stroke="var(--muted)"
                  strokeDasharray="3 3"
                />
              )}

              {Array.from({ length: bucketCount }, (_, idx) => {
                const step = view.hours === 1 ? 3 : 6;
                if (idx % step !== 0 && idx !== bucketCount - 1) return null;
                return (
                  <text key={`tick-${idx}`} x={xAt(idx)} y={H - 6} textAnchor="middle">
                    {formatClock(windowFrom + idx * bucketMs)}
                  </text>
                );
              })}

              {Array.from({ length: bucketCount }, (_, idx) => (
                <rect
                  key={`hit-${idx}`}
                  x={padL + idx * slotW}
                  y={padT}
                  width={slotW}
                  height={plotH}
                  fill="transparent"
                  data-bucket-index={idx}
                  onPointerMove={() => setActiveBucket(idx)}
                  onClick={() => openBucketInspector(idx)}
                />
              ))}
            </svg>

            {activeBucket !== null && (
              <div className="plc-chart-tooltip" role="status" aria-live="polite">
                {tableSeries.map((s) => {
                  const bStart = windowFrom + activeBucket * bucketMs;
                  const bEnd = bStart + bucketMs;
                  const pt = s.byBucket.get(activeBucket);
                  if (!pt) {
                    return (
                      <div key={s.label} className="plc-between">
                        <strong>{s.label}</strong>
                        <span className="quiet small">
                          {emptyBucketLabel(bStart, bEnd, s.dev.visits, s.dev.unknown)}
                        </span>
                      </div>
                    );
                  }
                  const span = describeBucketSpan(bStart, bEnd, now, s.dev.visits, formatClock);
                  return (
                    <div key={s.label} className="plc-between">
                      <strong>{s.label}</strong>
                      <span className="figures small">
                        <strong>{formatMetricNumber(pt.avg, s.unit)}</strong> ({formatBucketAverageLabel(span, pt.n)}) ·{" "}
                        {formatBucketMaximumLabel(span, pt.peakAt, formatClock)}
                        {!s.comparable && " · different unit, not compared"}
                      </span>
                    </div>
                  );
                })}
              </div>
            )}

            <div className="plc-chart-foot">
              <span>
                {!hasAnyPoints
                  ? "No readings in this window · Use the table to inspect sample times."
                  : anyStale
                    ? "Gaps indicate missing readings."
                    : "Bucket averages · Select a point to compare readings."}
              </span>
              <details className="plc-table-disclosure" open={!hasAnyPoints}>
                <summary>View as table</summary>
                <div className="plc-table-region">
                  <table className="plc-data-table" aria-label={`${spec.label} bucket averages table`}>
                    <thead>
                      <tr>
                        <th scope="col">Bucket</th>
                        {tableSeries.map((s) => (
                          <th scope="col" key={s.label}>
                            {s.label}
                          </th>
                        ))}
                      </tr>
                    </thead>
                    <tbody>
                      {Array.from({ length: bucketCount }, (_, idx) => {
                        const bStart = windowFrom + idx * bucketMs;
                        const bEnd = bStart + bucketMs;
                        const partial = bEnd > now && bStart < now;
                        return (
                          <tr key={idx}>
                            <td>
                              <button
                                type="button"
                                className="plc-link-btn"
                                onClick={() => openBucketInspector(idx)}
                              >
                                {formatClock(bStart)}–{formatClock(bEnd)}
                                {partial ? ` (until ${formatClock(now)})` : ""}
                              </button>
                            </td>
                            {tableSeries.map((s) => {
                              const pt = s.byBucket.get(idx);
                              if (!pt) {
                                return (
                                  <td key={s.label} className="quiet">
                                    {emptyBucketLabel(bStart, bEnd, s.dev.visits, s.dev.unknown)}
                                  </td>
                                );
                              }
                              const span = describeBucketSpan(bStart, bEnd, now, s.dev.visits, formatClock);
                              return (
                                <td key={s.label} className="figures">
                                  <div>
                                    <strong>{formatMetricNumber(pt.avg, s.unit)}</strong> ·{" "}
                                    {formatBucketAverageLabel(span, pt.n)}
                                  </div>
                                  <div className="quiet">
                                    {formatMetricNumber(pt.max, s.unit)} ·{" "}
                                    {formatBucketMaximumLabel(span, pt.peakAt, formatClock)}
                                    {!s.comparable && " · different unit, not compared"}
                                  </div>
                                </td>
                              );
                            })}
                          </tr>
                        );
                      })}
                    </tbody>
                  </table>
                </div>
              </details>
            </div>
          </div>
        </div>

        <div className="plc-climate-values">
          <h3>
            {!primarySensorState
              ? "No current report here"
              : !primarySensorState.fresh && primarySensorState.latestAt
                ? `Last report · ${formatClock(primarySensorState.latestAt)}`
                : primarySensorState.latestAt
                  ? `Latest · ${formatClock(primarySensorState.latestAt)}`
                  : "No current report"}
          </h3>

          {currentClimateDevices.map((dev) => {
            const state = climateSensorState(dev, now);
            return state.endpoints.map((ep) => (
              <div key={`${dev.id}:${ep.endpoint}`}>
                {(currentClimateDevices.length > 1 || state.endpoints.length > 1) && (
                  <small>
                    {dev.name}
                    {state.endpoints.length > 1 ? ` · ${ep.label}` : ""}
                  </small>
                )}
                <div>
                  <small>Temperature</small>
                  <strong className="num">
                    {ep.temp ? `${ep.temp.value.toFixed(1)}\u00a0${ep.temp.unit}` : "—"}
                  </strong>
                </div>
                <div>
                  <small>Humidity</small>
                  <strong className="num">
                    {ep.humidity ? `${Math.round(ep.humidity.value)}${ep.humidity.unit}` : "—"}
                  </strong>
                </div>
              </div>
            ));
          })}

          {allSeries
            .filter((s) => !s.comparable)
            .map((s) => (
              <p key={`diff-${s.deviceId}:${s.endpoint}`} className="quiet small">
                {s.label}: {s.unit} (different unit, not compared)
              </p>
            ))}

          <p>
            {anyStale && primarySensorState?.latestAt
              ? `No readings since ${formatClock(primarySensorState.latestAt)}. `
              : ""}
            Climate sensors measure conditions at the sensor.
          </p>
        </div>
      </div>
    </section>
  );
}
