// Compact sparkline / mini bar chart for Today tiles. Breaks at null gaps and includes 0 baseline for bars.

import { useId } from "react";

export function Spark({
  values,
  label = "Trend",
  color = "var(--s1)",
  bars = false,
  hide = false,
}: {
  values: readonly (number | null)[];
  label?: string;
  color?: string;
  bars?: boolean;
  hide?: boolean;
}) {
  const uid = useId().replace(/[^a-zA-Z0-9_-]/g, "");
  const clean = values.filter((v): v is number => v !== null && Number.isFinite(v));
  if (clean.length === 0) return null;

  const w = 300;
  const h = 36;
  // Bar sparklines always include 0 in [low, high] so all-negative bars never drop their zero baseline (Finding #12).
  const low = bars ? Math.min(0, ...clean) : Math.min(...clean);
  const high = bars ? Math.max(0, ...clean) : Math.max(...clean);
  const span = high - low || 1;
  const y = (v: number) => h - 2 - ((v - low) / span) * (h - 5);

  const holes: { x: number; width: number }[] = [];
  const barRects: { x: number; width: number; y: number; height: number; opacity: number }[] = [];
  const linePaths: string[] = [];
  const fillPaths: string[] = [];

  if (bars) {
    const step = w / values.length;
    for (let k = 0; k < values.length; k++) {
      const v = values[k] ?? null;
      if (v === null) {
        holes.push({ x: k * step, width: Math.max(2, step * 0.85) });
      } else {
        const y0 = y(0);
        const yv = y(v);
        barRects.push({
          x: k * step,
          width: Math.max(1.5, step * 0.72),
          y: Math.min(yv, y0),
          height: Math.max(1, Math.abs(yv - y0)),
          opacity: k === values.length - 1 ? 0.55 : 0.85,
        });
      }
    }
  } else {
    let segment = "";
    let segStartX = 0;
    const denom = Math.max(1, values.length - 1);
    for (let k = 0; k < values.length; k++) {
      const v = values[k] ?? null;
      if (v === null) {
        holes.push({
          x: Math.max(0, (k - 0.5) * (w / denom)),
          width: Math.max(3, w / denom),
        });
        continue;
      }
      const x = (w * k) / denom;
      if (!segment) segStartX = x;
      segment += `${segment ? "L" : "M"}${x.toFixed(1)},${y(v).toFixed(1)}`;
      if (values[k + 1] === null || values[k + 1] === undefined) {
        linePaths.push(segment);
        fillPaths.push(`${segment}L${x.toFixed(1)},${h}H${segStartX.toFixed(1)}Z`);
        segment = "";
      }
    }
  }

  const missingCount = values.length - clean.length;
  const accessibleSummary = hide
    ? `${label}: amounts hidden`
    : `${label}: ${clean.length} recorded ${clean.length === 1 ? "point" : "points"}${missingCount > 0 ? `, ${missingCount} missing` : ""}`;

  return (
    <div className="ins-mini" data-hidden-amounts={hide ? "1" : undefined}>
      <svg viewBox={`0 0 ${w} ${h}`} preserveAspectRatio="none" role="img" aria-label={accessibleSummary}>
        <defs>
          <pattern
            id={`ins-gap-${uid}`}
            width="5"
            height="5"
            patternUnits="userSpaceOnUse"
            patternTransform="rotate(40)"
          >
            <path d="M0 0V5" stroke="var(--muted)" strokeOpacity="0.38" strokeWidth="2" />
          </pattern>
          <linearGradient id={`ins-grad-${uid}`} x2="0" y2="1">
            <stop stopColor={color} stopOpacity="0.23" />
            <stop offset="1" stopColor={color} stopOpacity="0.015" />
          </linearGradient>
        </defs>
        {holes.map((hole, i) => (
          <rect key={i} x={hole.x} y={1} width={hole.width} height={h - 2} fill={`url(#ins-gap-${uid})`} />
        ))}
        {bars
          ? barRects.map((r, i) => (
              <rect
                key={i}
                x={r.x}
                y={r.y}
                width={r.width}
                height={r.height}
                rx={1.5}
                fill={color}
                opacity={r.opacity}
              />
            ))
          : (
              <>
                {fillPaths.map((d, i) => (
                  <path key={`f${i}`} d={d} fill={`url(#ins-grad-${uid})`} />
                ))}
                {linePaths.map((d, i) => (
                  <path
                    key={`l${i}`}
                    d={d}
                    fill="none"
                    stroke={color}
                    strokeWidth="2"
                    vectorEffect="non-scaling-stroke"
                    strokeLinecap="round"
                    strokeLinejoin="round"
                  />
                ))}
              </>
            )}
      </svg>
    </div>
  );
}
