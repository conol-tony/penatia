import { useMemo } from "react";
import type { Device } from "../api";
import {
  CLIMATE_METRIC_SPECS,
  DEFAULT_MAX_AGE_MS,
  type ClimateMetricKey,
  type PlaceHours,
  formatMetricNumber,
  seriesColorForIndex,
} from "./metrics";
import {
  buildBucketSeries,
  climateSensorState,
  type PlacePlacementsResponse,
  type PlaceTelemetryBucketsResponse,
} from "./placeModel";
import { deviceHash, type PlaceViewQuery } from "./routes";
import { BucketChart, type BucketLoadState, type ChartSeriesItem } from "./BucketChart";
import {
  buildC1VisitNotes,
  formatClock,
  PlaceIcon,
  SegmentedControl,
  StatusBadge,
} from "./ui";

export function ClimateHistory({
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
  connected,
  now,
  view,
  onChangeClimate,
  onChangeHours,
  onInspectAt,
}: {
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
  connected: boolean;
  now: number;
  view: PlaceViewQuery;
  onChangeClimate: (c: ClimateMetricKey) => void;
  onChangeHours: (h: PlaceHours) => void;
  onInspectAt: (at: number, metric: "Temperature" | "Humidity", forceExact?: boolean) => void;
}) {
  const spec = CLIMATE_METRIC_SPECS[view.climate];
  const deviceById = useMemo(() => new Map(devices.map((d) => [d.id, d])), [devices]);
  const currentIds = useMemo(() => new Set(currentDevices.map((d) => d.id)), [currentDevices]);

  const currentClimateEntries = useMemo(
    () =>
      currentDevices
        .map((d) => ({ device: d, state: climateSensorState(d, now, DEFAULT_MAX_AGE_MS, connected) }))
        .filter((x) => x.state.hasClimate),
    [currentDevices, now, connected],
  );

  const built = useMemo(
    () => buildBucketSeries(bucketsResponse, spec.capability, deviceById),
    [bucketsResponse, spec.capability, deviceById],
  );

  // Assign distinct colours per (device, endpoint) series when multiple climate traces appear.
  const allSeries = useMemo<ChartSeriesItem[]>(() => {
    const multi = built.series.length > 1;
    return built.series.map((s, idx) => ({
      key: s.key,
      label: s.label,
      legendLabel: multi
        ? `${s.label} (${s.unit ?? "no unit"}, bucket average)`
        : `${spec.label} (${s.unit ?? "no unit"}, bucket average)`,
      color: multi ? seriesColorForIndex(idx) : (spec.color ?? "var(--temperature)"),
      unit: s.unit,
      comparable: s.comparable,
      dev: s.dev,
      byBucket: s.byBucket,
    }));
  }, [built.series, spec]);

  // Retain silent climate sensors in the bucket table EVEN when another climate sensor has data (A7).
  const silentClimateSeries = useMemo<ChartSeriesItem[]>(() => {
    if (!bucketsResponse) return [];
    const listedKeys = new Set(built.series.map((s) => s.key));
    const listedDevices = new Set(built.series.map((s) => s.deviceId));
    const out: ChartSeriesItem[] = [];
    for (const d of bucketsResponse.devices) {
      const info = deviceById.get(d.device);
      if (!info) continue;
      const cs = climateSensorState(info, now, DEFAULT_MAX_AGE_MS, connected);
      if (!cs.hasClimate) continue;
      const declaredCapEps = info.endpoints.filter((e) => e.capabilities.some((c) => c.id === spec.capability)).length;
      for (const ep of cs.endpoints) {
        const key = `${d.device}:${ep.endpoint}`;
        if (listedKeys.has(key)) continue;
        if (declaredCapEps <= 1 && cs.endpoints.length === 1 && listedDevices.has(d.device)) continue;
        out.push({
          key,
          label: declaredCapEps > 1 || cs.endpoints.length > 1 ? `${info.name} · ${ep.label}` : info.name,
          color: spec.color ?? "var(--temperature)",
          unit: spec.defaultUnit,
          comparable: true,
          dev: d,
          byBucket: new Map(),
        });
      }
    }
    return out;
  }, [bucketsResponse, built.series, deviceById, now, connected, spec]);

  const primaryUnit = built.hasPrimary ? built.primaryUnit : spec.defaultUnit;
  const comparableSeries = useMemo(() => allSeries.filter((s) => s.comparable), [allSeries]);
  const tableSeries = useMemo(
    () => [...allSeries, ...silentClimateSeries],
    [allSeries, silentClimateSeries],
  );

  const bucketCount = bucketsResponse
    ? Math.round((bucketsResponse.to - bucketsResponse.from) / bucketsResponse.bucket_ms)
    : view.hours === 1
      ? 12
      : 24;
  const bucketMs = bucketsResponse?.bucket_ms ?? (view.hours === 1 ? 300_000 : 3_600_000);
  const windowFrom = bucketsResponse?.from ?? requestedFrom;

  // Only state arrivals beside loaded readings, measured against C1's own clipped window (see HostHistory).
  const notesResponse = bucketsState === "loaded" ? placementsResponse : null;
  const notesWindowFrom = notesResponse?.from ?? requestedFrom;
  const visitNotes = useMemo(
    () =>
      buildC1VisitNotes(
        notesResponse,
        currentIds,
        (id) => deviceById.get(id)?.name ?? `Device #${id}`,
        notesWindowFrom,
        (id) => {
          const d = deviceById.get(id);
          return !d || climateSensorState(d, now, DEFAULT_MAX_AGE_MS, connected).hasClimate;
        },
      ),
    [notesResponse, currentIds, deviceById, notesWindowFrom, now, connected],
  );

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

  const openBucketInspector = (idx: number) => {
    const bucketEnd = windowFrom + (idx + 1) * bucketMs;
    onInspectAt(Math.min(bucketEnd, now), view.climate === "humidity" ? "Humidity" : "Temperature");
  };

  const anyStale = currentClimateEntries.some((x) => x.state.anyStale);
  const firstStaleAt =
    currentClimateEntries.find((x) => x.state.anyStale)?.state.staleAt ??
    currentClimateEntries.find((x) => x.state.anyStale)?.state.latestAt ??
    null;
  const hasAnyPoints = comparableSeries.some((s) => s.byBucket.size > 0);

  const footNote = !hasAnyPoints
    ? "No readings in this window · Use the table to inspect sample times."
    : anyStale
      ? `Gaps indicate missing readings${bucketsAsOf ? ` · as of ${formatClock(bucketsAsOf)}` : ""}.`
      : `Bucket averages (${view.hours === 1 ? "5-min buckets" : "1-hour buckets"}${bucketsAsOf ? ` · as of ${formatClock(bucketsAsOf)}` : ""}) · Select a point to compare readings.`;

  return (
    <section
      className="panel plc-climate-history"
      data-state={bucketsState}
      data-hours={view.hours}
    >
      <header className="panel-head">
        <div>
          <h2>Climate</h2>
          <p className="quiet">
            {currentClimateEntries.length === 0 ? (
              "Former climate sensor"
            ) : anyStale && firstStaleAt ? (
              <StatusBadge tone="warn" label={`Stale · ${formatClock(firstStaleAt)}`} />
            ) : (
              <>
                {currentClimateEntries.length}{" "}
                {currentClimateEntries.length === 1 ? "sensor" : "sensors"} ·{" "}
                {currentClimateEntries.map(({ device }, idx) => (
                  <span key={device.id}>
                    {idx > 0 && ", "}
                    <a className="plc-link" href={deviceHash(device.id, view, true)}>
                      {device.name}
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

      <div className="plc-compare">
        <div>
          <BucketChart
            state={bucketsState}
            onRetry={onRetryBuckets}
            ariaLabel={`${spec.label} bucket averages over ${view.hours}h${primaryUnit ? ` in ${primaryUnit}` : ""}.`}
            tableAriaLabel={`${spec.label} bucket averages table`}
            hours={view.hours}
            bucketCount={bucketCount}
            bucketMs={bucketMs}
            windowFrom={windowFrom}
            now={now}
            yMin={yMin}
            yMax={yMax}
            yAxisUnit={primaryUnit}
            plotSeries={comparableSeries}
            tableSeries={tableSeries}
            legendPrefix={
              comparableSeries.length === 0
                ? [
                    {
                      color: spec.color ?? "var(--temperature)",
                      label: `${spec.label} (${primaryUnit ?? "no unit"}, bucket average)`,
                    },
                  ]
                : undefined
            }
            footNote={footNote}
            autoOpenTableWhenEmpty
            height={210}
            padL={50}
            onInspectBucket={openBucketInspector}
          />
        </div>

        <div className="plc-climate-values">
          <h3>{currentClimateEntries.length === 0 ? "No current report here" : "Sensor readings"}</h3>

          {currentClimateEntries.map(({ device, state }) =>
            state.endpoints.map((ep) => {
              const epOffline = device.availability === "unavailable";
              const capMeta = (r: typeof ep.temp) => {
                if (!connected) return "Unknown";
                if (epOffline) return r?.reportedAt ? `Offline · ${formatClock(r.reportedAt)}` : "Offline";
                if (!r) return "No reading";
                if (!r.fresh) return r.reportedAt ? `Stale · ${formatClock(r.reportedAt)}` : "Stale";
                return r.reportedAt ? `Latest · ${formatClock(r.reportedAt)}` : "Latest";
              };
              return (
                <div key={`${device.id}:${ep.endpoint}`}>
                  <small>
                    <span className="plc-climate-name">{device.name}</span>
                    {state.endpoints.length > 1 ? ` · ${ep.label}` : ""}
                  </small>
                  {ep.hasTempCap && (
                    <div>
                      <small>
                        Temperature · {capMeta(ep.temp)}
                      </small>
                      <strong className="num">
                        {ep.temp && ep.temp.fresh ? formatMetricNumber(ep.temp.value, ep.temp.unit) : "—"}
                      </strong>
                    </div>
                  )}
                  {ep.hasHumidityCap && (
                    <div>
                      <small>
                        Humidity · {capMeta(ep.humidity)}
                      </small>
                      <strong className="num">
                        {ep.humidity && ep.humidity.fresh ? formatMetricNumber(ep.humidity.value, ep.humidity.unit) : "—"}
                      </strong>
                    </div>
                  )}
                </div>
              );
            }),
          )}

          {allSeries
            .filter((s) => !s.comparable)
            .map((s) => (
              <p key={`diff-${s.key}`} className="quiet small">
                {s.label}: {s.unit ?? "no unit"} (different unit, not compared)
              </p>
            ))}

          <p>Climate sensors measure conditions at the sensor.</p>
        </div>
      </div>
    </section>
  );
}
