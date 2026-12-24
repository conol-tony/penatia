// Dedicated range-independent 5-minute CPU health polling & single-source host
// verdict evaluation. Hysteresis transitions happen once per new observation in
// effects, never during React render.

import { useEffect, useRef, useState } from "react";
import { api, type Device, type Point } from "./api";
import {
  CPU_BUCKETS,
  CPU_BUCKET_MS,
  CPU_FETCH_TTL_MS,
  CPU_SAMPLE_TTL_MS,
  CPU_WINDOW_MS,
  HOST,
  type HostHealth,
  type HysteresisMemory,
  evaluateCpuWindow,
  evaluateHostHealth,
  hostCapabilities,
  isHost,
} from "./host";

interface RawCpuWindow {
  points: Point[];
  from: number;
  to: number;
  bucketMs: number;
  fetchedAt: number;
}

const POLL_MS = 10_000;

export function useHostHealth(
  token: string,
  devices: Device[] | undefined,
  connected: boolean,
  now: number,
): Record<number, HostHealth> {
  const [windows, setWindows] = useState<Record<number, RawCpuWindow>>({});
  const [failedIds, setFailedIds] = useState<Record<number, boolean>>({});
  const [health, setHealth] = useState<Record<number, HostHealth>>({});
  const hysteresis = useRef(new Map<number, HysteresisMemory>());
  const lastObservation = useRef(new Map<number, string>());

  const hostIdsKey = (devices ?? [])
    .filter((d) => isHost(d) && d.availability === "available" && hostCapabilities(d).has(HOST.cpu))
    .map((d) => d.id)
    .sort((a, b) => a - b)
    .join(",");

  // Dedicated trailing 300 s CPU fetch for every visible online host.
  useEffect(() => {
    if (!connected || !hostIdsKey) return;
    const ids = hostIdsKey.split(",").map(Number);
    const controller = new AbortController();
    let running = false;

    const fetchAll = async () => {
      if (running || document.hidden) return;
      running = true;
      try {
        await Promise.all(
          ids.map(async (id) => {
            try {
              const to = Date.now();
              const res = await api.telemetry(
                token,
                id,
                [HOST.cpu],
                to - CPU_WINDOW_MS,
                to,
                CPU_BUCKETS,
                controller.signal,
              );
              if (controller.signal.aborted) return;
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
              // Keep existing window if fresh; if none ever succeeded, mark unavailable.
              setFailedIds((prev) => (prev[id] ? prev : { ...prev, [id]: true }));
            }
          }),
        );
      } finally {
        running = false;
      }
    };

    void fetchAll();
    const timer = window.setInterval(fetchAll, POLL_MS);
    const onVisible = () => void fetchAll();
    document.addEventListener("visibilitychange", onVisible);
    return () => {
      controller.abort();
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisible);
    };
  }, [token, hostIdsKey, connected]);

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
        raw && (evalNow - raw.fetchedAt > CPU_FETCH_TTL_MS || (cpuState.lastSampleAt !== null && evalNow - cpuState.lastSampleAt > CPU_SAMPLE_TTL_MS))
          ? "exp"
          : "fresh";
      const sig = [
        d.availability,
        caps.get(HOST.diskFree)?.value,
        caps.get(HOST.diskTotal)?.value,
        caps.get(HOST.memory)?.value,
        caps.get(HOST.swapUsed)?.value,
        caps.get(HOST.swapTotal)?.value,
        caps.get(HOST.load5)?.value,
        caps.get(HOST.cpuCount)?.value,
        raw?.fetchedAt ?? "none",
        cpuState.status,
        cpuState.mean !== null ? cpuState.mean.toFixed(2) : "null",
        expiredFlag,
      ].join("|");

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
