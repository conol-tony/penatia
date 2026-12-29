import { useEffect, useMemo, useRef, useState } from "react";
import { api, ApiError, type Device } from "../api";
import {
  ALL_CLIMATE_CAPABILITIES,
  ALL_HOST_CAPABILITIES,
  ALL_HOST_RATIOS,
  CLIMATE_METRIC_SPECS,
  DEFAULT_MAX_AGE_MS,
  HOST_METRIC_SPECS,
  type HostMetricKey,
  type PlaceHours,
  formatAgeDuration,
  formatMetricNumber,
  seriesColorForDevice,
} from "./metrics";
import {
  buildMoments,
  matchMomentsByTimestamp,
  POINT_NON_READING_LABELS,
  stepMomentIndex,
  summarizeMomentMetric,
  type PlacePointMoment,
  type PlacePointReading,
  type ResolvedPlace,
} from "./placeModel";
import { deviceHash, type PlaceViewQuery } from "./routes";
import {
  PlaceIcon,
  PlaceModal,
  SegmentedControl,
  StatusBadge,
  Swatch,
  TrackBar,
  formatClock,
  formatDayClock,
  formatDayClockWithTz,
  latestDeviceReportAt,
} from "./ui";

const POINT_CAPABILITIES = [...ALL_HOST_CAPABILITIES, ...ALL_CLIMATE_CAPABILITIES];
const POINT_RATIOS = [...ALL_HOST_RATIOS];

type FocusMetric = HostMetricKey | "Temperature" | "Humidity";

const FOCUS_CAPABILITY: Record<FocusMetric, string> = {
  CPU: HOST_METRIC_SPECS.CPU.capability,
  RAM: HOST_METRIC_SPECS.RAM.capability,
  Disk: HOST_METRIC_SPECS.Disk.capability,
  Temperature: CLIMATE_METRIC_SPECS.temperature.capability,
  Humidity: CLIMATE_METRIC_SPECS.humidity.capability,
};

export function InspectorDialog({
  token,
  place,
  devices,
  now,
  hours,
  view,
  initialAt,
  initialMetric,
  forceExact = false,
  catalogKey = "",
  visibleIdsKey = "",
  onUnauthorized,
  onClose,
}: {
  token: string;
  place: ResolvedPlace;
  devices: readonly Device[];
  now: number;
  hours: PlaceHours;
  view: PlaceViewQuery;
  initialAt: number;
  initialMetric?: FocusMetric;
  forceExact?: boolean;
  catalogKey?: string;
  visibleIdsKey?: string;
  onUnauthorized: () => void;
  onClose: () => void;
}) {
  // Capture the grid clock once when opening so 1s clock ticks never rebuild or abort requests.
  const [baseNow, setBaseNow] = useState<number>(() => now);
  const [refreshNonce, setRefreshNonce] = useState(0);
  const moments = useMemo(() => buildMoments(baseNow, hours), [baseNow, hours]);

  const initialIndex = useMemo(() => {
    const exactIdx = moments.indexOf(initialAt);
    if (exactIdx >= 0) return exactIdx;
    let best = moments.length - 1;
    let bestDiff = Infinity;
    for (let i = 0; i < moments.length; i++) {
      const diff = Math.abs(moments[i]! - initialAt);
      if (diff < bestDiff) {
        bestDiff = diff;
        best = i;
      }
    }
    return best;
  }, [moments, initialAt]);

  const [sliderIdx, setSliderIdx] = useState<number>(initialIndex);
  // Opening from a peak (`forceExact`) or an off-grid instant ALWAYS issues a single-instant exact query.
  const [exactOverrideAt, setExactOverrideAt] = useState<number | null>(() =>
    forceExact || !moments.includes(initialAt) ? initialAt : null,
  );
  const [focusMetric, setFocusMetric] = useState<FocusMetric>(initialMetric ?? view.metric);

  // Readings are shown only for the place, catalogue, visible devices and instants they were requested for.
  const scopeKey = `${place.path}|${catalogKey}|${visibleIdsKey}`;
  const gridKey = `${scopeKey}|${moments.join(",")}`;
  const exactKey = `${scopeKey}|${exactOverrideAt ?? ""}`;

  const [gridState, setGridState] = useState<{
    key: string;
    moments: readonly number[];
    data: PlacePointMoment[];
  } | null>(null);
  const [gridLoading, setGridLoading] = useState(true);
  const [gridFailedKey, setGridFailedKey] = useState<string | null>(null);
  const [extraState, setExtraState] = useState<{
    key: string | null;
    moment: PlacePointMoment | null;
    loading: boolean;
    missing: boolean;
    failed: boolean;
  }>({ key: null, moment: null, loading: false, missing: false, failed: false });
  const sliderRef = useRef<HTMLInputElement>(null);
  const lastPlaceHoursRef = useRef(`${place.path}|${hours}`);

  useEffect(() => {
    sliderRef.current?.focus({ preventScroll: true });
  }, []);

  // Reset baseNow only when place or window hours changes.
  useEffect(() => {
    const key = `${place.path}|${hours}`;
    if (lastPlaceHoursRef.current !== key) {
      lastPlaceHoursRef.current = key;
      setBaseNow(now);
      setExactOverrideAt(null);
      setSliderIdx(hours === 1 ? 12 : 24);
    }
  }, [place.path, hours, now]);

  // Fetch all 25 (or 13) slider moments in ONE strictly ascending C2 point-mode request.
  useEffect(() => {
    const controller = new AbortController();
    setGridFailedKey(null);
    setGridLoading(true);
    api
      .placeTelemetryPoints(
        token,
        {
          place: place.path,
          capabilities: POINT_CAPABILITIES,
          ratios: POINT_RATIOS,
          at: moments,
          max_age_ms: DEFAULT_MAX_AGE_MS,
        },
        controller.signal,
      )
      .then((res) => {
        if (!controller.signal.aborted) {
          setGridState({ key: gridKey, moments, data: res.moments });
          setGridLoading(false);
        }
      })
      .catch((e) => {
        if (controller.signal.aborted) return;
        setGridLoading(false);
        if (e instanceof ApiError && e.status === 401) onUnauthorized();
        else setGridFailedKey(gridKey);
      });
    return () => controller.abort();
  }, [token, place.path, moments, refreshNonce, gridKey, onUnauthorized]);

  // Exact single-instant query for peaks and off-grid bucket selections. Never falls back to moments[0].
  useEffect(() => {
    if (exactOverrideAt === null) {
      setExtraState({ key: null, moment: null, loading: false, missing: false, failed: false });
      return;
    }
    const controller = new AbortController();
    const targetAt = exactOverrideAt;
    setExtraState({ key: exactKey, moment: null, loading: true, missing: false, failed: false });
    api
      .placeTelemetryPoints(
        token,
        {
          place: place.path,
          capabilities: POINT_CAPABILITIES,
          ratios: POINT_RATIOS,
          at: [targetAt],
          max_age_ms: DEFAULT_MAX_AGE_MS,
        },
        controller.signal,
      )
      .then((res) => {
        if (controller.signal.aborted) return;
        const found = res.moments.find((m) => m.at === targetAt) ?? null;
        setExtraState({
          key: exactKey,
          moment: found,
          loading: false,
          missing: found === null,
          failed: false,
        });
      })
      .catch((e) => {
        if (controller.signal.aborted) return;
        const unauthorized = e instanceof ApiError && e.status === 401;
        setExtraState({ key: exactKey, moment: null, loading: false, missing: false, failed: !unauthorized });
        if (unauthorized) onUnauthorized();
      });
    return () => controller.abort();
  }, [token, place.path, exactOverrideAt, refreshNonce, exactKey, onUnauthorized]);

  const loadedGrid = gridState?.key === gridKey ? gridState : null;

  const matchedGrid = useMemo(
    () => (loadedGrid ? matchMomentsByTimestamp(loadedGrid.moments, loadedGrid.data) : []),
    [loadedGrid],
  );

  const clampedIdx = Math.max(0, Math.min(moments.length - 1, sliderIdx));
  const activeAt = exactOverrideAt ?? moments[clampedIdx] ?? baseNow;

  const isExactMode = exactOverrideAt !== null;
  const activeMoment: PlacePointMoment | undefined = isExactMode
    ? (extraState.key === exactKey ? (extraState.moment ?? undefined) : undefined)
    : matchedGrid[clampedIdx];
  const activeLoading = isExactMode ? extraState.loading : gridLoading;
  const activeMissing = isExactMode
    ? extraState.key === exactKey && !extraState.loading && extraState.missing
    : Boolean(loadedGrid) && !gridLoading && !matchedGrid[clampedIdx];
  // The slider grid and a peak are separate requests: a failure is stated only for the view it belongs to.
  const activeFailed = isExactMode ? extraState.key === exactKey && extraState.failed : gridFailedKey === gridKey;
  const error = activeFailed ? "Readings could not be loaded." : "";
  const isUpdating = activeLoading && Boolean(activeMoment);

  const deviceById = useMemo(() => new Map(devices.map((d) => [d.id, d])), [devices]);

  const stepBy = (delta: -1 | 1) => {
    const nextIdx = stepMomentIndex(moments, activeAt, delta);
    setExactOverrideAt(null);
    setSliderIdx(nextIdx);
  };

  const canStepEarlier = moments.length > 0 && activeAt > moments[0]!;
  const canStepLater = moments.length > 0 && activeAt < moments[moments.length - 1]!;

  // Retry reissues the EXACT same grid and exact instant without advancing the clock (A1).
  const handleRetry = () => setRefreshNonce((n) => n + 1);

  // Explicit Refresh advances the window base to the current clock.
  const handleRefresh = () => {
    setBaseNow(now);
    setRefreshNonce((n) => n + 1);
  };

  const focusCapability = FOCUS_CAPABILITY[focusMetric];
  const metricSummary = useMemo(
    () => (activeMoment ? summarizeMomentMetric(activeMoment, focusCapability, formatClock) : null),
    [activeMoment, focusCapability],
  );

  const comparableByKey = useMemo(() => {
    const map = new Map<string, boolean>();
    if (metricSummary) {
      for (const r of metricSummary.rows) {
        map.set(`${r.deviceId}:${r.endpoint ?? "none"}:${r.capability}`, r.comparable);
      }
    }
    return map;
  }, [metricSummary]);

  const coverageText = useMemo(() => {
    if (!metricSummary) return "";
    const parts: string[] = [];
    if (metricSummary.insideCount === 0 && metricSummary.unknownCount === 0) {
      parts.push("No devices placed here at this moment");
    } else {
      parts.push(
        `${metricSummary.freshCount} of ${metricSummary.insideCount} devices here report ${focusMetric}`,
      );
      if (metricSummary.unknownCount > 0) {
        parts.push(`${metricSummary.unknownCount} not known`);
      }
      if (metricSummary.leaders.length > 0 && metricSummary.freshCount > 1) {
        const names = metricSummary.leaders
          .map((l) => deviceById.get(l.deviceId)?.name ?? `Device #${l.deviceId}`)
          .join(", ");
        const val = formatMetricNumber(
          metricSummary.leaders[0]!.value ?? 0,
          metricSummary.leaders[0]!.unit,
          metricSummary.leaders[0]!.kind,
        );
        parts.push(`Highest: ${names} (${val})`);
      }
    }
    return parts.join(" · ");
  }, [metricSummary, focusMetric, deviceById]);

  // A peak or bucket end can lie between two slider steps; say so, because the thumb rests on the nearest one.
  const offGrid = !moments.includes(activeAt);
  const stepLabel = hours === 1 ? "Every 5 minutes" : "Every hour";

  const renderReadingCell = (devId: number, label: string, r: PlacePointReading, keySuffix: string) => {
    const compKey = `${devId}:${r.endpoint ?? "none"}:${r.capability}`;
    const comparable = comparableByKey.get(compKey) ?? true;
    const isPercentBar =
      r.reason === "ok" &&
      r.value !== null &&
      (r.kind === "ratio" || r.unit === "%") &&
      (r.capability === HOST_METRIC_SPECS.CPU.capability ||
        r.capability === HOST_METRIC_SPECS.RAM.capability ||
        r.capability === HOST_METRIC_SPECS.Disk.capability);

    if (r.reason !== "ok" || r.value === null) {
      const reasonText = POINT_NON_READING_LABELS[r.reason === "ok" ? "missing" : r.reason];
      return (
        <div className="plc-sample-cell" key={keySuffix}>
          <small>{label}</small>
          <b className="num">—</b>
          <div className="plc-sample-meta">{reasonText}</div>
        </div>
      );
    }

    const formattedValue = formatMetricNumber(r.value, r.unit, r.kind);
    const sampleTime = r.sample_at !== null ? formatClock(r.sample_at) : "";
    const ageStr = r.age_ms !== null ? formatAgeDuration(r.age_ms) : "";
    const meta = r.fresh
      ? sampleTime
        ? `${sampleTime}, ${ageStr} before`
        : ""
      : sampleTime
        ? `last reading ${sampleTime}, ${ageStr} before`
        : "stale";

    return (
      <div className="plc-sample-cell" key={keySuffix}>
        <small>{label}</small>
        <b className="num">{formattedValue}</b>
        {isPercentBar && (
          <TrackBar
            percent={r.kind === "ratio" ? r.value * 100 : r.value}
            color={r.fresh && r.capability === focusCapability ? seriesColorForDevice(devId) : "var(--other)"}
          />
        )}
        <div className="plc-sample-meta">
          {meta}
          {!comparable && " · different unit, not compared"}
        </div>
      </div>
    );
  };

  return (
    <PlaceModal title="Compare devices at a moment" wide onClose={onClose}>
      <div className="plc-dialog-body">
        <div className="plc-between">
          <p className="quiet small">
            <strong>{place.label}</strong> · Readings during placement only.
            {isUpdating && " Updating…"}
          </p>
          <div className="plc-actions">
            <SegmentedControl
              label="Focus metric"
              value={focusMetric}
              options={[
                { value: "CPU", label: "CPU" },
                { value: "RAM", label: "RAM" },
                { value: "Disk", label: "Disk" },
                { value: "Temperature", label: "Temp" },
                { value: "Humidity", label: "Humidity" },
              ]}
              onChange={setFocusMetric}
            />
            <button
              type="button"
              className="button button-quiet"
              disabled={activeLoading}
              onClick={handleRefresh}
            >
              Refresh
            </button>
          </div>
        </div>

        <div className="plc-scrub">
          <div className="plc-scrub-head">
            <button
              type="button"
              className="button"
              aria-label="Earlier moment"
              disabled={!canStepEarlier}
              onClick={() => stepBy(-1)}
            >
              <PlaceIcon name="next" size={16} className="plc-prev-icon" />
            </button>
            <div className="plc-scrub-center">
              <strong id="plc-moment-time" aria-live="polite">
                {formatDayClockWithTz(activeAt)}
              </strong>
              <div className="quiet small" id="plc-moment-coverage">
                {coverageText}
              </div>
            </div>
            <button
              type="button"
              className="button"
              aria-label="Later moment"
              disabled={!canStepLater}
              onClick={() => stepBy(1)}
            >
              <PlaceIcon name="next" size={16} />
            </button>
          </div>
          <input
            ref={sliderRef}
            type="range"
            aria-label="Moment time"
            min={0}
            max={moments.length - 1}
            step={1}
            value={clampedIdx}
            aria-valuetext={`${formatDayClock(activeAt)}${coverageText ? ` · ${coverageText}` : ""}`}
            onChange={(e) => {
              setExactOverrideAt(null);
              setSliderIdx(Number(e.target.value));
            }}
            onKeyDown={(e) => {
              if (e.key === "ArrowLeft") {
                if (isExactMode) {
                  e.preventDefault();
                  stepBy(-1);
                }
              } else if (e.key === "ArrowRight") {
                if (isExactMode) {
                  e.preventDefault();
                  stepBy(1);
                }
              } else if (e.key === "Home") {
                e.preventDefault();
                setExactOverrideAt(null);
                setSliderIdx(0);
              } else if (e.key === "End") {
                e.preventDefault();
                setExactOverrideAt(null);
                setSliderIdx(moments.length - 1);
              }
            }}
          />
          <div className="plc-between">
            <small className="quiet">{formatDayClock(moments[0]!)}</small>
            <small className="quiet">{offGrid ? "Between steps" : stepLabel}</small>
            <small className="quiet">{formatDayClock(moments[moments.length - 1]!)}</small>
          </div>
        </div>

        <p className="plc-sample-rule">Each device&apos;s last reading at or before this moment.</p>

        {error && !activeMoment ? (
          <div className="plc-chart-state" role="alert">
            <p className="plc-err">{error}</p>
            <button type="button" className="button" onClick={handleRetry}>
              Retry
            </button>
          </div>
        ) : activeMissing ? (
          <div className="plc-chart-state" role="alert">
            <p className="plc-err">Readings for this moment are unavailable.</p>
            <button type="button" className="button" onClick={handleRetry}>
              Retry
            </button>
          </div>
        ) : !activeMoment ? (
          <p className="quiet small" role="status">Loading readings…</p>
        ) : activeMoment.devices.length === 0 ? (
          <p className="quiet small">No devices recorded in this place during this window.</p>
        ) : (
          <>
            {error && (
              <div className="plc-between" role="alert">
                <p className="plc-err">{error}</p>
                <button type="button" className="plc-link-btn" onClick={handleRetry}>
                  Retry
                </button>
              </div>
            )}
            <div className="plc-sample-rows" role="region" aria-label="Device readings at selected moment">
              {activeMoment.devices.map((dev) => {
                const info = deviceById.get(dev.device);
                const name = info?.name ?? `Device #${dev.device}`;
                const isOfflineNow = info?.availability === "unavailable";
                const offlineAt = isOfflineNow && info ? latestDeviceReportAt(info) : null;

                // Always place the selected focus metric FIRST, then every other supported reading once.
                const focusReadings = dev.readings.filter((r) => r.capability === focusCapability);
                const otherSupported = dev.readings.filter(
                  (r) => r.capability !== focusCapability && r.reason !== "unsupported",
                );

                const hasSupportedHost = dev.readings.some(
                  (r) =>
                    r.reason !== "unsupported" &&
                    (r.capability === HOST_METRIC_SPECS.CPU.capability ||
                      r.capability === HOST_METRIC_SPECS.RAM.capability ||
                      r.capability === HOST_METRIC_SPECS.Disk.capability),
                );
                const hasSupportedClimate = dev.readings.some(
                  (r) =>
                    r.reason !== "unsupported" &&
                    (r.capability === CLIMATE_METRIC_SPECS.temperature.capability ||
                      r.capability === CLIMATE_METRIC_SPECS.humidity.capability),
                );

                const capLabel = (cap: string, ep: number | null, multiEp: boolean): string => {
                  const base =
                    cap === HOST_METRIC_SPECS.CPU.capability
                      ? "CPU"
                      : cap === HOST_METRIC_SPECS.RAM.capability
                        ? "RAM"
                        : cap === HOST_METRIC_SPECS.Disk.capability
                          ? "Disk"
                          : cap === CLIMATE_METRIC_SPECS.temperature.capability
                            ? "Temperature"
                            : cap === CLIMATE_METRIC_SPECS.humidity.capability
                              ? "Humidity"
                              : cap;
                  if (!multiEp || ep === null) return base;
                  const epLabel = info?.endpoints.find((e) => e.number === ep)?.label;
                  return epLabel ? `${epLabel} · ${base}` : `EP ${ep} · ${base}`;
                };

                const visibleReadings: { key: string; label: string; r: PlacePointReading }[] = [];
                if (dev.inside === true) {
                  // Deduplicate by capability:endpoint, with focusMetric entries always first.
                  const ordered: PlacePointReading[] = [];
                  const seen = new Set<string>();
                  for (const r of [...focusReadings, ...otherSupported]) {
                    const k = `${r.capability}:${r.endpoint ?? "null"}`;
                    if (seen.has(k)) continue;
                    seen.add(k);
                    ordered.push(r);
                  }
                  const epCountByCap = new Map<string, number>();
                  for (const r of ordered) {
                    epCountByCap.set(r.capability, (epCountByCap.get(r.capability) ?? 0) + 1);
                  }
                  for (const r of ordered) {
                    const multiEp = (epCountByCap.get(r.capability) ?? 0) > 1;
                    visibleReadings.push({
                      key: `${r.capability}:${r.endpoint ?? "null"}`,
                      label: capLabel(r.capability, r.endpoint, multiEp),
                      r,
                    });
                  }
                }

                return (
                  <div className="plc-sample-row" key={dev.device} data-device-id={dev.device}>
                    <div>
                      <a
                        className="plc-device-title"
                        href={deviceHash(dev.device, view, true)}
                        onClick={onClose}
                      >
                        {hasSupportedClimate && !hasSupportedHost ? (
                          <PlaceIcon name="climate" size={15} />
                        ) : (
                          <Swatch color={seriesColorForDevice(dev.device)} />
                        )}
                        <span>
                          {name}
                          {dev.retired ? " · retired" : ""}
                        </span>
                        <PlaceIcon name="next" size={14} />
                      </a>
                      {isOfflineNow && (
                        <div className="plc-sample-meta">
                          <StatusBadge
                            tone="crit"
                            label={offlineAt !== null ? `Offline now · last report ${formatClock(offlineAt)}` : "Offline now"}
                          />
                        </div>
                      )}
                      {dev.inside === false && (
                        <div className="plc-sample-meta">{POINT_NON_READING_LABELS.outside}</div>
                      )}
                      {dev.inside === null && (
                        <div className="plc-sample-meta">{POINT_NON_READING_LABELS.unknown}</div>
                      )}
                      {dev.inside === true &&
                        focusReadings.length > 0 &&
                        focusReadings.every((r) => r.reason === "missing") && (
                          <StatusBadge tone="warn" label={POINT_NON_READING_LABELS.missing} />
                        )}
                    </div>
                    <div className="plc-sample-values">
                      {dev.inside === false ? (
                        <div className="plc-sample-cell">
                          <small>{focusMetric}</small>
                          <b className="num">—</b>
                          <div className="plc-sample-meta">{POINT_NON_READING_LABELS.outside}</div>
                        </div>
                      ) : dev.inside === null ? (
                        <div className="plc-sample-cell">
                          <small>{focusMetric}</small>
                          <b className="num">—</b>
                          <div className="plc-sample-meta">{POINT_NON_READING_LABELS.unknown}</div>
                        </div>
                      ) : visibleReadings.length > 0 ? (
                        visibleReadings.map(({ key, label, r }) => renderReadingCell(dev.device, label, r, key))
                      ) : (
                        <div className="plc-sample-cell">
                          <small className="quiet">No readable measurements</small>
                        </div>
                      )}
                    </div>
                  </div>
                );
              })}
            </div>
          </>
        )}
      </div>
    </PlaceModal>
  );
}
