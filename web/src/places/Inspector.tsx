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
  onUnauthorized: () => void;
  onClose: () => void;
}) {
  const moments = useMemo(() => buildMoments(now, hours), [now, hours]);
  const initialIndex = useMemo(() => {
    const exactIdx = moments.indexOf(initialAt);
    if (exactIdx >= 0) return exactIdx;
    // Closest slider index for fallback when stepping from an off-grid peak/bucket time.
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

  const isInitiallyOffGrid = !moments.includes(initialAt);
  const [sliderIdx, setSliderIdx] = useState(initialIndex);
  const [exactOverrideAt, setExactOverrideAt] = useState<number | null>(
    isInitiallyOffGrid ? initialAt : null,
  );
  const [focusMetric, setFocusMetric] = useState<FocusMetric>(initialMetric ?? view.metric);

  const [gridMoments, setGridMoments] = useState<PlacePointMoment[] | null>(null);
  const [extraMoment, setExtraMoment] = useState<PlacePointMoment | null>(null);
  const [error, setError] = useState("");
  const sliderRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    sliderRef.current?.focus({ preventScroll: true });
  }, []);

  // Fetch all 25 (or 13) slider moments in ONE strictly ascending C2 point-mode request.
  useEffect(() => {
    const controller = new AbortController();
    setError("");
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
        if (!controller.signal.aborted) setGridMoments(res.moments);
      })
      .catch((e) => {
        if (controller.signal.aborted) return;
        if (e instanceof ApiError && e.status === 401) onUnauthorized();
        else setError(e instanceof Error ? e.message : "Could not load readings for this moment.");
      });
    return () => controller.abort();
  }, [token, place.path, moments, onUnauthorized]);

  // If opened from a peak or off-grid bucket end, issue a single exact point-mode request.
  useEffect(() => {
    if (exactOverrideAt === null) {
      setExtraMoment(null);
      return;
    }
    const controller = new AbortController();
    api
      .placeTelemetryPoints(
        token,
        {
          place: place.path,
          capabilities: POINT_CAPABILITIES,
          ratios: POINT_RATIOS,
          at: [exactOverrideAt],
          max_age_ms: DEFAULT_MAX_AGE_MS,
        },
        controller.signal,
      )
      .then((res) => {
        if (controller.signal.aborted) return;
        const found = res.moments.find((m) => m.at === exactOverrideAt) ?? res.moments[0] ?? null;
        setExtraMoment(found);
      })
      .catch((e) => {
        if (controller.signal.aborted) return;
        if (e instanceof ApiError && e.status === 401) onUnauthorized();
        else setError(e instanceof Error ? e.message : "Could not load reading for this peak.");
      });
    return () => controller.abort();
  }, [token, place.path, exactOverrideAt, onUnauthorized]);

  const matchedGrid = useMemo(
    () => (gridMoments ? matchMomentsByTimestamp(moments, gridMoments) : []),
    [moments, gridMoments],
  );

  const activeAt = exactOverrideAt ?? moments[sliderIdx] ?? now;
  const activeMoment: PlacePointMoment | undefined =
    exactOverrideAt !== null ? (extraMoment ?? undefined) : matchedGrid[sliderIdx];

  const deviceById = useMemo(() => new Map(devices.map((d) => [d.id, d])), [devices]);

  const stepBy = (delta: number) => {
    setExactOverrideAt(null);
    setSliderIdx((idx) => Math.max(0, Math.min(moments.length - 1, idx + delta)));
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
    }
    return parts.join(" · ");
  }, [metricSummary, focusMetric]);

  const stepLabel = hours === 1 ? "Every 5 minutes" : "Every hour";

  const renderReadingCell = (devId: number, label: string, r: PlacePointReading) => {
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
        <div className="plc-sample-cell" key={`${r.capability}-${r.endpoint ?? "null"}`}>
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
      <div className="plc-sample-cell" key={`${r.capability}-${r.endpoint ?? "null"}`}>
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
          </p>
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
        </div>

        <div className="plc-scrub">
          <div className="plc-between">
            <button
              type="button"
              className="button"
              aria-label="Earlier moment"
              disabled={exactOverrideAt === null && sliderIdx <= 0}
              onClick={() => stepBy(-1)}
            >
              <PlaceIcon name="next" size={16} className="plc-prev-icon" />
            </button>
            <div>
              <strong id="plc-moment-time" aria-live="polite">
                {formatDayClock(activeAt)}
              </strong>
              <div className="quiet small" id="plc-moment-coverage">
                {coverageText}
              </div>
            </div>
            <button
              type="button"
              className="button"
              aria-label="Later moment"
              disabled={exactOverrideAt === null && sliderIdx >= moments.length - 1}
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
            value={sliderIdx}
            aria-valuetext={`${formatDayClock(activeAt)}${coverageText ? ` · ${coverageText}` : ""}`}
            onChange={(e) => {
              setExactOverrideAt(null);
              setSliderIdx(Number(e.target.value));
            }}
            onKeyDown={(e) => {
              if (e.key === "Home") {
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
            <small className="quiet">{stepLabel}</small>
            <small className="quiet">{formatDayClock(moments[moments.length - 1]!)}</small>
          </div>
        </div>

        <p className="plc-sample-rule">Each device&apos;s last reading at or before this moment.</p>

        {error ? (
          <p className="plc-err" role="alert">
            {error}
          </p>
        ) : !activeMoment ? (
          <p className="quiet small">Loading readings…</p>
        ) : activeMoment.devices.length === 0 ? (
          <p className="quiet small">No devices recorded in this place during this window.</p>
        ) : (
          <div className="plc-sample-rows" role="region" aria-label="Device readings at selected moment">
            {activeMoment.devices.map((dev) => {
              const info = deviceById.get(dev.device);
              const name = info?.name ?? `Device #${dev.device}`;
              const focusReadings = dev.readings.filter((r) => r.capability === focusCapability);

              // Group secondary readings cleanly: if device is inside, show its supported metrics plus
              // the focus metric (so unsupported focus metric like CPU on Daikin remote is explicitly visible!).
              const hostReadings = dev.readings.filter(
                (r) =>
                  r.capability === HOST_METRIC_SPECS.CPU.capability ||
                  r.capability === HOST_METRIC_SPECS.RAM.capability ||
                  r.capability === HOST_METRIC_SPECS.Disk.capability,
              );
              const climateReadings = dev.readings.filter(
                (r) =>
                  r.capability === CLIMATE_METRIC_SPECS.temperature.capability ||
                  r.capability === CLIMATE_METRIC_SPECS.humidity.capability,
              );

              const hasSupportedHost = hostReadings.some((r) => r.reason !== "unsupported");
              const hasSupportedClimate = climateReadings.some((r) => r.reason !== "unsupported");

              const visibleReadings: { label: string; r: PlacePointReading }[] = [];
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

              if (dev.inside === true) {
                const chosen = hasSupportedHost
                  ? [
                      ...hostReadings,
                      ...(hasSupportedClimate ? climateReadings.filter((r) => r.reason !== "unsupported") : []),
                    ]
                  : hasSupportedClimate
                    ? [
                        ...(focusReadings.some((r) => r.reason === "unsupported") ? focusReadings : []),
                        ...climateReadings.filter((r) => r.reason !== "unsupported"),
                      ]
                    : focusReadings.length > 0
                      ? focusReadings
                      : dev.readings.slice(0, 3);

                const epCountByCap = new Map<string, number>();
                for (const r of chosen) {
                  epCountByCap.set(r.capability, (epCountByCap.get(r.capability) ?? 0) + 1);
                }
                for (const r of chosen) {
                  const multiEp = (epCountByCap.get(r.capability) ?? 0) > 1;
                  visibleReadings.push({ label: capLabel(r.capability, r.endpoint, multiEp), r });
                }
              }

              return (
                <div className="plc-sample-row" key={dev.device} data-device-id={dev.device}>
                  <div>
                    <a
                      className="plc-device-title"
                      href={deviceHash(dev.device, view)}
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
                      visibleReadings.map(({ label, r }) => renderReadingCell(dev.device, label, r))
                    ) : (
                      <div className="plc-sample-cell">
                        <small>{focusMetric}</small>
                        <b className="num">—</b>
                        <div className="plc-sample-meta">{POINT_NON_READING_LABELS.missing}</div>
                      </div>
                    )}
                  </div>
                </div>
              );
            })}
          </div>
        )}
      </div>
    </PlaceModal>
  );
}
