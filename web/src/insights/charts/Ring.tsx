// Asset allocation donut ring with interactive arcs and legend buttons (Wealth).

import { useState } from "react";
import { centsToPlotNumber, formatMoney, formatShare, parseMoneyCents, spokenText } from "../money";
import { seriesColor, Swatch } from "../ui";

export interface AllocationSlice {
  class: string;
  name: string;
  slot: number;
  value: string;
  share: string | null;
}

export function Ring({
  slices,
  ccy,
  hide,
  onSelect,
}: {
  slices: readonly AllocationSlice[];
  ccy: string;
  hide: boolean;
  onSelect: (index: number) => void;
}) {
  const [active, setActive] = useState<number | null>(null);

  if (slices.length === 0) return null;

  const numericValues = slices.map((s) => {
    const c = parseMoneyCents(s.value);
    return c && c > 0n ? centsToPlotNumber(c) : 0;
  });
  const total = numericValues.reduce((a, b) => a + b, 0);
  if (total <= 0) return null;

  let angle = 0;
  const arcs = slices.map((slice, idx) => {
    const len = (numericValues[idx]! / total) * 100;
    const offset = angle;
    angle += len;
    return { slice, idx, len, offset, color: seriesColor(slice.slot) };
  });

  const centerSlice = slices[active ?? 0]!;
  const centerShare = formatShare(centerSlice.share, hide);

  return (
    <div className="ins-alloc">
      <svg
        className="ins-ring"
        viewBox="0 0 180 180"
        role="img"
        aria-label={spokenText(
          `Asset allocation. ${slices.map((s) => `${s.name} ${formatShare(s.share, hide)}`).join(", ")}.`,
        )}
      >
        {arcs.map((a) => (
          <circle
            key={a.slice.class}
            cx="90"
            cy="90"
            r="73"
            fill="none"
            stroke={a.color}
            strokeWidth="23"
            pathLength={100}
            strokeDasharray={`${Math.max(0, a.len - 0.55)} 100`}
            strokeDashoffset={-a.offset}
            transform="rotate(-90 90 90)"
            opacity={active === null || active === a.idx ? 1 : 0.36}
            onPointerEnter={() => setActive(a.idx)}
            onPointerLeave={() => setActive(null)}
            onClick={() => onSelect(a.idx)}
          />
        ))}
        <text x="90" y="86" textAnchor="middle" fill="var(--text)" className="ins-ring-pct">
          {centerShare}
        </text>
        <text x="90" y="108" textAnchor="middle" fill="var(--muted)" className="ins-ring-name">
          {centerSlice.name}
        </text>
      </svg>
      <div className="ins-arcs">
        {slices.map((slice, idx) => {
          const valText = formatMoney(slice.value, ccy, { hide });
          const shareText = formatShare(slice.share, hide);
          return (
            <button
              key={slice.class}
              type="button"
              className={active === idx ? "ins-lit" : undefined}
              aria-label={spokenText(`${slice.name} · ${valText} · ${shareText}, view holdings`)}
              onPointerEnter={() => setActive(idx)}
              onPointerLeave={() => setActive(null)}
              onFocus={() => setActive(idx)}
              onBlur={() => setActive(null)}
              onClick={() => onSelect(idx)}
            >
              <span className="ins-inline">
                <Swatch color={seriesColor(slice.slot)} />
                <span>{slice.name}</span>
              </span>
              <span className="num ins-right">{valText}</span>
              <span className="ins-right quiet">{shareText}</span>
            </button>
          );
        })}
      </div>
    </div>
  );
}
