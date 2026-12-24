import { type KeyboardEvent, type PointerEvent, useMemo, useRef, useState } from "react";
import type { Point, Telemetry } from "./api";
import { type XY, alignedAxis, area, curve, extent, nearest, segments, timeTicks } from "./chart";
import { dayAndTime, fixed, time, timeWithSeconds } from "./format";
import { useWidth } from "./hooks";
import { CAP } from "./model";

const MARGIN = { top: 22, right: 44, bottom: 28, left: 44 };

interface Props {
  data: Telemetry | undefined;
  /** Nothing has loaded for this range yet. */
  loading: boolean;
  /** Shown in the accessible name: "last hour". */
  rangeName: string;
  /** Changes when the range does, so the curves draw in again. */
  rangeKey: string;
  /** The readings are current: mark the newest point. */
  live: boolean;
}

function pointsOf(data: Telemetry | undefined, capability: string): Point[] {
  return data?.series.find((series) => series.capability === capability)?.points ?? [];
}

export function ClimateChart({ data, loading, rangeName, rangeKey, live }: Props) {
  const frame = useRef<HTMLDivElement>(null);
  const width = useWidth(frame);
  const height = width > 0 && width < 520 ? 240 : 320;
  const [cursor, setCursor] = useState<number | null>(null);

  const temperature = pointsOf(data, CAP.temperature);
  const humidity = pointsOf(data, CAP.humidity);
  const pressure = pointsOf(data, CAP.pressure);

  const plot = useMemo(() => {
    if (!data || width === 0) return null;
    const left = MARGIN.left;
    const right = width - MARGIN.right;
    const top = MARGIN.top;
    const bottom = height - MARGIN.bottom;
    const x = (t: number) => left + ((t - data.from) / (data.to - data.from)) * (right - left);
    const temperatureRange = extent(temperature) ?? [26, 28];
    const humidityRange = extent(humidity) ?? [50, 60];
    // At least 0.5 °C and 2 % per gridline: a quiet room draws a quiet line.
    const tAxis = alignedAxis(temperatureRange[0], temperatureRange[1], 0.5);
    const hAxis = alignedAxis(humidityRange[0], humidityRange[1], 2);
    const y = (axis: typeof tAxis) => (v: number) =>
      bottom - ((v - axis.lo) / (axis.hi - axis.lo)) * (bottom - top);
    const yT = y(tAxis);
    const yH = y(hAxis);
    const paths = (points: Point[], scale: (v: number) => number) =>
      segments(points, data.bucket_ms).map((run) => {
        const xy: XY[] = run.map((p) => [x(p.t), scale(p.v)]);
        return { line: curve(xy), fill: area(xy, bottom), single: xy.length === 1 ? xy[0]! : null };
      });
    return {
      left,
      right,
      top,
      bottom,
      x,
      yT,
      yH,
      tAxis,
      hAxis,
      gridY: tAxis.ticks.map(yT),
      times: timeTicks(data.from, data.to, right - left),
      temperature: paths(temperature, yT),
      humidity: paths(humidity, yH),
    };
  }, [data, width, height, temperature, humidity]);

  const empty = !!data && temperature.length === 0 && humidity.length === 0;
  const reach = data ? Math.max(data.bucket_ms * 1.5, 15_000) : 0;
  const at = cursor === null ? null : {
    t: nearest(temperature, cursor, reach),
    h: nearest(humidity, cursor, reach),
    p: nearest(pressure, cursor, reach),
  };
  const shown = at && (at.t ?? at.h);

  const move = (event: PointerEvent<SVGRectElement>) => {
    if (!plot || !data) return;
    const box = event.currentTarget.getBoundingClientRect();
    const ratio = Math.min(1, Math.max(0, (event.clientX - box.left) / box.width));
    setCursor(data.from + ratio * (data.to - data.from));
  };

  // Arrow keys walk the crosshair along the readings, for people not using a pointer.
  const key = (event: KeyboardEvent<HTMLDivElement>) => {
    const line = temperature.length ? temperature : humidity;
    if (!line.length) return;
    if (event.key === "Escape") return setCursor(null);
    const step = event.key === "ArrowLeft" ? -1 : event.key === "ArrowRight" ? 1 : 0;
    if (!step) return;
    event.preventDefault();
    const current = cursor === null ? line.length : line.findIndex((p) => p === nearest(line, cursor, Infinity));
    const next = Math.min(line.length - 1, Math.max(0, current + step));
    setCursor(line[next]!.t);
  };

  const latestT = temperature[temperature.length - 1];
  const latestH = humidity[humidity.length - 1];
  const label =
    `Temperature and humidity, ${rangeName}.` +
    (latestT ? ` Temperature ${fixed(latestT.v)} degrees Celsius.` : "") +
    (latestH ? ` Humidity ${fixed(latestH.v)} percent.` : "") +
    " Use the left and right arrow keys to read values.";
  const precise = data ? data.to - data.from <= 20 * 60_000 : false;

  return (
    <div
      className="chart"
      ref={frame}
      style={{ height }}
      tabIndex={0}
      role="group"
      aria-label={label}
      onKeyDown={key}
      onBlur={() => setCursor(null)}
    >
      {loading && <div className="chart-skeleton" aria-hidden="true" />}
      {plot && data && (
        <svg width={width} height={height} aria-hidden="true">
          <defs>
            <linearGradient id="fill-temperature" x1="0" y1="0" x2="0" y2="1">
              <stop offset="0" className="stop-temperature" stopOpacity="0.26" />
              <stop offset="1" className="stop-temperature" stopOpacity="0" />
            </linearGradient>
            <clipPath id="plot-area">
              <rect x={plot.left} y={plot.top - 4} width={plot.right - plot.left} height={plot.bottom - plot.top + 4} />
            </clipPath>
          </defs>

          {plot.gridY.map((y, i) => (
            <line key={i} className={i === 0 ? "grid grid-base" : "grid"} x1={plot.left} x2={plot.right} y1={y} y2={y} />
          ))}
          {!empty && (
            <>
              <text className="tick tick-temperature axis-unit" x={plot.left - 8} y={plot.top - 12} textAnchor="end">
                °C
              </text>
              <text className="tick tick-humidity axis-unit" x={plot.right + 8} y={plot.top - 12}>
                % RH
              </text>
            </>
          )}
          {!empty &&
            plot.tAxis.ticks.map((tick, i) => (
              <text key={tick} className="tick tick-temperature" x={plot.left - 8} y={plot.gridY[i]} dy="0.32em" textAnchor="end">
                {tick.toFixed(plot.tAxis.step < 1 ? 1 : 0)}
              </text>
            ))}
          {!empty &&
            plot.hAxis.ticks.map((tick, i) => (
              <text key={tick} className="tick tick-humidity" x={plot.right + 8} y={plot.gridY[i]} dy="0.32em">
                {tick.toFixed(plot.hAxis.step < 1 ? 1 : 0)}
              </text>
            ))}
          {plot.times.map((t, i) => (
            <g key={t}>
              <line className="grid-time" x1={plot.x(t)} x2={plot.x(t)} y1={plot.bottom} y2={plot.bottom + 4} />
              <text className="tick" x={plot.x(t)} y={plot.bottom + 18} textAnchor="middle">
                {data.to - data.from >= 6 * 3_600_000 &&
                (i === 0 || new Date(plot.times[i - 1]!).getDate() !== new Date(t).getDate())
                  ? dayAndTime(t)
                  : time(t)}
              </text>
            </g>
          ))}

          <g key={rangeKey} className="curves" clipPath="url(#plot-area)">
            {plot.humidity.map((run, i) => (
              <g key={`h${i}`}>
                <path d={run.line} className="line line-humidity" />
                {run.single && <circle cx={run.single[0]} cy={run.single[1]} r="2" className="dot-humidity" />}
              </g>
            ))}
            {plot.temperature.map((run, i) => (
              <g key={`t${i}`}>
                <path d={run.fill} fill="url(#fill-temperature)" />
                <path d={run.line} className="line line-temperature" />
                {run.single && <circle cx={run.single[0]} cy={run.single[1]} r="2" className="dot-temperature" />}
              </g>
            ))}
          </g>

          {live && !shown && latestH && (
            <circle className="now now-humidity" cx={plot.x(latestH.t)} cy={plot.yH(latestH.v)} r="3" />
          )}
          {live && !shown && latestT && (
            <circle className="now now-temperature" cx={plot.x(latestT.t)} cy={plot.yT(latestT.v)} r="3" />
          )}

          {shown && (
            <g>
              <line className="crosshair" x1={plot.x(shown.t)} x2={plot.x(shown.t)} y1={plot.top} y2={plot.bottom} />
              {at.h && <circle className="marker dot-humidity" cx={plot.x(at.h.t)} cy={plot.yH(at.h.v)} r="4" />}
              {at.t && <circle className="marker dot-temperature" cx={plot.x(at.t.t)} cy={plot.yT(at.t.v)} r="4" />}
            </g>
          )}

          <rect
            className="hit"
            x={plot.left}
            y={plot.top}
            width={Math.max(0, plot.right - plot.left)}
            height={Math.max(0, plot.bottom - plot.top)}
            onPointerMove={move}
            onPointerDown={move}
            onPointerLeave={() => setCursor(null)}
          />
        </svg>
      )}

      {plot && data && shown && at && (
        <div
          className={`tooltip ${plot.x(shown.t) > width * 0.58 ? "tooltip-left" : ""}`}
          style={{ left: plot.x(shown.t) }}
          role="status"
        >
          <div className="tooltip-time">
            {(precise ? timeWithSeconds : time)(shown.t - data.bucket_ms / 2)}–{(precise ? timeWithSeconds : time)(shown.t + data.bucket_ms / 2)}
          </div>
          <div className="tooltip-row">
            <span className="swatch swatch-temperature" />
            <span>Temperature</span>
            <b>{fixed(at.t?.v)} °C</b>
          </div>
          <div className="tooltip-row">
            <span className="swatch swatch-humidity" />
            <span>Humidity</span>
            <b>{fixed(at.h?.v)}%</b>
          </div>
          {at.p && (
            <div className="tooltip-row tooltip-quiet">
              <span className="swatch swatch-pressure" />
              <span>Pressure</span>
              <b>{fixed(at.p.v)} hPa</b>
            </div>
          )}
          <div className="tooltip-note">Interval averages</div>
        </div>
      )}

      {empty && (
        <div className="chart-empty">
          <p>No readings in this range.</p>
          <p className="quiet">Try a longer time range.</p>
        </div>
      )}
    </div>
  );
}

/** A slim line for a third quantity that does not need an axis of its own. */
export function Sparkline({ points, from, to, bucketMs, inspect }: {
  points: Point[];
  from: number;
  to: number;
  bucketMs: number;
  inspect?: (point: Point | null) => void;
}) {
  const frame = useRef<HTMLDivElement>(null);
  const width = useWidth(frame);
  const height = inspect ? 56 : 34;
  const [cursor, setCursor] = useState<Point | null>(null);
  const x = (t: number) => ((t - from) / (to - from)) * width;
  const select = (point: Point | null) => {
    setCursor(point);
    inspect?.(point);
  };
  const range = extent(points);
  let paths: string[] = [];
  let y = (_: number) => 0;
  if (range && width > 0) {
    const pad = Math.max(0.4, (range[1] - range[0]) * 0.2);
    const lo = range[0] - pad;
    const hi = range[1] + pad;
    y = (v) => height - 3 - ((v - lo) / (hi - lo)) * (height - 6);
    paths = segments(points, bucketMs).map((run) => {
      const path = curve(run.map((p) => [x(p.t), y(p.v)]));
      return run.length === 1 ? path + "h0.1" : path;
    });
  }
  return (
    <div className="sparkline" ref={frame} aria-hidden="true">
      <svg
        width={width}
        height={height}
        onPointerMove={inspect && ((event) => {
          const offset = event.clientX - event.currentTarget.getBoundingClientRect().left;
          select(nearest(points, from + (offset / width) * (to - from), bucketMs * 1.5));
        })}
        onPointerLeave={inspect && (() => select(null))}
      >
        {inspect && points.map((p) => p.max > p.min && (
          <line key={p.t} x1={x(p.t)} x2={x(p.t)} y1={y(p.min)} y2={y(p.max)} className="spread" />
        ))}
        {cursor && <circle cx={x(cursor.t)} cy={y(cursor.v)} r="3" fill="currentColor" />}
        {paths.map((d, i) => (
          <path key={i} d={d} className="line line-pressure" />
        ))}
      </svg>
    </div>
  );
}
