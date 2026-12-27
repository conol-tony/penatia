// Pure GPU monitoring model, alert rules, summary, and capability helpers (Penatia #13).

import type { Capability } from "./api";
import { bytes, percent } from "./format.ts";
import {
  type HysteresisMemory,
  type Signal,
  type SignalKey,
  type Threshold,
  levelWithHysteresis,
} from "./host.ts";

export const GPU_SCAN_ID = "x.host.gpu-scan";
export const GPU_CAP =
  /^x\.host\.gpu-(?:scan$|([0-9a-f]{12})-(info|utilization|awake|vram-used|shared-used|temperature|power|clock)$)/;

export type GpuVendor = "nvidia" | "amd" | "intel" | "apple" | "arm" | "other";
export type GpuKind = "integrated" | "discrete" | "unknown";
export type GpuMemKind = "dedicated" | "shared" | "unknown";
export type GpuState = "ok" | "partial" | "asleep" | "unavailable";
export type GpuUtilSource =
  | "nvidia-smi"
  | "amdgpu"
  | "mali-devfreq"
  | "tegra-sysfs"
  | "apple-agx"
  | "pdh-engine"
  | "none";

const VENDORS = new Set<string>(["nvidia", "amd", "intel", "apple", "arm", "other"]);
const KINDS = new Set<string>(["integrated", "discrete", "unknown"]);
const MEM_KINDS = new Set<string>(["dedicated", "shared", "unknown"]);
const STATES = new Set<string>(["ok", "partial", "asleep", "unavailable"]);
const SOURCES = new Set<string>([
  "nvidia-smi",
  "amdgpu",
  "mali-devfreq",
  "tegra-sysfs",
  "apple-agx",
  "pdh-engine",
  "none",
]);

const MAX_SAFE_INT = Number.MAX_SAFE_INTEGER;

/** GPU temperature alert thresholds with 3 °C hysteresis (only temperature alerts). */
export const GPU_TEMP_THRESHOLD: Threshold = {
  warn: 90,
  warnClear: 87,
  crit: 100,
  critClear: 97,
};

export interface GpuScan {
  v: 1;
  n: number;
  more: number;
  reportedAt: number;
}

export interface Gpu {
  id: string;
  label: string;
  model: string;
  vendor: GpuVendor;
  driver: string | null;
  kind: GpuKind;
  mem: GpuMemKind;
  state: GpuState;
  src: GpuUtilSource;
  loadKind: "utilization" | "awake" | "none";
  utilization: number | null;
  awake: number | null;
  vramUsed: number | null;
  vramTotal: number | null;
  vramPercent: number | null;
  sharedUsed: number | null;
  temperature: number | null;
  power: number | null;
  powerLimit: number | null;
  clock: number | null;
  clockMax: number | null;
  reportedAt: number;
}

export interface GpuSnapshot {
  scan: GpuScan | null;
  gpus: Gpu[];
}

function parseJsonObject(raw: unknown): Record<string, unknown> | null {
  if (typeof raw !== "string" || !raw.trim()) return null;
  try {
    const parsed: unknown = JSON.parse(raw);
    return parsed !== null && typeof parsed === "object" && !Array.isArray(parsed)
      ? (parsed as Record<string, unknown>)
      : null;
  } catch {
    return null;
  }
}

function finiteIn(v: unknown, min: number, max: number): number | null {
  return typeof v === "number" && Number.isFinite(v) && v >= min && v <= max ? v : null;
}

function safeInt(v: unknown, min = 0): number | null {
  return typeof v === "number" && Number.isInteger(v) && v >= min && v <= MAX_SAFE_INT ? v : null;
}

function batchNumber(
  caps: Map<string, Capability>,
  id: string,
  batchAt: number,
  min: number,
  max: number,
): number | null {
  const c = caps.get(id);
  if (!c || c.reported_at !== batchAt) return null;
  return finiteIn(c.value, min, max);
}

/**
 * Parse GPU scan and per-GPU readings from a device's capabilities map.
 *
 * A GPU group is included only when `x.host.gpu-scan` is non-null/valid and
 * `info.reported_at === gpu-scan.reported_at` (same ingest batch). Numeric
 * members must also match that batch timestamp and pass range validation.
 * GPU timestamps are never compared with CPU or disk timestamps.
 */
export function readGpus(caps: Map<string, Capability>): GpuSnapshot {
  const scanCap = caps.get(GPU_SCAN_ID);
  if (!scanCap || scanCap.reported_at === null) {
    return { scan: null, gpus: [] };
  }
  const scanObj = parseJsonObject(scanCap.value);
  if (!scanObj || scanObj.v !== 1) {
    return { scan: null, gpus: [] };
  }
  const n = safeInt(scanObj.n, 0);
  const more = safeInt(scanObj.more ?? 0, 0);
  if (n === null || n > 4 || more === null || more > 255) {
    return { scan: null, gpus: [] };
  }
  const scan: GpuScan = { v: 1, n, more, reportedAt: scanCap.reported_at };
  if (scan.n === 0) {
    return { scan, gpus: [] };
  }

  const rawIds: string[] = [];
  for (const id of caps.keys()) {
    const m = GPU_CAP.exec(id);
    if (m?.[1] && m[2] === "info") {
      rawIds.push(m[1]);
    }
  }
  rawIds.sort();

  const gpus: Gpu[] = [];
  for (const id of rawIds) {
    const infoCap = caps.get(`x.host.gpu-${id}-info`);
    if (!infoCap || infoCap.reported_at !== scan.reportedAt) continue;
    const info = parseJsonObject(infoCap.value);
    if (!info || info.v !== 1) continue;

    const model = typeof info.model === "string" ? info.model.trim() : "";
    const vendor = typeof info.vendor === "string" && VENDORS.has(info.vendor) ? (info.vendor as GpuVendor) : null;
    const kind = typeof info.kind === "string" && KINDS.has(info.kind) ? (info.kind as GpuKind) : null;
    const mem = typeof info.mem === "string" && MEM_KINDS.has(info.mem) ? (info.mem as GpuMemKind) : null;
    const state = typeof info.state === "string" && STATES.has(info.state) ? (info.state as GpuState) : null;
    const src = typeof info.src === "string" && SOURCES.has(info.src) ? (info.src as GpuUtilSource) : null;
    if (!model || model.length > 40 || !vendor || !kind || !mem || !state || !src) continue;

    if (info.driver !== undefined && (typeof info.driver !== "string" || info.driver.trim().length > 24)) {
      continue;
    }
    const driver =
      typeof info.driver === "string" && info.driver.trim() ? info.driver.trim() : null;
    const vramTotal = mem === "dedicated" ? safeInt(info.vram_total, 1) : null;
    const powerLimit = finiteIn(info.power_limit, 0.0001, 100_000);
    const clockMax = finiteIn(info.clock_max, 0, 100_000);

    const inactive = state === "asleep" || state === "unavailable";
    const utilization = inactive
      ? null
      : batchNumber(caps, `x.host.gpu-${id}-utilization`, scan.reportedAt, 0, 100);
    const awake =
      inactive || vendor !== "intel"
        ? null
        : batchNumber(caps, `x.host.gpu-${id}-awake`, scan.reportedAt, 0, 100);
    const rawVramUsed =
      inactive || mem !== "dedicated"
        ? null
        : batchNumber(caps, `x.host.gpu-${id}-vram-used`, scan.reportedAt, 0, MAX_SAFE_INT);
    const vramUsed =
      rawVramUsed !== null &&
      Number.isInteger(rawVramUsed) &&
      vramTotal !== null &&
      rawVramUsed <= vramTotal
        ? rawVramUsed
        : null;
    const vramPercent =
      vramUsed !== null && vramTotal !== null && vramTotal > 0
        ? (vramUsed / vramTotal) * 100
        : null;
    const rawSharedUsed = inactive
      ? null
      : batchNumber(caps, `x.host.gpu-${id}-shared-used`, scan.reportedAt, 0, MAX_SAFE_INT);
    const sharedUsed = rawSharedUsed !== null && Number.isInteger(rawSharedUsed) ? rawSharedUsed : null;
    const temperature = inactive
      ? null
      : batchNumber(caps, `x.host.gpu-${id}-temperature`, scan.reportedAt, -50, 200);
    const power = inactive
      ? null
      : batchNumber(caps, `x.host.gpu-${id}-power`, scan.reportedAt, 0, 100_000);
    const clock = inactive
      ? null
      : batchNumber(caps, `x.host.gpu-${id}-clock`, scan.reportedAt, 0, 100_000);

    const loadKind: Gpu["loadKind"] =
      utilization !== null ? "utilization" : awake !== null ? "awake" : "none";

    gpus.push({
      id,
      label: model,
      model,
      vendor,
      driver,
      kind,
      mem,
      state,
      src,
      loadKind,
      utilization,
      awake,
      vramUsed,
      vramTotal,
      vramPercent,
      sharedUsed,
      temperature,
      power,
      powerLimit,
      clock,
      clockMax,
      reportedAt: scan.reportedAt,
    });
  }

  // Disambiguate duplicate model names with the shortest distinguishing ID prefix.
  const byModel = new Map<string, Gpu[]>();
  for (const g of gpus) {
    const list = byModel.get(g.model) ?? [];
    list.push(g);
    byModel.set(g.model, list);
  }
  for (const group of byModel.values()) {
    if (group.length < 2) continue;
    let prefixLen = 4;
    for (let k = 1; k <= 12; k++) {
      const seen = new Set(group.map((g) => g.id.slice(0, k)));
      if (seen.size === group.length) {
        prefixLen = k;
        break;
      }
    }
    for (const g of group) {
      g.label = `${g.model} (${g.id.slice(0, prefixLen)})`;
    }
  }

  return { scan, gpus };
}

/**
 * Evaluate GPU health signals: temperature only (90 °C warn, 100 °C crit, 3 °C hysteresis).
 * Utilization, awake, VRAM, shared memory, power, and clock never raise signals.
 */
export function gpuSignals(
  caps: Map<string, Capability>,
  previous?: HysteresisMemory,
): Signal[] {
  const { scan, gpus } = readGpus(caps);
  if (!scan) return [];
  const out: Signal[] = [];
  for (const g of gpus) {
    if (g.state === "asleep" || g.state === "unavailable" || g.temperature === null) {
      continue;
    }
    const key = `gpu-${g.id}-temperature` as SignalKey;
    const level = levelWithHysteresis(g.temperature, GPU_TEMP_THRESHOLD, previous?.[key]);
    out.push({
      key,
      level,
      phrase: `${g.label} ${Math.round(g.temperature)}\u00a0°C`,
    });
  }
  return out;
}

/** Format a dedicated VRAM pair such as "5.0 / 24 GiB". */
export function formatVramPair(used: number, total: number): string {
  const totalStr = bytes(total, "B", true);
  const parts = totalStr.split("\u00a0");
  const unit = parts[1] ?? "B";
  const scale =
    unit === "PiB"
      ? 1024 ** 5
      : unit === "TiB"
        ? 1024 ** 4
        : unit === "GiB"
          ? 1024 ** 3
          : unit === "MiB"
            ? 1024 ** 2
            : unit === "KiB"
              ? 1024
              : 1;
  const u = used / scale;
  const t = total / scale;
  const fmt = (v: number) => (scale === 1 ? String(Math.round(v)) : v < 10 ? v.toFixed(1) : String(Math.round(v)));
  return `${fmt(u)} / ${fmt(t)}\u00a0${unit}`;
}

/**
 * One concise overview line for HostTile. Never mixes cards.
 *
 * - Single GPU with utilization: "GPU 47%" (+ " · 5.0 / 24 GiB" when dedicated VRAM exists)
 * - Multiple GPUs with utilization: "2 GPUs · busiest 78%"
 * - No utilization anywhere, awake present: "GPU · powered up 12%"
 * - Otherwise null.
 */
export function gpuSummary(caps: Map<string, Capability>): string | null {
  const { scan, gpus } = readGpus(caps);
  if (!scan || gpus.length === 0) return null;

  const withUtil = gpus.filter((g) => g.utilization !== null);
  if (withUtil.length > 0) {
    if (gpus.length === 1) {
      const g = gpus[0]!;
      const base = `GPU ${percent(g.utilization!)}`;
      if (g.mem === "dedicated" && g.vramUsed !== null && g.vramTotal !== null) {
        return `${base} · ${formatVramPair(g.vramUsed, g.vramTotal)}`;
      }
      return base;
    }
    const busiest = Math.max(...withUtil.map((g) => g.utilization!));
    return `${gpus.length} GPUs · busiest ${percent(busiest)}`;
  }

  const withAwake = gpus.filter((g) => g.awake !== null);
  if (withAwake.length > 0) {
    const busiest = Math.max(...withAwake.map((g) => g.awake!));
    return gpus.length === 1
      ? `GPU · powered up ${percent(busiest)}`
      : `${gpus.length} GPUs · powered up ${percent(busiest)}`;
  }

  return null;
}

export type GpuLoadSeriesKind = "awake" | "utilization";
export type LoadSeriesMemory = Record<string, GpuLoadSeriesKind>;

const hostLoadKindMemory = new Map<number, LoadSeriesMemory>();

/** Clear remembered per-host GPU load series kinds (for tests). */
export function clearGpuLoadKindMemory(): void {
  hostLoadKindMemory.clear();
}

function explicitLoadSeriesKind(gpu: Gpu): GpuLoadSeriesKind | null {
  if (gpu.driver === "i915" || gpu.driver === "xe") return "awake";
  if (gpu.src === "pdh-engine" || gpu.driver === "dxgi" || gpu.utilization !== null) {
    return "utilization";
  }
  if (gpu.awake !== null) return "awake";
  return null;
}

/**
 * Select which load history series a GPU uses:
 * - Linux Intel i915/xe report RC6 residency ("awake") rather than utilization.
 * - Windows DXGI/PDH and all other providers report utilization ("utilization").
 * - When a degraded record drops `driver` and a reading is temporarily absent
 *   (`src: "none"`, `utilization: null`, `awake: null`), retain `remembered`
 *   so an Intel PDH GPU never flips back to `-awake` mid-gap.
 */
export function gpuLoadSeriesKind(
  gpu: Gpu,
  remembered?: GpuLoadSeriesKind,
): GpuLoadSeriesKind {
  const explicit = explicitLoadSeriesKind(gpu);
  if (explicit) return explicit;
  if (remembered) return remembered;
  if (gpu.vendor === "intel") return "awake";
  return "utilization";
}

/** Purely update per-GPU load series memory from any explicit provider/driver/metric evidence. */
export function rememberGpuLoadKinds(
  gpus: Gpu[],
  previous?: LoadSeriesMemory,
): LoadSeriesMemory {
  const next: LoadSeriesMemory = { ...(previous ?? {}) };
  for (const g of gpus) {
    const explicit = explicitLoadSeriesKind(g);
    if (explicit) {
      next[g.id] = explicit;
    }
  }
  return next;
}

/** Update and return the sticky per-host load series memory for `deviceId`. */
export function rememberHostGpuLoadKinds(deviceId: number, gpus: Gpu[]): LoadSeriesMemory {
  const prev = hostLoadKindMemory.get(deviceId);
  const next = rememberGpuLoadKinds(gpus, prev);
  if (hostLoadKindMemory.size >= 256 && !hostLoadKindMemory.has(deviceId)) {
    const oldest = hostLoadKindMemory.keys().next().value;
    if (oldest !== undefined) hostLoadKindMemory.delete(oldest);
  }
  hostLoadKindMemory.set(deviceId, next);
  return next;
}

/**
 * History capability IDs for the GPU section (at most three per GPU).
 *
 * Derived from GPU provider/driver metadata and remembered load kind so a
 * degraded 958-byte record (dropped `driver`) combined with a transient null
 * or unavailable sample never changes the telemetry window key or discards
 * chart history.
 */
export function gpuHistoryIds(gpus: Gpu[], remembered?: LoadSeriesMemory): string[] {
  const ids: string[] = [];
  for (const g of gpus) {
    const loadKind = gpuLoadSeriesKind(g, remembered?.[g.id]);
    ids.push(
      loadKind === "awake"
        ? `x.host.gpu-${g.id}-awake`
        : `x.host.gpu-${g.id}-utilization`,
    );

    if (g.mem === "dedicated") {
      ids.push(`x.host.gpu-${g.id}-vram-used`);
    } else if (g.vendor === "apple") {
      ids.push(`x.host.gpu-${g.id}-shared-used`);
    }

    if (g.vendor !== "intel" && g.vendor !== "apple") {
      ids.push(`x.host.gpu-${g.id}-temperature`);
    }
  }
  return ids;
}

/** Deterministic signature for hostHealth.ts change detection. */
export function gpuSignature(caps: Map<string, Capability>): string {
  const scanCap = caps.get(GPU_SCAN_ID);
  const parts: string[] = [
    scanCap ? `${String(scanCap.value)}@${scanCap.reported_at ?? "null"}` : "none",
  ];
  const entries = [...caps.entries()]
    .filter(([id]) => {
      const m = GPU_CAP.exec(id);
      return !!m?.[1] && (m[2] === "info" || m[2] === "temperature");
    })
    .sort(([a], [b]) => a.localeCompare(b));
  for (const [id, c] of entries) {
    parts.push(`${id}=${String(c.value)}@${c.reported_at ?? "null"}`);
  }
  return parts.join(";");
}

const SUFFIX_LABEL: Record<string, string> = {
  info: "Info",
  utilization: "Utilization",
  awake: "Powered up",
  "vram-used": "VRAM used",
  "shared-used": "Shared memory",
  temperature: "Temperature",
  power: "Power",
  clock: "Clock",
};

/** Human-readable label for a GPU capability ID. */
export function gpuLabel(id: string): string | null {
  if (id === GPU_SCAN_ID) return "GPU scan";
  const m = GPU_CAP.exec(id);
  if (!m?.[1] || !m[2]) return null;
  const suffix = SUFFIX_LABEL[m[2]];
  if (!suffix) return null;
  return `GPU (${m[1].slice(0, 6)}) · ${suffix}`;
}
