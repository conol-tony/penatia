// Shared UI primitives for the private Insights module (CONTRACT.md §5.2).
// All classes use the `ins-` prefix and rely strictly on untouched styles.css tokens.

import { type ReactNode, useEffect, useId, useLayoutEffect, useRef } from "react";
import { createPortal } from "react-dom";
import { spokenText } from "./money";

const ICON_PATHS = {
  overview: "M3 3h7v7H3z M14 3h7v7h-7z M3 14h7v7H3z M14 14h7v7h-7z",
  devices: "M3 4h18v13H3z M8 21h8m-4-4v4",
  locations: "M20 10c0 5-8 12-8 12S4 15 4 10a8 8 0 1 1 16 0 M15 10a3 3 0 1 1-6 0 3 3 0 1 1 6 0",
  updates: "M12 3v12m0-12-4 4m4-4 4 4M4 17v2h16v-2",
  today: "M4 5h16a1 1 0 0 1 1 1v14a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1V6a1 1 0 0 1 1-1 M7 3v4m10-4v4M3 10h18M7 14h3v3H7z",
  activity: "M2 12h5l3-9 4 18 3-9h5",
  spending: "M19 8V5H5a2 2 0 0 0-2 2v11a2 2 0 0 0 2 2h16V9H5a2 2 0 0 1-2-2M21 13h-4a1.5 1.5 0 0 0 0 3h4",
  wealth: "M10 3a9 9 0 1 0 11 11H10z M14 2v8h8a9 9 0 0 0-8-8z",
  eye: "M2 12Q12 -4 22 12Q12 28 2 12Z M15 12a3 3 0 1 1-6 0 3 3 0 1 1 6 0",
  hidden: "M3 3l18 18M9 5q7-2 13 7l-3 4M5 8l-3 4q6 9 14 6M10 10a3 3 0 0 0 4 4",
  up: "M5 16 16 5M6 5h10v10",
  next: "m9 5 7 7-7 7",
  down: "m5 9 7 7 7-7",
  arrow: "M4 12h16m-6-6 6 6-6 6",
  menu: "M3 6h18M3 12h18M3 18h18",
  plus: "M12 4v16M4 12h16",
  close: "M5 5l14 14M19 5 5 19",
  ok: "M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0 M8 12l3 3 5-6",
  warn: "M12 3 2 21h20L12 3zM12 10v4m0 3v.3",
  crit: "M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0 M12 7v6m0 3v.3",
  info: "M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0 M12 11v5m0-9v.3",
  work: "M3 7h18v13H3zM8 7V4h8v3M3 11q9 5 18 0M12 12v3",
  clock: "M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0 M12 7v5l3 2",
  table: "M3 4h18v16H3zM3 9h18m-12 0v11M3 14h18",
  import: "M12 3v12m-5-5 5 5 5-5M4 16v5h16v-5",
  review: "M6 4h12v17l-3-2-3 2-3-2-3 2zM9 9h6m-6 4h5",
  watch: "M3 17l6-6 4 4 8-10m-7 0h7v7",
  history: "M3 4v6h6M4 9a9 9 0 1 1 1 8M12 7v5l4 2",
} as const;

export type IconName = keyof typeof ICON_PATHS;

export function Icon({ name, size = 16, className = "" }: { name: IconName; size?: number; className?: string }) {
  return (
    <svg
      aria-hidden="true"
      width={size}
      height={size}
      className={`ins-icon${className ? ` ${className}` : ""}`}
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.8"
      strokeLinecap="round"
      strokeLinejoin="round"
    >
      <path d={ICON_PATHS[name]} />
    </svg>
  );
}

export function seriesColor(slot: number | null | undefined): string {
  if (slot && slot >= 1 && slot <= 6) return `var(--s${slot})`;
  return "var(--other)";
}

export function Swatch({ color, dashed = false, stripe = false }: { color?: string; dashed?: boolean; stripe?: boolean }) {
  if (stripe) return <i className="ins-sw ins-stripe" aria-hidden="true" />;
  if (dashed) return <i className="ins-dash" style={{ ["--ins-c" as string]: color ?? "var(--other)" }} aria-hidden="true" />;
  return <i className="ins-sw" style={{ ["--ins-c" as string]: color ?? "var(--s1)" }} aria-hidden="true" />;
}

/** Status indicator always pairing a shape icon and a word (CONTRACT.md §5.2). */
export function StatusPill({
  tone,
  children,
  className = "",
}: {
  tone: "ok" | "warn" | "crit" | "info";
  children: ReactNode;
  className?: string;
}) {
  return (
    <span className={`ins-status ins-${tone}${className ? ` ${className}` : ""}`}>
      <Icon name={tone} size={15} />
      <span>{children}</span>
    </span>
  );
}

export function Fragments({ items }: { items: (ReactNode | false | null | undefined)[] }) {
  const clean = items.filter((x) => x !== false && x !== null && x !== undefined && x !== "");
  if (clean.length === 0) return null;
  return (
    <span className="ins-fragments">
      {clean.map((item, idx) => (
        <span key={idx}>{item}</span>
      ))}
    </span>
  );
}

export function TrackBar({
  value,
  max = 100,
  color = "var(--other)",
  marks = [],
}: {
  /** null = unknown: the track is hatched instead of empty, because empty reads as zero. */
  value: number | null;
  max?: number;
  color?: string;
  marks?: number[];
}) {
  const pct = value !== null && max > 0 ? Math.max(0, Math.min(100, (value / max) * 100)) : 0;
  return (
    <span className={`ins-track${value === null ? " ins-track-unknown" : ""}`} aria-hidden="true">
      <i style={{ width: `${pct}%`, background: color }} />
      {marks.map((m, i) => {
        const left = max > 0 ? Math.min(99.5, Math.max(0, (m / max) * 100)) : 0;
        return <b key={i} style={{ left: `${left}%` }} />;
      })}
    </span>
  );
}

export function SegmentedControl<T extends string>({
  label,
  value,
  options,
  onChange,
}: {
  label: string;
  value: T;
  options: readonly { value: T; label: string }[];
  onChange: (next: T) => void;
}) {
  return (
    <div className="ins-seg" role="group" aria-label={label}>
      {options.map((opt) => (
        <button
          key={opt.value}
          type="button"
          aria-pressed={opt.value === value}
          onClick={() => onChange(opt.value)}
        >
          {opt.label}
        </button>
      ))}
    </div>
  );
}

export function EmptyState({
  title,
  description,
  action,
  icon = "info",
}: {
  title: string;
  description: string;
  action?: ReactNode;
  icon?: IconName;
}) {
  return (
    <div className="ins-empty">
      <Icon name={icon} size={26} />
      <h3>{title}</h3>
      <p>{description}</p>
      {action ? <div className="ins-empty-action">{action}</div> : null}
    </div>
  );
}

export function BlockErrorCard({
  title,
  message = "Could not load this part.",
  onRetry,
}: {
  title?: string;
  message?: string;
  onRetry: () => void;
}) {
  return (
    <section className="ins-panel ins-block-error" role="alert">
      {title ? (
        <div className="ins-head">
          <h2>{title}</h2>
        </div>
      ) : null}
      <div className="ins-empty">
        <StatusPill tone="crit">{message}</StatusPill>
        <div className="ins-empty-action">
          <button type="button" className="ins-btn" onClick={onRetry}>
            Retry
          </button>
        </div>
      </div>
    </section>
  );
}

export function SkeletonBlock({ height = 166, label = "Loading…" }: { height?: number; label?: string }) {
  return (
    <div
      className="ins-panel ins-skeleton"
      style={{ minHeight: `${height}px` }}
      aria-busy="true"
      aria-label={label}
    />
  );
}

export function TableDisclosure({
  name,
  note,
  children,
}: {
  name: string;
  note?: ReactNode;
  children: ReactNode;
}) {
  return (
    <div className="ins-chartfoot">
      <span>{note ?? ""}</span>
      <details className="ins-disclosure">
        <summary className="ins-link" aria-label={`View as table · ${spokenText(name)}`}>
          <Icon name="table" size={14} />
          <span>View as table</span>
          <Icon name="down" size={13} className="ins-turn" />
        </summary>
        <div className="ins-table-region" tabIndex={0} role="region" aria-label={`${spokenText(name)} table`}>
          {children}
        </div>
      </details>
    </div>
  );
}

const FOCUSABLE_SELECTOR =
  // :enabled, not [disabled]: a control can also be disabled by the fieldset around it.
  'a[href], button:enabled, input:enabled:not([type="hidden"]), select:enabled, textarea:enabled, summary, [tabindex]:not([tabindex="-1"])';

/**
 * Accessible modal dialog with focus trap (Tab / Shift+Tab wrap), Escape close,
 * backdrop click close, and focus restoration to the triggering control.
 */
export function Dialog({
  open,
  title,
  wide = false,
  drawer = false,
  saving = false,
  onClose,
  children,
}: {
  open: boolean;
  title: string;
  wide?: boolean;
  drawer?: boolean;
  /**
   * A write is in flight: the dialog stays until it is answered, so its result is always shown, and every control in it
   * is disabled, so nothing can be typed that the write does not contain.
   */
  saving?: boolean;
  onClose: () => void;
  children: ReactNode;
}) {
  const dialogRef = useRef<HTMLDialogElement | null>(null);
  const openerRef = useRef<HTMLElement | SVGElement | null>(null);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const savingRef = useRef(saving);
  savingRef.current = saving;
  const titleId = useId();

  useEffect(() => {
    const el = dialogRef.current;
    if (!open || !el) return;

    // Charts are focusable SVG elements, so an opener is not always an HTMLElement.
    const opened = document.activeElement;
    openerRef.current = opened instanceof HTMLElement || opened instanceof SVGElement ? opened : null;

    if (!el.open) {
      try {
        el.showModal();
      } catch {
        el.setAttribute("open", "");
      }
    }

    const focusFirst = () => {
      const auto = el.querySelector<HTMLElement>("[data-autofocus]");
      if (auto && !auto.matches(":disabled")) {
        auto.focus({ preventScroll: true });
        return;
      }
      const first = el.querySelector<HTMLElement>(FOCUSABLE_SELECTOR);
      first?.focus({ preventScroll: true });
    };
    focusFirst();

    const onCancel = (e: Event) => {
      // A cancelled file picker sends its own bubbling `cancel`; only the dialog's own one may close it.
      if (e.target !== el) return;
      e.preventDefault();
      if (!savingRef.current) onCloseRef.current();
    };
    // The browser may close a dialog on its own (a second Escape, the Android back gesture).
    const onNativeClose = () => {
      if (el.open) return;
      if (savingRef.current) el.showModal();
      else onCloseRef.current();
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        if (!savingRef.current) onCloseRef.current();
        return;
      }
      if (e.key !== "Tab" || e.ctrlKey || e.altKey || e.metaKey) return;
      const stops = [...el.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)].filter(
        (node) => node.tabIndex >= 0 && node.getClientRects().length > 0,
      );
      if (stops.length === 0) {
        e.preventDefault();
        return;
      }
      const first = stops[0]!;
      const last = stops[stops.length - 1]!;
      if (e.shiftKey && document.activeElement === first) {
        e.preventDefault();
        last.focus();
      } else if (!e.shiftKey && document.activeElement === last) {
        e.preventDefault();
        first.focus();
      }
    };

    el.addEventListener("cancel", onCancel);
    el.addEventListener("close", onNativeClose);
    el.addEventListener("keydown", onKeyDown);

    return () => {
      el.removeEventListener("cancel", onCancel);
      el.removeEventListener("close", onNativeClose);
      el.removeEventListener("keydown", onKeyDown);
      if (el.open) el.close();
      const opener = openerRef.current;
      if (opener && opener.isConnected) {
        opener.focus({ preventScroll: true });
      }
    };
  }, [open]);

  // Every control is disabled while saving: hold keyboard focus on the dialog, and give it back after a failure.
  // The browser drops the focus together with the disabled control, before any effect runs, so it is noted beforehand.
  const lastFocusRef = useRef<HTMLElement | null>(null);
  const savingFocusRef = useRef<HTMLElement | null>(null);
  useLayoutEffect(() => {
    const el = dialogRef.current;
    if (!open || !el) return;
    const active = document.activeElement;
    if (saving) {
      savingFocusRef.current = lastFocusRef.current;
      if (!active || !el.contains(active) || active.matches(":disabled")) el.focus({ preventScroll: true });
      return;
    }
    const before = savingFocusRef.current;
    savingFocusRef.current = null;
    if (active !== el || !before) return;
    if (before.isConnected && !before.matches(":disabled")) before.focus({ preventScroll: true });
  }, [open, saving]);

  if (!open || typeof document === "undefined") return null;

  return createPortal(
    <dialog
      ref={dialogRef}
      className={`ins-dialog${wide ? " ins-dialog-wide" : ""}${drawer ? " ins-drawer" : ""}`}
      aria-labelledby={titleId}
      aria-busy={saving || undefined}
      tabIndex={-1}
      onFocus={(e) => {
        if (e.target !== e.currentTarget) lastFocusRef.current = e.target as HTMLElement;
      }}
      onClick={(e) => {
        if (saving || e.target !== dialogRef.current) return;
        const rect = dialogRef.current.getBoundingClientRect();
        if (
          e.clientX < rect.left ||
          e.clientX > rect.right ||
          e.clientY < rect.top ||
          e.clientY > rect.bottom
        ) {
          onClose();
        }
      }}
    >
      <div className="ins-dialog-head">
        <h2 id={titleId}>{title}</h2>
        <button
          type="button"
          className="ins-iconbtn"
          aria-label="Close dialog"
          disabled={saving}
          onClick={onClose}
        >
          <Icon name="close" size={17} />
        </button>
      </div>
      <fieldset className="ins-dialog-body" role="presentation" disabled={saving}>
        {children}
      </fieldset>
    </dialog>,
    document.body,
  );
}

export function ValueText({ children, className = "" }: { children: string; className?: string }) {
  const len = children.length;
  const compact = len > 13 ? " ins-compact" : "";
  return (
    <div
      className={`ins-value${compact}${className ? ` ${className}` : ""}`}
      style={{ ["--ins-chars" as string]: len }}
    >
      {children}
    </div>
  );
}
