import { useMemo, useState } from "react";
import type { Device } from "../api";
import { type HostHealth, isHost } from "../host";
import {
  HOST_METRIC_SPECS,
  HOST_METRICS,
  type HostMetricKey,
  type PlaceHours,
  displayUnitOf,
  formatMetricNumber,
  scaleMetricValue,
  seriesColorForDevice,
} from "./metrics";
import {
  computePeaks,
  describeBucketSpan,
  emptyBucketLabel,
  formatBucketAverageLabel,
  formatBucketMaximumLabel,
  type PlaceBucketDevice,
  type PlaceTelemetryBucketsResponse,
  type ResolvedPlace,
} from "./placeModel";
import { deviceHash, type PlaceViewQuery } from "./routes";
import {
  buildVisitNotes,
  formatClock,
  formatDayClock,
  PlaceIcon,
  SegmentedControl,
  summarizeDevicePlaceStatus,
  Swatch,
} from "./ui";

// Per-tab trace memory for former occupants or site host picks.
const tabTraceSelection = new Map<string, string>();

interface PlottedHostSeries {
  deviceId: number;
  endpoint: number;
  name: string;
  current: boolean;
  retired: boolean;
  color: string;
  kind: "capability" | "ratio";
  unit: string;
  dev: PlaceBucketDevice;
  byBucket: Map<number, { avg: number; min: number; max: number; n: number; peakAt: number }>;
}

export function HostHistory({
  place,
  devices,
  currentDevices,
  bucketsResponse,
  knownSince,
  now,
  connected,
  healthOf,
  view,
  urlHostId,
  onChangeMetric,
  onChangeHours,
  onChangeHostId,
  onInspectAt,
}: {
  place: ResolvedPlace;
  devices: readonly Device[];
  currentDevices: readonly Device[];
  bucketsResponse: PlaceTelemetryBucketsResponse | null;
  knownSince: number | null;
  now: number;
  connected: boolean;
  healthOf: (d: Device) => HostHealth | undefined;
  view: PlaceViewQuery;
  urlHostId: number | null;
  onChangeMetric: (m: HostMetricKey) => void;
  onChangeHours: (h: PlaceHours) => void;
  onChangeHostId: (hostId: number | null) => void;
  onInspectAt: (at: number, metric: HostMetricKey) => void;
}) {
  const spec = HOST_METRIC_SPECS[view.metric];
  const deviceById = useMemo(() => new Map(devices.map((d) => [d.id, d])), [devices]);
  const currentHostIds = useMemo(
    () => new Set(currentDevices.filter((d) => isHost(d)).map((d) => d.id)),
    [currentDevices],
  );

  const allSeries = useMemo<PlottedHostSeries[]>(() => {
    if (!bucketsResponse) return [];
    const out: PlottedHostSeries[] = [];
    for (const dev of bucketsResponse.devices) {
      const info = deviceById.get(dev.device);
      const name = info?.name ?? `Device #${dev.device}`;
      const matching = dev.series.filter((s) => s.capability === spec.capability);
      for (const s of matching) {
        const byBucket = new Map<number, { avg: number; min: number; max: number; n: number; peakAt: number }>();
        for (let i = 0; i < s.points.length; i++) {
          const [idx, avg, min, max, n] = s.points[i]!;
          const peakAt = s.peak_at[i] ?? bucketsResponse.from + Math.round((idx + 0.5) * bucketsResponse.bucket_ms);
          byBucket.set(idx, {
            avg: scaleMetricValue(avg, s.kind),
            min: scaleMetricValue(min, s.kind),
            max: scaleMetricValue(max, s.kind),
            n,
            peakAt,
          });
        }
        out.push({
          deviceId: dev.device,
          endpoint: s.endpoint,
          name,
          current: dev.current,
          retired: dev.retired,
          color: seriesColorForDevice(dev.device),
          kind: s.kind,
          unit: displayUnitOf(s.kind, s.unit, spec.defaultUnit),
          dev,
          byBucket,
        });
      }
    }
    return out;
  }, [bucketsResponse, deviceById, spec]);

  const peaksResult = useMemo(
    () => (bucketsResponse ? computePeaks(bucketsResponse, spec.capability) : null),
    [bucketsResponse, spec.capability],
  );

  const isWholeSite = place.site !== null && place.room === null && !place.direct;
  const forceIsolate = isWholeSite || allSeries.length > 3;

  const [localTraceKey, setLocalTraceKey] = useState<string>(() => tabTraceSelection.get(place.path) ?? "");

  const selectedSeriesKey = useMemo(() => {
    if (urlHostId !== null) {
      const match = allSeries.find((s) => s.deviceId === urlHostId);
      if (match) return `${match.deviceId}:${match.endpoint}`;
    }
    if (localTraceKey && allSeries.some((s) => `${s.deviceId}:${s.endpoint}` === localTraceKey)) {
      return localTraceKey;
    }
    if (forceIsolate) {
      const topPeak = peaksResult?.ranked[0];
      if (topPeak) return `${topPeak.deviceId}:${topPeak.endpoint}`;
      if (allSeries[0]) return `${allSeries[0].deviceId}:${allSeries[0].endpoint}`;
    }
    return "";
  }, [urlHostId, localTraceKey, forceIsolate, peaksResult, allSeries]);

  const visibleSeries = useMemo(() => {
    if (!selectedSeriesKey) return allSeries;
    const found = allSeries.find((s) => `${s.deviceId}:${s.endpoint}` === selectedSeriesKey);
    return found ? [found] : allSeries;
  }, [allSeries, selectedSeriesKey]);

  const handleSelectTrace = (nextKey: string) => {
    setLocalTraceKey(nextKey);
    tabTraceSelection.set(place.path, nextKey);
    if (!nextKey) {
      onChangeHostId(null);
      return;
    }
    const devId = Number(nextKey.split(":")[0]);
    // Only write `host=` to the URL when the chosen host is currently in this place (Contract §5.1).
    onChangeHostId(currentHostIds.has(devId) ? devId : null);
  };

  const currentHosts = currentDevices.filter((d) => isHost(d));
  const reportingNow = currentHosts.filter((d) => {
    const st = summarizeDevicePlaceStatus(d, connected, healthOf(d), now);
    return !st.offline && !st.noData;
  });
  const missingHostNotes = currentHosts
    .map((d) => {
      const st = summarizeDevicePlaceStatus(d, connected, healthOf(d), now);
      if (st.offline) return `${d.name} offline${st.reportAt ? ` since ${formatClock(st.reportAt)}` : ""}`;
      if (st.noData) return `${d.name} connected, telemetry unavailable`;
      return null;
    })
    .filter((x): x is string => x !== null);

  const subtitle =
    currentHosts.length > 0
      ? `${reportingNow.length} of ${currentHosts.length} ${currentHosts.length === 1 ? "host" : "hosts"} reporting now${missingHostNotes.length ? ` · ${missingHostNotes.join(" · ")}` : ""}`
      : "No hosts here now";

  const bucketCount = bucketsResponse ? Math.round((bucketsResponse.to - bucketsResponse.from) / bucketsResponse.bucket_ms) : view.hours === 1 ? 12 : 24;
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

  const visitNotes = useMemo(
    () =>
      buildVisitNotes(
        allSeries.map((s) => s.deviceId),
        currentHostIds,
        (id) => deviceById.get(id)?.name ?? `Device #${id}`,
        visitsMap,
        windowFrom,
        knownSince,
      ),
    [allSeries, currentHostIds, deviceById, visitsMap, windowFrom, knownSince],
  );

  // Compute Y scale for visible host series
  const maxVal = useMemo(() => {
    let hi = 0;
    for (const s of visibleSeries) {
      for (const pt of s.byBucket.values()) {
        if (pt.avg > hi) hi = pt.avg;
        if (pt.max > hi) hi = pt.max;
      }
    }
    if (view.metric === "CPU" && hi > 0 && hi <= 80) {
      return Math.max(20, Math.ceil(hi / 20) * 20);
    }
    return Math.max(100, Math.ceil(hi / 20) * 20);
  }, [visibleSeries, view.metric]);

  const W = 680;
  const H = 220;
  const padL = 44;
  const padR = 14;
  const padT = 14;
  const padB = 28;
  const plotW = W - padL - padR;
  const plotH = H - padT - padB;
  const xAt = (idx: number) => padL + ((idx + 0.5) / Math.max(1, bucketCount)) * plotW;
  const yAt = (v: number) => padT + plotH - (Math.max(0, Math.min(maxVal, v)) / (maxVal || 1)) * plotH;
  const slotW = plotW / Math.max(1, bucketCount);

  const openBucketInspector = (idx: number) => {
    const bucketEnd = windowFrom + (idx + 1) * bucketMs;
    const targetAt = Math.min(bucketEnd, now);
    onInspectAt(targetAt, view.metric);
  };

  const activeBucketInfo = useMemo(() => {
    if (activeBucket === null || !bucketsResponse) return null;
    const bStart = windowFrom + activeBucket * bucketMs;
    const bEnd = bStart + bucketMs;
    return visibleSeries.map((s) => {
      const pt = s.byBucket.get(activeBucket);
      if (pt) {
        const span = describeBucketSpan(bStart, bEnd, now, s.dev.visits, formatClock);
        return {
          series: s,
          hasData: true as const,
          avgText: formatMetricNumber(pt.avg, s.unit, "capability"),
          maxText: formatMetricNumber(pt.max, s.unit, "capability"),
          avgLabel: formatBucketAverageLabel(span, pt.n),
          maxLabel: formatBucketMaximumLabel(span, pt.peakAt, formatClock),
        };
      }
      return {
        series: s,
        hasData: false as const,
        emptyReason: emptyBucketLabel(bStart, bEnd, s.dev.visits, s.dev.unknown),
      };
    });
  }, [activeBucket, bucketsResponse, windowFrom, bucketMs, visibleSeries, now]);

  const noDataHost = currentHosts.find((d) => summarizeDevicePlaceStatus(d, connected, healthOf(d), now).noData);

  return (
    <section className="panel plc-host-history" id="plc-readings" tabIndex={-1}>
      <header className="panel-head">
        <div>
          <h2>{spec.label} history</h2>
          <p className="quiet">{subtitle}</p>
        </div>
        <div className="plc-actions">
          <SegmentedControl
            label="Host metric"
            value={view.metric}
            options={HOST_METRICS.map((m) => ({ value: m, label: m }))}
            onChange={onChangeMetric}
          />
          <SegmentedControl
            label="History window"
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

      {allSeries.length === 0 ? (
        <div className="empty">
          <h3>No host readings</h3>
          <p className="quiet">
            {noDataHost
              ? `${noDataHost.name} is connected, telemetry unavailable. No values are included.`
              : `No ${spec.label} readings were recorded in this place during the last ${view.hours}h.`}
          </p>
          {noDataHost && (
            <a className="plc-link" href={deviceHash(noDataHost.id, view)}>
              Check {noDataHost.name} <PlaceIcon name="arrow" size={14} />
            </a>
          )}
        </div>
      ) : (
        <div className="plc-compare">
          <div>
            {allSeries.length > 1 ? (
              <div className="plc-trace-bar">
                <label htmlFor="plc-trace-select">Plot</label>
                <select
                  id="plc-trace-select"
                  aria-label="Host to plot"
                  value={selectedSeriesKey}
                  onChange={(e) => handleSelectTrace(e.target.value)}
                >
                  {!forceIsolate && <option value="">All hosts</option>}
                  {allSeries.map((s) => {
                    const key = `${s.deviceId}:${s.endpoint}`;
                    return (
                      <option key={key} value={key}>
                        {s.name}
                        {!s.current ? " · previous" : ""}
                        {s.retired ? " · retired" : ""}
                      </option>
                    );
                  })}
                </select>
                {forceIsolate && <small>One host at a time</small>}
              </div>
            ) : null}

            <div className="plc-legend">
              {visibleSeries.map((s) => (
                <span key={`${s.deviceId}:${s.endpoint}`}>
                  <Swatch color={s.color} />
                  {s.name}
                  {!s.current ? " · previous" : ""} (bucket average)
                </span>
              ))}
              <span>
                <Swatch hatched /> Gap / outside / unknown
              </span>
            </div>

            <div className="plc-chart-wrap">
              <svg
                tabIndex={0}
                role="application"
                aria-label={`${spec.label} bucket averages over ${view.hours}h. Use arrow keys to inspect buckets, Enter to compare devices at that time.`}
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
                    id="plc-host-hatch"
                    width="6"
                    height="6"
                    patternUnits="userSpaceOnUse"
                    patternTransform="rotate(40)"
                  >
                    <path d="M0 0V6" stroke="var(--muted)" strokeOpacity=".22" strokeWidth="2" />
                  </pattern>
                </defs>

                {/* Horizontal gridlines */}
                {[0, 0.25, 0.5, 0.75, 1].map((frac) => {
                  const val = Math.round(maxVal * frac);
                  const y = yAt(val);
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
                        {val}%
                      </text>
                    </g>
                  );
                })}

                {/* Hatched gaps where all visible series lack readings */}
                {Array.from({ length: bucketCount }, (_, idx) => {
                  const anyHere = visibleSeries.some((s) => s.byBucket.has(idx));
                  if (anyHere) return null;
                  return (
                    <rect
                      key={`gap-${idx}`}
                      x={padL + idx * slotW}
                      y={padT}
                      width={slotW}
                      height={plotH}
                      fill="url(#plc-host-hatch)"
                    />
                  );
                })}

                {/* Series lines (bucket average) */}
                {visibleSeries.map((s) => {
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
                    const prev = s.byBucket.has(idx - 1);
                    const next = s.byBucket.has(idx + 1);
                    if (!prev || !next || idx === bucketCount - 1) {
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

                {/* Active bucket crosshair */}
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

                {/* X-axis tick labels */}
                {Array.from({ length: bucketCount }, (_, idx) => {
                  const step = view.hours === 1 ? 3 : 6;
                  if (idx % step !== 0 && idx !== bucketCount - 1) return null;
                  const t = windowFrom + idx * bucketMs;
                  return (
                    <text key={`tick-${idx}`} x={xAt(idx)} y={H - 6} textAnchor="middle">
                      {formatClock(t)}
                    </text>
                  );
                })}

                {/* Interactive bucket hit targets */}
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

              {activeBucket !== null && activeBucketInfo && (
                <div className="plc-chart-tooltip" role="status" aria-live="polite">
                  {activeBucketInfo.map((row) => (
                    <div key={`${row.series.deviceId}:${row.series.endpoint}`} className="plc-between">
                      <span className="plc-inline">
                        <Swatch color={row.series.color} />
                        <strong>{row.series.name}</strong>
                      </span>
                      {row.hasData ? (
                        <span className="figures small">
                          <strong>{row.avgText}</strong> ({row.avgLabel}) · max {row.maxText} ({row.maxLabel})
                        </span>
                      ) : (
                        <span className="quiet small">{row.emptyReason}</span>
                      )}
                    </div>
                  ))}
                </div>
              )}

              <div className="plc-chart-foot">
                <span>
                  Bucket averages ({view.hours === 1 ? "5-min buckets" : "1-hour buckets"}) · Select a point to compare
                  devices at that time.
                </span>
                <details className="plc-table-disclosure">
                  <summary>View as table</summary>
                  <div className="plc-table-region">
                    <table className="plc-data-table" aria-label={`${spec.label} bucket averages table`}>
                      <thead>
                        <tr>
                          <th scope="col">Bucket</th>
                          {visibleSeries.map((s) => (
                            <th scope="col" key={`${s.deviceId}:${s.endpoint}`}>
                              {s.name} (Average during / Maximum during)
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
                              {visibleSeries.map((s) => {
                                const pt = s.byBucket.get(idx);
                                if (!pt) {
                                  return (
                                    <td key={`${s.deviceId}:${s.endpoint}`} className="quiet">
                                      {emptyBucketLabel(bStart, bEnd, s.dev.visits, s.dev.unknown)}
                                    </td>
                                  );
                                }
                                const span = describeBucketSpan(bStart, bEnd, now, s.dev.visits, formatClock);
                                return (
                                  <td key={`${s.deviceId}:${s.endpoint}`} className="figures">
                                    <div>
                                      <strong>{formatMetricNumber(pt.avg, s.unit, "capability")}</strong> ·{" "}
                                      {formatBucketAverageLabel(span, pt.n)}
                                    </div>
                                    <div className="quiet">
                                      {formatMetricNumber(pt.max, s.unit, "capability")} ·{" "}
                                      {formatBucketMaximumLabel(span, pt.peakAt, formatClock)}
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

          <div className="plc-peaks">
            <h3>
              Peak {spec.label} · {view.hours}h
            </h3>
            <p>
              {peaksResult && peaksResult.ranked.length > 0
                ? "Select a peak to compare all devices at that exact time."
                : "No readings in this period."}
            </p>
            {peaksResult?.ranked.map((peak) => {
              const name = deviceById.get(peak.deviceId)?.name ?? `Device #${peak.deviceId}`;
              const valText = formatMetricNumber(peak.rawValue, peak.unit, peak.kind);
              const whenText = formatDayClock(peak.peakAt);
              return (
                <button
                  key={`${peak.deviceId}:${peak.endpoint}`}
                  type="button"
                  className="plc-peak"
                  aria-label={`Inspect ${name} at ${whenText}, ${valText}`}
                  onClick={() => onInspectAt(peak.peakAt, view.metric)}
                >
                  <span className="plc-peak-name">
                    <Swatch color={seriesColorForDevice(peak.deviceId)} />
                    <span>
                      {name}
                      {!peak.current ? " · previous" : ""}
                    </span>
                  </span>
                  <span className="num">{valText}</span>
                  <small className="plc-peak-sub">
                    Maximum during {formatClock(peak.bucketStart)}–{formatClock(peak.bucketEnd)} at{" "}
                    {formatClock(peak.peakAt)} ({whenText})
                  </small>
                  <PlaceIcon name="next" size={15} className="plc-peak-arrow" />
                </button>
              );
            })}
            {peaksResult?.incomparable.map((peak) => {
              const name = deviceById.get(peak.deviceId)?.name ?? `Device #${peak.deviceId}`;
              return (
                <div key={`inc-${peak.deviceId}:${peak.endpoint}`} className="quiet small">
                  {name}: {formatMetricNumber(peak.rawValue, peak.unit, peak.kind)} ({peak.note})
                </div>
              );
            })}
          </div>
        </div>
      )}
    </section>
  );
}
