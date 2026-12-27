// Dedicated range-independent 5-minute CPU health polling & single-source host
// verdict evaluation. Each host polls on its own independent timer, in-flight
// guard, request deadline and sequence counter so one stalled host can never
// block or silence another. Hysteresis transitions happen once per observation
// in effects, never during React render.

import { useEffect, useRef, useState } from "react";
import { api, type Device, type Point } from "./api";
import { driveSignature } from "./driveHealth";
import { gpuSignature } from "./gpu";
import {
  CPU_BUCKETS,
  CPU_BUCKET_MS,
  CPU_FETCH_TTL_MS,
  CPU_SAMPLE_TTL_MS,
  CPU_WINDOW_MS,
  HOST,
  type HostHealth,
  type HysteresisMemory,
  cores,
  evaluateCpuWindow,
  evaluateHostHealth,
  hostCapabilities,
  hostVolumes,
  isHost,
  reading,
} from "./host";

interface RawCpuWindow {
  points: Point[];
  from: number;
  to: number;
  bucketMs: number;
  fetchedAt: number;
}

interface HostPoller {
  timer: number;
  lifecycle: AbortController;
  active: AbortController | null;
  seq: number;
  trigger: () => void;
}

const POLL_MS = 10_000;
/** Per-host deadline strictly below POLL_MS so one stalled host times out cleanly without stalling peers. */
const REQUEST_TIMEOUT_MS = 8_000;

export function useHostHealth(
  token: string,
  devices: Device[] | undefined,
  connected: boolean,
  now: number,
): Record<number, HostHealth> {
  const [windows, setWindows] = useState<Record<number, RawCpuWindow>>({});
  const [failedIds, setFailedIds] = useState<Record<number, boolean>>({});
  const [health, setHealth] = useState<Record<number, HostHealth>>({});
  const pollers = useRef(new Map<number, HostPoller>());
  const hysteresis = useRef(new Map<number, HysteresisMemory>());
  const lastObservation = useRef(new Map<number, string>());

  const activeHostIdsKey = connected
    ? (devices ?? [])
        .filter((d) => isHost(d) && d.availability === "available" && hostCapabilities(d).has(HOST.cpu))
        .map((d) => d.id)
        .sort((a, b) => a - b)
        .join(",")
    : "";

  // Tear down all pollers on token change or unmount.
  useEffect(() => {
    return () => {
      for (const p of pollers.current.values()) {
        window.clearInterval(p.timer);
        p.active?.abort();
        p.lifecycle.abort();
      }
      pollers.current.clear();
    };
  }, [token]);

  // Reconcile per-host independent pollers whenever the set of active online hosts changes.
  useEffect(() => {
    const wanted = new Set(activeHostIdsKey ? activeHostIdsKey.split(",").map(Number) : []);

    // Stop pollers for hosts that went offline, disappeared, or when disconnected.
    for (const [id, poller] of [...pollers.current.entries()]) {
      if (!wanted.has(id)) {
        window.clearInterval(poller.timer);
        poller.active?.abort();
        poller.lifecycle.abort();
        pollers.current.delete(id);
      }
    }

    // Start an isolated poller for each newly active host.
    for (const id of wanted) {
      if (pollers.current.has(id)) continue;
      const lifecycle = new AbortController();
      const entry: HostPoller = {
        timer: 0,
        lifecycle,
        active: null,
        seq: 0,
        trigger: () => {},
      };

      const fetchOne = async () => {
        if (document.hidden || lifecycle.signal.aborted) return;
        // Abort any overdue prior request for THIS host only, then start a fresh sequence.
        if (entry.active) {
          entry.active.abort();
          entry.active = null;
        }
        const mySeq = ++entry.seq;
        const reqController = new AbortController();
        entry.active = reqController;
        const onLifecycleAbort = () => reqController.abort();
        lifecycle.signal.addEventListener("abort", onLifecycleAbort, { once: true });

        try {
          const to = Date.now();
          const res = await api.telemetry(
            token,
            id,
            [HOST.cpu],
            to - CPU_WINDOW_MS,
            to,
            CPU_BUCKETS,
            reqController.signal,
            REQUEST_TIMEOUT_MS,
          );
          if (lifecycle.signal.aborted || reqController.signal.aborted || mySeq !== entry.seq) return;
          const pts = res.series.find((s) => s.capability === HOST.cpu)?.points ?? [];
          const fetchedAt = Date.now();
          setFailedIds((prev) => (prev[id] ? { ...prev, [id]: false } : prev));
          setWindows((prev) => ({
            ...prev,
            [id]: {
              points: pts,
              from: res.from,
              to: res.to,
              bucketMs: res.bucket_ms || CPU_BUCKET_MS,
              fetchedAt,
            },
          }));
        } catch {
          if (lifecycle.signal.aborted || reqController.signal.aborted || mySeq !== entry.seq) return;
          // Preserve existing cached window so its fetchedAt TTL governs expiry; if none exists, mark failed.
          setFailedIds((prev) => (prev[id] ? prev : { ...prev, [id]: true }));
        } finally {
          lifecycle.signal.removeEventListener("abort", onLifecycleAbort);
          if (entry.active === reqController) entry.active = null;
        }
      };

      entry.trigger = () => void fetchOne();
      entry.timer = window.setInterval(entry.trigger, POLL_MS);
      pollers.current.set(id, entry);
      entry.trigger();
    }
  }, [token, activeHostIdsKey]);

  // Abort in-flight requests on hide and resume active pollers immediately when visible.
  useEffect(() => {
    const onVisible = () => {
      if (document.hidden) {
        for (const p of pollers.current.values()) {
          if (p.active) {
            p.active.abort();
            p.active = null;
          }
        }
        return;
      }
      for (const p of pollers.current.values()) p.trigger();
    };
    document.addEventListener("visibilitychange", onVisible);
    return () => document.removeEventListener("visibilitychange", onVisible);
  }, []);

  // Prune removed hosts so unmounted/deleted devices never retain stale entries.
  useEffect(() => {
    if (!devices) return;
    const alive = new Set(devices.filter(isHost).map((d) => d.id));
    for (const id of [...hysteresis.current.keys()]) {
      if (!alive.has(id)) {
        hysteresis.current.delete(id);
        lastObservation.current.delete(id);
      }
    }
    setWindows((prev) => {
      let changed = false;
      const next: Record<number, RawCpuWindow> = {};
      for (const [k, v] of Object.entries(prev)) {
        if (alive.has(Number(k))) next[Number(k)] = v;
        else changed = true;
      }
      return changed ? next : prev;
    });
    setFailedIds((prev) => {
      let changed = false;
      const next: Record<number, boolean> = {};
      for (const [k, v] of Object.entries(prev)) {
        if (alive.has(Number(k))) next[Number(k)] = v;
        else changed = true;
      }
      return changed ? next : prev;
    });
  }, [devices]);

  // Evaluate health + hysteresis ONCE per new observation (or TTL expiration), never during render.
  const expiryBucket = Math.floor(now / 5_000);
  useEffect(() => {
    if (!devices) return;
    const evalNow = Date.now();
    const hosts = devices.filter(isHost);
    let anyChanged = false;
    const nextHealth: Record<number, HostHealth> = {};

    for (const d of hosts) {
      const caps = hostCapabilities(d);
      const raw = windows[d.id];
      const failedWithoutData = !raw && (!!failedIds[d.id] || !connected);
      const cpuState = raw
        ? evaluateCpuWindow(raw.points, raw.from, raw.to, raw.bucketMs, raw.fetchedAt, evalNow)
        : evaluateCpuWindow(undefined, 0, 0, CPU_BUCKET_MS, null, evalNow, failedWithoutData);

      const expiredFlag =
        raw &&
        (evalNow - raw.fetchedAt > CPU_FETCH_TTL_MS ||
          (cpuState.lastSampleAt !== null && evalNow - cpuState.lastSampleAt > CPU_SAMPLE_TTL_MS))
          ? "exp"
          : "fresh";
      const volumes = hostVolumes(caps);
      const sig = JSON.stringify([
        d.availability,
        caps.has(HOST.cpu),
        volumes.map((v) => [v.key, v.mount, v.free, v.total]),
        reading(caps, HOST.memory),
        reading(caps, HOST.swapUsed),
        reading(caps, HOST.swapTotal),
        reading(caps, HOST.load5),
        cores(caps),
        raw?.fetchedAt ?? null,
        failedWithoutData,
        cpuState.status,
        cpuState.mean,
        expiredFlag,
        driveSignature(caps, evalNow),
        gpuSignature(caps),
      ]);

      const prevSig = lastObservation.current.get(d.id);
      const existing = health[d.id];
      if (prevSig === sig && existing) {
        nextHealth[d.id] = existing;
      } else {
        const { health: evaluated, nextLevels } = evaluateHostHealth(
          caps,
          cpuState,
          hysteresis.current.get(d.id),
          evalNow,
        );
        hysteresis.current.set(d.id, nextLevels);
        lastObservation.current.set(d.id, sig);
        nextHealth[d.id] = evaluated;
        anyChanged = true;
      }
    }

    if (anyChanged || Object.keys(health).length !== hosts.length) {
      setHealth(nextHealth);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [devices, windows, failedIds, connected, expiryBucket]);

  return health;
}
