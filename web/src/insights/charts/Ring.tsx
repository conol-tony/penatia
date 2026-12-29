// Asset allocation donut ring with single-tab-stop keyboard model, readout and table (Wealth).

import { useRef, useState } from "react";
import { centsToPlotNumber, formatMoney, formatShare, parseMoneyCents, spokenText } from "../money";
import { seriesColor, Swatch, TableDisclosure } from "../ui";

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
  /** Receives the asset class, which stays the same when the list is reordered or shortened. */
  onSelect: (assetClass: string) => void;
}) {
  // Slices are remembered by asset class, never by position: a new report can reorder or shorten the list.
  const [activeClass, setActiveClass] = useState<string | null>(null);
  // The slice last reached by keyboard or opened. Focus coming back from the details dialog lands on it again.
  const lastRef = useRef<string | null>(null);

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

  const indexOfClass = (assetClass: string | null) => slices.findIndex((s) => s.class === assetClass);
  const found = indexOfClass(activeClass);
  const active = found >= 0 ? found : null;
  const lastIndex = () => Math.max(0, indexOfClass(lastRef.current));
  const centerSlice = slices[active ?? 0]!;
  const centerShare = formatShare(centerSlice.share, hide);

  const summaryLabel = spokenText(
    `Asset allocation. ${slices
      .map((s) => `${s.name} ${formatMoney(s.value, ccy, { hide })} (${formatShare(s.share, hide)})`)
      .join(", ")}. Use arrow keys, Home or End to inspect slices, Enter to open holdings.`,
  );

  return (
    <div>
      <div className="ins-alloc">
        <svg
          className="ins-ring"
          viewBox="0 0 180 180"
          tabIndex={0}
          role="application"
          aria-label={summaryLabel}
          onFocus={() => {
            if (active === null) setActiveClass(slices[lastIndex()]!.class);
          }}
          onBlur={() => setActiveClass(null)}
          onKeyDown={(e) => {
            const n = slices.length;
            const cur = active ?? lastIndex();
            const moveTo = (idx: number) => {
              lastRef.current = slices[idx]!.class;
              setActiveClass(lastRef.current);
            };
            if (e.key === "ArrowRight" || e.key === "ArrowDown") {
              e.preventDefault();
              moveTo((cur + 1) % n);
            } else if (e.key === "ArrowLeft" || e.key === "ArrowUp") {
              e.preventDefault();
              moveTo((cur - 1 + n) % n);
            } else if (e.key === "Home") {
              e.preventDefault();
              moveTo(0);
            } else if (e.key === "End") {
              e.preventDefault();
              moveTo(n - 1);
            } else if (e.key === "Enter" || e.key === " ") {
              e.preventDefault();
              lastRef.current = slices[cur]!.class;
              onSelect(lastRef.current);
            } else if (e.key === "Escape") {
              e.preventDefault();
              setActiveClass(null);
            }
          }}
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
              onPointerEnter={() => setActiveClass(a.slice.class)}
              onPointerLeave={() => setActiveClass(null)}
              onClick={() => {
                lastRef.current = a.slice.class;
                onSelect(a.slice.class);
              }}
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
                tabIndex={-1}
                className={active === idx ? "ins-lit" : undefined}
                aria-label={spokenText(`${slice.name} · ${valText} · ${shareText}, view holdings`)}
                onPointerEnter={() => setActiveClass(slice.class)}
                onPointerLeave={() => setActiveClass(null)}
                onClick={() => onSelect(slice.class)}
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

      {active !== null ? (
        <div className="visually-hidden" role="status" aria-live="polite">
          {spokenText(
            `${centerSlice.name}: ${formatMoney(centerSlice.value, ccy, { hide })}, ${centerShare}. Press Enter to view holdings.`,
          )}
        </div>
      ) : null}

      <TableDisclosure name="Asset allocation">
        <table className="ins-table ins-numbers" aria-label="Asset allocation">
          <thead>
            <tr>
              <th scope="col">Asset class</th>
              <th scope="col">Value ({ccy})</th>
              <th scope="col">Share</th>
            </tr>
          </thead>
          <tbody>
            {slices.map((slice) => (
              <tr key={slice.class}>
                <td>{slice.name}</td>
                <td className="num">{formatMoney(slice.value, ccy, { hide })}</td>
                <td className="num">{formatShare(slice.share, hide)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </TableDisclosure>
    </div>
  );
}
