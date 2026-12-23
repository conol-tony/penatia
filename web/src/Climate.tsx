import type { Endpoint, Point, Telemetry } from "./api";
import { ClimateChart, Sparkline } from "./ClimateChart";
import { ago, fixed } from "./format";
import { CAP, asNumber, findCapability } from "./model";

export const RANGES = [
  { key: "15m", label: "15 min", name: "last 15 minutes", ms: 15 * 60_000, buckets: 90 },
  { key: "1h", label: "1 hour", name: "last hour", ms: 60 * 60_000, buckets: 120 },
  { key: "6h", label: "6 hours", name: "last 6 hours", ms: 6 * 60 * 60_000, buckets: 180 },
  { key: "24h", label: "24 hours", name: "last 24 hours", ms: 24 * 60 * 60_000, buckets: 240 },
] as const;

export type Range = (typeof RANGES)[number];

interface Props {
  sensor: Endpoint;
  telemetry: Telemetry | undefined;
  telemetryFailed: boolean;
  range: Range;
  onRange: (range: Range) => void;
  now: number;
  /** The device and gateway are online. */
  live: boolean;
}

function spread(points: Point[]): { low: number; high: number } | null {
  if (!points.length) return null;
  return {
    low: Math.min(...points.map((p) => p.min)),
    high: Math.max(...points.map((p) => p.max)),
  };
}

function Readout(props: {
  tone: "temperature" | "humidity";
  label: string;
  value: number | null;
  unit: string;
  points: Point[];
  loading: boolean;
}) {
  const range = spread(props.points);
  return (
    <div className={`readout readout-${props.tone}`}>
      <div className="readout-label">
        <span className={`swatch swatch-${props.tone}`} />
        {props.label}
      </div>
      <div className="readout-value">
        {props.loading ? <span className="skeleton skeleton-number" /> : <span className="num">{fixed(props.value)}</span>}
        <span className="readout-unit">{props.unit}</span>
      </div>
      <div className="readout-range figures">
        {range ? `${fixed(range.low)} to ${fixed(range.high)} in range` : "\u00a0"}
      </div>
    </div>
  );
}

export function Climate({ sensor, telemetry, telemetryFailed, range, onRange, now, live }: Props) {
  const temperature = findCapability(sensor, CAP.temperature);
  const humidity = findCapability(sensor, CAP.humidity);
  const pressure = findCapability(sensor, CAP.pressure);
  const points = (id: string) => telemetry?.series.find((s) => s.capability === id)?.points ?? [];
  const pressurePoints = points(CAP.pressure);
  const pressureRange = spread(pressurePoints);
  const readAt = temperature?.reported_at ?? null;
  const loading = sensor === undefined;

  return (
    <section className="panel climate" aria-labelledby="climate-title">
      <header className="panel-head">
        <div>
          <h2 id="climate-title">Room climate</h2>
          <p className="quiet">
            <span className="tag tag-reported">Measured</span>
            {sensor.label}
            {readAt ? `, read ${ago(readAt, now)}` : ""}
          </p>
        </div>
        <RangeTabs range={range} onRange={onRange} />
      </header>

      <div className="readouts">
        <Readout
          tone="temperature"
          label="Temperature"
          value={asNumber(temperature?.value)}
          unit="°C"
          points={points(CAP.temperature)}
          loading={loading}
        />
        <Readout
          tone="humidity"
          label="Humidity"
          value={asNumber(humidity?.value)}
          unit="%"
          points={points(CAP.humidity)}
          loading={loading}
        />
      </div>

      <ClimateChart
        data={telemetry}
        loading={telemetry === undefined && !telemetryFailed}
        rangeName={range.name}
        rangeKey={range.key}
        live={live}
      />
      {telemetry === undefined && telemetryFailed && (
        <p className="notice notice-inline" role="status">
          The history could not be loaded. Trying again.
        </p>
      )}

      <div className="pressure">
        <div className="pressure-label">
          <span className="swatch swatch-pressure" />
          Pressure
        </div>
        {telemetry ? (
          <Sparkline points={pressurePoints} from={telemetry.from} to={telemetry.to} bucketMs={telemetry.bucket_ms} />
        ) : (
          <div className="sparkline" />
        )}
        <div className="pressure-value">
          <span className="num">{fixed(asNumber(pressure?.value))}</span> hPa
          {pressureRange && (
            <span className="quiet figures">
              {" "}
              {fixed(pressureRange.low)} to {fixed(pressureRange.high)}
            </span>
          )}
        </div>
      </div>
    </section>
  );
}

export function RangeTabs({ range, onRange }: Pick<Props, "range" | "onRange">) {
  return (
    <div className="tabs" role="group" aria-label="Time range">
      {RANGES.map((option) => (
        <button
          key={option.key}
          type="button"
          className="tab"
          aria-pressed={option.key === range.key}
          onClick={() => onRange(option)}
        >
          {option.label}
        </button>
      ))}
    </div>
  );
}
