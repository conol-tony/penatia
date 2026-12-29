import { useMemo } from "react";
import type { Device } from "../api";
import { type HostHealth, isHost } from "../host";
import {
  HOST_LIVE_MAX_AGE_MS,
  HOST_METRIC_SPECS,
  HOST_METRICS,
  type HostMetricKey,
  type PlaceHours,
  formatMetricNumber,
  seriesColorForDevice,
} from "./metrics";
import {
  buildBucketSeries,
  computePeaks,
  describeBucketSpan,
  formatBucketMaximumLabel,
  readCurrentHostMetric,
  type PlacePlacementsResponse,
  type PlaceTelemetryBucketsResponse,
  type ResolvedPlace,
} from "./placeModel";
import { deviceHash, type PlaceViewQuery } from "./routes";
import { BucketChart, BucketLoadNotice, type BucketLoadState, type ChartSeriesItem } from "./BucketChart";
import {
  buildC1VisitNotes,
  formatClock,
  formatDayClock,
  PlaceIcon,
  plural,
  SegmentedControl,
  summarizeDevicePlaceStatus,
  Swatch,
} from "./ui";

export function HostHistory({
  place,
  devices,
  currentDevices,
  bucketsResponse,
  bucketsState,
  requestedFrom,
  bucketsAsOf,
  onRetryBuckets,
  placementsResponse,
  placementsError,
  onRetryPlacements,
  now,
  connected,
  healthOf,
  view,
  urlHostId,
  rememberedTraceKey,
  onRememberTraceKey,
  onChangeMetric,
  onChangeHours,
  onChangeHostId,
  onInspectAt,
}: {
  place: ResolvedPlace;
  devices: readonly Device[];
  currentDevices: readonly Device[];
  bucketsResponse: PlaceTelemetryBucketsResponse | null;
  bucketsState: BucketLoadState;
  /** Start of the requested window: the `from` both C1 and C2 were called with. */
  requestedFrom: number;
  bucketsAsOf: number | null;
  onRetryBuckets: () => void;
  placementsResponse: PlacePlacementsResponse | null;
  placementsError: boolean;
  onRetryPlacements: () => void;
  now: number;
  connected: boolean;
  healthOf: (d: Device) => HostHealth | undefined;
  view: PlaceViewQuery;
  urlHostId: number | null;
  rememberedTraceKey: string;
  onRememberTraceKey: (key: string) => void;
  onChangeMetric: (m: HostMetricKey) => void;
  onChangeHours: (h: PlaceHours) => void;
  onChangeHostId: (hostId: number | null) => void;
  onInspectAt: (at: number, metric: HostMetricKey, forceExact?: boolean) => void;
}) {
  const spec = HOST_METRIC_SPECS[view.metric];
  const deviceById = useMemo(() => new Map(devices.map((d) => [d.id, d])), [devices]);
  const currentHostIds = useMemo(
    () => new Set(currentDevices.filter((d) => isHost(d)).map((d) => d.id)),
    [currentDevices],
  );

  const built = useMemo(
    () => buildBucketSeries(bucketsResponse, spec.capability, deviceById),
    [bucketsResponse, spec.capability, deviceById],
  );

  const allSeries = useMemo<ChartSeriesItem[]>(
    () =>
      built.series.map((s) => ({
        key: s.key,
        label: s.label,
        legendLabel: `${s.label}${!s.current ? " · previous" : ""} (bucket average)`,
        color: seriesColorForDevice(s.deviceId),
        unit: s.unit,
        comparable: s.comparable,
        dev: s.dev,
        byBucket: s.byBucket,
      })),
    [built.series],
  );

  const peaksResult = useMemo(
    () => (bucketsState === "loaded" && bucketsResponse ? computePeaks(bucketsResponse, spec.capability) : null),
    [bucketsState, bucketsResponse, spec.capability],
  );

  const isWholeSite = place.site !== null && place.room === null && !place.direct;
  const forceIsolate = isWholeSite || allSeries.length > 3;

  const selectedSeriesKey = useMemo(() => {
    if (urlHostId !== null) {
      // Prefer the remembered endpoint within urlHostId when a device has multiple endpoints (New #2).
      if (rememberedTraceKey) {
        const epMatch = built.series.find((s) => s.deviceId === urlHostId && s.key === rememberedTraceKey);
        if (epMatch) return epMatch.key;
      }
      const match = built.series.find((s) => s.deviceId === urlHostId);
      if (match) return match.key;
    }
    if (rememberedTraceKey && built.series.some((s) => s.key === rememberedTraceKey)) {
      return rememberedTraceKey;
    }
    if (forceIsolate) {
      const topPeak = peaksResult?.ranked[0];
      if (topPeak) return `${topPeak.deviceId}:${topPeak.endpoint}`;
      if (built.series[0]) return built.series[0].key;
    }
    return "";
  }, [urlHostId, rememberedTraceKey, forceIsolate, peaksResult, built.series]);

  const visibleSeries = useMemo(() => {
    if (!selectedSeriesKey) return allSeries;
    const found = allSeries.find((s) => s.key === selectedSeriesKey);
    return found ? [found] : allSeries;
  }, [allSeries, selectedSeriesKey]);

  const comparableVisible = useMemo(() => {
    if (visibleSeries.length === 1) return visibleSeries;
    return visibleSeries.filter((s) => s.comparable);
  }, [visibleSeries]);
  const excludedVisible = useMemo(() => {
    if (visibleSeries.length <= 1) return [];
    return visibleSeries.filter((s) => !s.comparable);
  }, [visibleSeries]);

  const handleSelectTrace = (nextKey: string) => {
    onRememberTraceKey(nextKey);
    if (!nextKey) {
      onChangeHostId(null);
      return;
    }
    const devId = Number(nextKey.split(":")[0]);
    onChangeHostId(currentHostIds.has(devId) ? devId : null);
  };

  const currentHosts = currentDevices.filter((d) => isHost(d));
  const metricOpts = useMemo(() => ({ now, connected, maxAgeMs: HOST_LIVE_MAX_AGE_MS }), [now, connected]);
  const onlineHosts = currentHosts.filter((d) => {
    const st = summarizeDevicePlaceStatus(d, connected, healthOf(d), now);
    return !st.offline && !st.unknown;
  });
  const reportingMetricNow = currentHosts.filter((d) => readCurrentHostMetric(d, view.metric, metricOpts) !== null);
  const missingHostNotes = currentHosts
    .map((d) => {
      const st = summarizeDevicePlaceStatus(d, connected, healthOf(d), now);
      if (st.offline) return `${d.name} offline${st.reportAt ? ` since ${formatClock(st.reportAt)}` : ""}`;
      if (st.unknown) return `${d.name} availability unknown`;
      if (st.noData) return `${d.name} connected, telemetry unavailable`;
      return null;
    })
    .filter((x): x is string => x !== null);

  const subtitle =
    currentHosts.length > 0
      ? `${onlineHosts.length} of ${currentHosts.length} ${currentHosts.length === 1 ? "host" : "hosts"} online · ${reportingMetricNow.length} of ${currentHosts.length} reporting ${spec.label} now${missingHostNotes.length ? ` · ${missingHostNotes.join(" · ")}` : ""}`
      : "No hosts here now";

  const bucketCount = bucketsResponse
    ? Math.round((bucketsResponse.to - bucketsResponse.from) / bucketsResponse.bucket_ms)
    : view.hours === 1
      ? 12
      : 24;
  const bucketMs = bucketsResponse?.bucket_ms ?? (view.hours === 1 ? 300_000 : 3_600_000);
  const windowFrom = bucketsResponse?.from ?? requestedFrom;

  // Placement notes compare C1 spans with C1's own clipped window, and are only stated beside loaded readings:
  // "Earlier readings are excluded" would be a claim about data nobody has seen yet.
  const notesResponse = bucketsState === "loaded" ? placementsResponse : null;
  const notesWindowFrom = notesResponse?.from ?? requestedFrom;
  const visitNotes = useMemo(
    () =>
      buildC1VisitNotes(
        notesResponse,
        currentHostIds,
        (id) => deviceById.get(id)?.name ?? `Device #${id}`,
        notesWindowFrom,
        (id) => {
          const d = deviceById.get(id);
          return !d || isHost(d);
        },
      ),
    [notesResponse, currentHostIds, deviceById, notesWindowFrom],
  );

  // Use real unit from plotted series (preserving null units; never hard-coding "%").
  const yAxisUnit =
    visibleSeries.length === 1 ? visibleSeries[0]!.unit : built.primaryUnit;

  const maxVal = useMemo(() => {
    let hi = 0;
    for (const s of comparableVisible) {
      for (const pt of s.byBucket.values()) {
        if (pt.avg > hi) hi = pt.avg;
        if (pt.max > hi) hi = pt.max;
      }
    }
    if (yAxisUnit !== "%") {
      return hi > 0 ? Math.ceil(hi * 1.2) : 100;
    }
    if (view.metric === "CPU" && hi > 0 && hi <= 80) {
      return Math.max(20, Math.ceil(hi / 20) * 20);
    }
    return Math.max(100, Math.ceil(hi / 20) * 20);
  }, [comparableVisible, view.metric, yAxisUnit]);

  const openBucketInspector = (idx: number) => {
    const bucketEnd = windowFrom + (idx + 1) * bucketMs;
    onInspectAt(Math.min(bucketEnd, now), view.metric);
  };

  const noDataHost = currentHosts.find((d) => summarizeDevicePlaceStatus(d, connected, healthOf(d), now).noData);

  return (
    <section
      className="panel plc-host-history"
      id="plc-readings"
      tabIndex={-1}
      data-state={bucketsState}
      data-hours={view.hours}
    >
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

      {placementsError && (
        <div className="plc-history-note plc-between" role="alert">
          <span className="plc-inline">
            <PlaceIcon name="warn" size={15} />
            <span>Placement history could not be loaded.</span>
          </span>
          <button type="button" className="plc-link-btn" onClick={onRetryPlacements}>
            Retry
          </button>
        </div>
      )}

      {visitNotes.length > 0 && (
        <p className="plc-history-note">
          <PlaceIcon name="history" size={16} />
          <span>{visitNotes.join(" ")}</span>
        </p>
      )}

      {bucketsState !== "loaded" ? (
        <BucketLoadNotice state={bucketsState} label={spec.label} onRetry={onRetryBuckets} />
      ) : allSeries.length === 0 ? (
        <div className="empty" data-state="loaded">
          <h3>No host readings</h3>
          <p className="quiet">
            {noDataHost
              ? `${noDataHost.name} is connected, telemetry unavailable. No values are included.`
              : `No ${spec.label} readings were recorded in this place during the last ${view.hours}h.`}
          </p>
          {noDataHost && (
            <a className="plc-link" href={deviceHash(noDataHost.id, view, true)}>
              Check {noDataHost.name} <PlaceIcon name="arrow" size={14} />
            </a>
          )}
        </div>
      ) : (
        <div className="plc-compare">
          <div>
            {built.series.length > 1 && (
              <div className="plc-trace-bar">
                <label htmlFor="plc-trace-select">Plot</label>
                <select
                  id="plc-trace-select"
                  aria-label="Host to plot"
                  value={selectedSeriesKey}
                  onChange={(e) => handleSelectTrace(e.target.value)}
                >
                  {!forceIsolate && <option value="">All hosts</option>}
                  {built.series.map((s) => (
                    <option key={s.key} value={s.key}>
                      {s.label}
                      {!s.current ? " · previous" : ""}
                      {s.retired ? " · retired" : ""}
                    </option>
                  ))}
                </select>
                {forceIsolate && <small>One host at a time</small>}
              </div>
            )}

            <BucketChart
              state={bucketsState}
              onRetry={onRetryBuckets}
              ariaLabel={`${spec.label} bucket averages over ${view.hours}h. Use arrow keys to inspect buckets, Enter to compare devices at that time.`}
              tableAriaLabel={`${spec.label} bucket averages table`}
              hours={view.hours}
              bucketCount={bucketCount}
              bucketMs={bucketMs}
              windowFrom={windowFrom}
              now={now}
              yMin={0}
              yMax={maxVal}
              yAxisUnit={yAxisUnit}
              plotSeries={comparableVisible}
              tableSeries={visibleSeries}
              footNote={`Bucket averages (${view.hours === 1 ? "5-min buckets" : "1-hour buckets"}${bucketsAsOf ? ` · as of ${formatClock(bucketsAsOf)}` : ""}) · Select a point to compare devices at that time.`}
              onInspectBucket={openBucketInspector}
            />
            {excludedVisible.length > 0 && (
              <p className="quiet small plc-mt-sm">
                Not plotted on {yAxisUnit ?? "unitless"} axis:{" "}
                {excludedVisible
                  .map((s) => `${s.label} (${s.unit ?? "no unit"}, different unit, not compared)`)
                  .join(" · ")}
                . Select a host above to view on its own scale.
              </p>
            )}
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
              const whenText = peak.peakAt !== null ? formatDayClock(peak.peakAt) : null;
              const inspectAt = peak.peakAt ?? Math.min(peak.bucketEnd, now);
              const span = describeBucketSpan(peak.bucketStart, peak.bucketEnd, now, peak.visits, formatClock);
              const maxDesc = formatBucketMaximumLabel(span, peak.peakAt, formatClock);
              return (
                <button
                  key={`${peak.deviceId}:${peak.endpoint}`}
                  type="button"
                  className="plc-peak"
                  aria-label={whenText ? `Inspect ${name} at ${whenText}, ${valText}` : `Inspect ${name}, ${valText}`}
                  onClick={() => onInspectAt(inspectAt, view.metric, true)}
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
                    {maxDesc} · {plural(peak.bucketSamples, "reading")}
                    {whenText ? ` (${whenText})` : ""}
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
