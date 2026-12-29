// Readout shared by the day charts. It never takes part in the page flow: with a mouse or the keyboard it floats
// over the chart, and after a tap it is a panel fixed to the screen until the next tap elsewhere or Escape.

import { useEffect, useRef, useState, type ReactNode, type RefObject } from "react";
import { createPortal } from "react-dom";

export interface ChartInspection {
  index: number | null;
  touch: boolean;
  /** Remember what pressed the chart; `click` does not carry a pointer type in every browser. */
  onPointerDown: (e: { pointerType: string }) => void;
  inspect: (k: number) => void;
  inspectFromClick: (k: number) => void;
  dismiss: () => void;
}

export function useChartInspection(chartRef: RefObject<HTMLElement | null>): ChartInspection {
  const [index, setIndex] = useState<number | null>(null);
  const [touch, setTouch] = useState(false);
  const pointerRef = useRef("mouse");

  const dismiss = () => {
    setIndex(null);
    setTouch(false);
  };

  useEffect(() => {
    if (!touch) return;
    const onDown = (e: PointerEvent) => {
      if (!(e.target instanceof Node) || !chartRef.current?.contains(e.target)) dismiss();
    };
    document.addEventListener("pointerdown", onDown, true);
    return () => document.removeEventListener("pointerdown", onDown, true);
  }, [touch, chartRef]);

  return {
    index,
    touch,
    onPointerDown: (e) => {
      pointerRef.current = e.pointerType;
    },
    inspect: (k) => {
      setTouch(false);
      setIndex(k);
    },
    inspectFromClick: (k) => {
      setTouch(pointerRef.current === "touch" || pointerRef.current === "pen");
      setIndex(k);
    },
    dismiss,
  };
}

export function ChartReadout({
  chartRef,
  touch,
  children,
}: {
  chartRef: RefObject<HTMLElement | null>;
  touch: boolean;
  children: ReactNode;
}) {
  if (!touch) {
    return (
      <div className="ins-readout ins-readout-float" role="status" aria-live="polite">
        {children}
      </div>
    );
  }
  // On the half of the screen the chart is not in, so the tapped day stays visible.
  const rect = chartRef.current?.getBoundingClientRect();
  const chartIsLow = rect ? rect.top + rect.height / 2 > window.innerHeight / 2 : false;
  return createPortal(
    <div
      className={`ins-readout ins-readout-fixed${chartIsLow ? " ins-readout-top" : ""}`}
      role="status"
      aria-live="polite"
    >
      {children}
    </div>,
    document.body,
  );
}
