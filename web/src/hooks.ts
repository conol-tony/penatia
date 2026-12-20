import { type RefObject, useCallback, useEffect, useRef, useState } from "react";

export interface Polled<T> {
  data: T | undefined;
  /** The last failure, cleared by the next success. */
  error: unknown;
  /** When `data` was last fetched. */
  at: number | undefined;
  reload: () => void;
}

/**
 * Load now, then again every `every` ms while the tab is visible. Data from a
 * previous `key` is dropped at once, so one range is never drawn as another.
 */
export function usePoll<T>(
  key: string,
  every: number,
  load: (signal: AbortSignal) => Promise<T>,
): Polled<T> {
  const [state, setState] = useState<{ key: string; data?: T; error?: unknown; at?: number }>({ key });
  const latest = useRef(load);
  latest.current = load;
  const [nonce, setNonce] = useState(0);

  useEffect(() => {
    const controller = new AbortController();
    let timer: number | undefined;
    let running = false;

    const run = async () => {
      if (running || document.hidden) return;
      running = true;
      try {
        const data = await latest.current(controller.signal);
        if (!controller.signal.aborted) setState({ key, data, at: Date.now() });
      } catch (error) {
        if (!controller.signal.aborted) {
          setState((previous) => (previous.key === key ? { ...previous, error } : { key, error }));
        }
      } finally {
        running = false;
      }
    };

    void run();
    timer = window.setInterval(run, every);
    const onVisible = () => void run();
    document.addEventListener("visibilitychange", onVisible);
    return () => {
      controller.abort();
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisible);
    };
  }, [key, every, nonce]);

  const reload = useCallback(() => setNonce((n) => n + 1), []);
  const current = state.key === key ? state : { key };
  return { data: current.data, error: current.error, at: current.at, reload };
}

/** The current time, refreshed every `every` ms, for "12 s ago". */
export function useNow(every = 1000): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const timer = window.setInterval(() => setNow(Date.now()), every);
    return () => window.clearInterval(timer);
  }, [every]);
  return now;
}

export function useWidth(ref: RefObject<HTMLElement | null>): number {
  const [width, setWidth] = useState(0);
  useEffect(() => {
    const element = ref.current;
    if (!element) return;
    const observer = new ResizeObserver(([entry]) => {
      if (entry) setWidth(Math.round(entry.contentRect.width));
    });
    observer.observe(element);
    setWidth(Math.round(element.getBoundingClientRect().width));
    return () => observer.disconnect();
  }, [ref]);
  return width;
}
