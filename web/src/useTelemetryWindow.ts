import { useEffect, useRef, useState } from "react";
import { ApiError, api } from "./api";
import { RESYNC_MS, TelemetryWindowController, type TelemetryWindowSnapshot } from "./telemetry";

export interface TelemetryWindowOptions {
  token: string;
  deviceId: number;
  stream: "main" | "mini" | "gpu";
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

export interface TelemetryWindowResult extends TelemetryWindowSnapshot {}

interface InternalState extends TelemetryWindowSnapshot {
  key: string;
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
    setState({
      key,
      data: undefined,
      failed: false,
      loadedAt: undefined,
      dispatchAt: undefined,
      resetCount: 0,
    });

    if (!enabled || capsRef.current.length === 0) return;

    const controller = new TelemetryWindowController({
      deviceId,
      buckets,
      bucketMs,
      everyMs,
      resyncMs,
      allowThreeBucketTail,
      hideOnFailure,
      isHidden: () => document.hidden,
      setIntervalFn: (fn, ms) => window.setInterval(fn, ms),
      clearIntervalFn: (h) => window.clearInterval(h as number),
      setTimeoutFn: (fn, ms) => window.setTimeout(fn, ms),
      clearTimeoutFn: (h) => window.clearTimeout(h as number),
      accessLossStatus: (err) =>
        err instanceof ApiError && (err.status === 401 || err.status === 403 || err.status === 404)
          ? err.status
          : null,
      fetchTelemetry: (plan, signal, expected) =>
        api.telemetry(
          token,
          deviceId,
          capsRef.current,
          plan.from,
          plan.to,
          plan.buckets,
          signal,
          undefined,
          expected,
        ),
      onChange: (snap) => setState({ key, ...snap }),
      onAccessLoss: (status) => onAccessLossRef.current?.(status),
    });

    const onVisibility = () => controller.onVisibilityChange();
    controller.start();
    document.addEventListener("visibilitychange", onVisibility);

    return () => {
      document.removeEventListener("visibilitychange", onVisibility);
      controller.dispose();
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
