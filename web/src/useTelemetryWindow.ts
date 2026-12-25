import { useEffect, useRef, useState } from "react";
import { ApiError, api, type Telemetry } from "./api";
import {
  RESYNC_MS,
  type TelemetryWindowMachine,
  mergeTelemetryTail,
  planTelemetryFetch,
} from "./telemetry";

export interface TelemetryWindowOptions {
  token: string;
  deviceId: number;
  stream: "main" | "mini";
  rangeKey: string;
  /** Stable ordered endpoint/capability membership key (never includes live values). */
  membershipKey: string;
  capabilities: string[];
  buckets: number;
  bucketMs: number;
  /** Fixed visible dispatch cadence in ms (10s main, 30s mini-trend). */
  everyMs: number;
  resyncMs?: number;
  enabled?: boolean;
  /** Allow 3-bucket tail on a 2-bucket jump (15-min range timer jitter near boundary). */
  allowThreeBucketTail?: boolean;
  /** Mini-trends hide stale data on failure; main charts retain last good snapshot + paused banner. */
  hideOnFailure?: boolean;
  /** Called immediately on 401/403/404 after clearing affected data. */
  onAccessLoss?: (status: number) => void;
}

export interface TelemetryWindowResult {
  data: Telemetry | undefined;
  /** True after a fetch error or >= 3 visible ticks without a successful update. */
  failed: boolean;
  /** Wall time of last successful load (used for "History paused · updated HH:MM:SS"). */
  loadedAt: number | undefined;
  /** Single dispatch clock sample A of last accepted request (used for "Partial · through HH:MM:SS"). */
  dispatchAt: number | undefined;
  /** Increments when an unexpected tail series/metadata change forces a reset (callers clear pins). */
  resetCount: number;
}

interface InternalState {
  key: string;
  data: Telemetry | undefined;
  failed: boolean;
  loadedAt: number | undefined;
  dispatchAt: number | undefined;
  resetCount: number;
}

/**
 * Single-scheduler visible-window telemetry hook with 2-bucket tail polling
 * and 5-minute full resync. Retains at most one bounded snapshot per mounted key.
 */
export function useTelemetryWindow(opts: TelemetryWindowOptions): TelemetryWindowResult {
  const {
    token,
    deviceId,
    stream,
    rangeKey,
    membershipKey,
    capabilities,
    buckets,
    bucketMs,
    everyMs,
    resyncMs = RESYNC_MS,
    enabled = true,
    allowThreeBucketTail = false,
    hideOnFailure = false,
    onAccessLoss,
  } = opts;

  const capsKey = capabilities.join(",");
  const key = `${token}\0${deviceId}\0${stream}\0${rangeKey}\0${buckets}\0${bucketMs}\0${membershipKey}\0${capsKey}`;

  const [state, setState] = useState<InternalState>({
    key,
    data: undefined,
    failed: false,
    loadedAt: undefined,
    dispatchAt: undefined,
    resetCount: 0,
  });

  const capsRef = useRef(capabilities);
  capsRef.current = capabilities;
  const onAccessLossRef = useRef(onAccessLoss);
  onAccessLossRef.current = onAccessLoss;

  useEffect(() => {
    const emptyState: InternalState = {
      key,
      data: undefined,
      failed: false,
      loadedAt: undefined,
      dispatchAt: undefined,
      resetCount: 0,
    };
    setState(emptyState);

    if (!enabled || capsRef.current.length === 0) return;

    let disposed = false;
    let inFlight = false;
    let seq = 0;
    let resetCount = 0;
    let activeController: AbortController | null = null;
    let timer: number | undefined;
    let lastSuccessAt: number | null = null;
    let visibleSince = Date.now();
    let lastLoadedAt: number | undefined;
    let lastDispatchAt: number | undefined;

    const machine: TelemetryWindowMachine = {
      base: null,
      lastFullDispatchAt: null,
      lastFailed: false,
      forceFull: true,
    };

    const stopCadence = () => {
      if (timer !== undefined) {
        window.clearInterval(timer);
        timer = undefined;
      }
    };

    const checkStale = () => {
      if (disposed || document.hidden || !machine.base) return;
      const now = Date.now();
      const threshold = 3 * everyMs;
      if (lastSuccessAt !== null && now - lastSuccessAt >= threshold && now - visibleSince >= threshold) {
        setState((prev) =>
          prev.key === key && !prev.failed ? { ...prev, failed: true } : prev,
        );
      }
    };

    const dispatch = async (reason: "mount" | "tick" | "visible" | "series_reset") => {
      if (disposed || document.hidden) return;
      if (inFlight) {
        if (reason !== "series_reset") return;
        activeController?.abort();
        activeController = null;
        inFlight = false;
      }

      const plan = planTelemetryFetch(
        machine,
        { buckets, bucketMs, resyncMs, allowThreeBucketTail },
        Date.now(),
      );

      const mySeq = ++seq;
      const controller = new AbortController();
      activeController = controller;
      inFlight = true;

      try {
        const res = await api.telemetry(
          token,
          deviceId,
          capsRef.current,
          plan.from,
          plan.to,
          plan.buckets,
          controller.signal,
          undefined,
          {
            device: deviceId,
            from: plan.from,
            to: plan.to,
            buckets: plan.buckets,
            bucketMs: plan.bucketMs,
          },
        );

        if (disposed || controller.signal.aborted || mySeq !== seq) return;

        if (plan.kind === "full") {
          const loadedAt = Date.now();
          machine.base = res;
          machine.lastFullDispatchAt = plan.dispatchAt;
          machine.lastFailed = false;
          machine.forceFull = false;
          lastSuccessAt = loadedAt;
          lastLoadedAt = loadedAt;
          lastDispatchAt = plan.dispatchAt;
          setState({
            key,
            data: res,
            failed: false,
            loadedAt,
            dispatchAt: plan.dispatchAt,
            resetCount,
          });
          return;
        }

        // Tail merge against current base.
        const merged = machine.base ? mergeTelemetryTail(machine.base, res, plan) : { ok: false as const, reason: "invalid" as const };
        if (!merged.ok) {
          if (merged.reason === "series_changed") {
            machine.base = null;
            machine.lastFullDispatchAt = null;
            machine.lastFailed = false;
            machine.forceFull = true;
            lastSuccessAt = null;
            lastLoadedAt = undefined;
            lastDispatchAt = undefined;
            resetCount += 1;
            setState({
              key,
              data: undefined,
              failed: false,
              loadedAt: undefined,
              dispatchAt: undefined,
              resetCount,
            });
            if (activeController === controller) activeController = null;
            inFlight = false;
            void dispatch("series_reset");
            return;
          }
          // Invalid tail data treated like a fetch error: retain last good snapshot, force full next tick.
          machine.lastFailed = true;
          setState({
            key,
            data: hideOnFailure ? undefined : machine.base ?? undefined,
            failed: true,
            loadedAt: hideOnFailure ? undefined : lastLoadedAt,
            dispatchAt: hideOnFailure ? undefined : lastDispatchAt,
            resetCount,
          });
          return;
        }

        const loadedAt = Date.now();
        machine.base = merged.data;
        machine.lastFailed = false;
        lastSuccessAt = loadedAt;
        lastLoadedAt = loadedAt;
        lastDispatchAt = plan.dispatchAt;
        setState({
          key,
          data: merged.data,
          failed: false,
          loadedAt,
          dispatchAt: plan.dispatchAt,
          resetCount,
        });
      } catch (err) {
        if (disposed || controller.signal.aborted || mySeq !== seq) return;
        if (err instanceof ApiError && (err.status === 401 || err.status === 403 || err.status === 404)) {
          machine.base = null;
          machine.lastFullDispatchAt = null;
          machine.lastFailed = true;
          machine.forceFull = true;
          lastSuccessAt = null;
          lastLoadedAt = undefined;
          lastDispatchAt = undefined;
          resetCount += 1;
          setState({
            key,
            data: undefined,
            failed: true,
            loadedAt: undefined,
            dispatchAt: undefined,
            resetCount,
          });
          onAccessLossRef.current?.(err.status);
          return;
        }

        machine.lastFailed = true;
        setState({
          key,
          data: hideOnFailure ? undefined : machine.base ?? undefined,
          failed: true,
          loadedAt: hideOnFailure ? undefined : lastLoadedAt,
          dispatchAt: hideOnFailure ? undefined : lastDispatchAt,
          resetCount,
        });
      } finally {
        if (activeController === controller) {
          activeController = null;
          inFlight = false;
        }
      }
    };

    const startCadence = () => {
      stopCadence();
      timer = window.setInterval(() => {
        if (document.hidden) return;
        checkStale();
        void dispatch("tick");
      }, everyMs);
    };

    const onVisibility = () => {
      if (document.hidden) {
        stopCadence();
        if (activeController) {
          activeController.abort();
          activeController = null;
          inFlight = false;
          seq += 1;
        }
        return;
      }
      visibleSince = Date.now();
      machine.forceFull = true;
      startCadence();
      void dispatch("visible");
    };

    if (!document.hidden) {
      visibleSince = Date.now();
      startCadence();
      void dispatch("mount");
    }
    document.addEventListener("visibilitychange", onVisibility);

    return () => {
      disposed = true;
      stopCadence();
      activeController?.abort();
      activeController = null;
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [key, token, deviceId, buckets, bucketMs, everyMs, resyncMs, enabled, allowThreeBucketTail, hideOnFailure]);

  if (state.key !== key) {
    return {
      data: undefined,
      failed: false,
      loadedAt: undefined,
      dispatchAt: undefined,
      resetCount: 0,
    };
  }
  return {
    data: state.data,
    failed: state.failed,
    loadedAt: state.loadedAt,
    dispatchAt: state.dispatchAt,
    resetCount: state.resetCount,
  };
}
