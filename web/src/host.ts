// The computer page's model: which readings exist, what is healthy, and how
// to say it. Thresholds, coverage rules and hysteresis live here and nowhere else.

import type { Capability, Device, Point } from "./api";
import { DRIVE_CAP, driveSignals } from "./driveHealth.ts";
import { bytes, percent } from "./format.ts";
import { GPU_CAP, gpuSignals } from "./gpu.ts";

export const HOST = {
  cpu: "x.host.cpu-percent",
  cpuCount: "x.host.cpu-count",
  cpuModel: "x.host.cpu-model",
  osVersion: "x.host.os-version",
  load1: "x.host.load-1",
  load5: "x.host.load-5",
  load15: "x.host.load-15",
  memory: "x.host.memory-percent",
  memoryUsed: "x.host.memory-used",
  memoryTotal: "x.host.memory-total",
  swapUsed: "x.host.swap-used",
  swapTotal: "x.host.swap-total",
  diskFree: "x.host.disk-free",
  diskUsed: "x.host.disk-used",
  diskTotal: "x.host.disk-total",
  rx: "x.host.network-rx",
  tx: "x.host.network-tx",
  read: "x.host.disk-read",
  write: "x.host.disk-write",
  agents: "x.host.agents",
  agentVersion: "x.host.agent-version",
  agentPlatform: "x.host.agent-platform",
  agentBuild: "x.host.agent-build",
  agentUpdateMode: "x.host.agent-update-mode",
  agentUpdate: "x.host.agent-update",
  agentUpdateVersion: "x.host.agent-update-version",
  agentUpdateCode: "x.host.agent-update-code",
} as const;

export const AGENT_PREFIX = "x.host.agents-";

/** Dedicated trailing five-minute CPU evaluation parameters, independent of chart range. */
export const CPU_WINDOW_MS = 300_000;
export const CPU_BUCKET_MS = 10_000;
export const CPU_BUCKETS = 30;
/** Require at least 4 of 5 minutes (80%) populated before issuing a 5-min CPU verdict. */
export const CPU_MIN_COVERAGE_MS = 240_000;
/** Expire cached CPU window if no successful fetch for 45 s or newest sample older than 90 s. */
export const CPU_FETCH_TTL_MS = 45_000;
export const CPU_SAMPLE_TTL_MS = 90_000;

/**
 * The agent may report its logical CPU count, CPU model and OS version.
 * Until it reports logical CPUs, load has no reference: never substitute the
 * browser's own core count.
 */
const CORES = /^x\.host\.(cpu-?(count|cores|logical)|cores|cpus|logical-?cpus?|ncpus?)$/;
const CPU_MODEL = /^x\.host\.cpu-model$/;
const OS_VERSION = /^x\.host\.os-version$/;
const UPTIME = /^x\.host\.uptime$/;

export type Level = "ok" | "warn" | "crit";

export interface Threshold {
  warn: number;
  /** Drop strictly below this to clear a warning, preventing boundary flicker. */
  warnClear: number;
  crit: number;
  /** Drop strictly below this to step down from critical. */
  critClear: number;
}

/** Warning and critical thresholds with hysteresis clear bands. */
export const THRESHOLDS: Record<"disk" | "memory" | "swap" | "load" | "cpu", Threshold> = {
  disk: { warn: 85, warnClear: 84, crit: 95, critClear: 94 },
  memory: { warn: 80, warnClear: 78, crit: 90, critClear: 88 },
  swap: { warn: 25, warnClear: 22, crit: 75, critClear: 72 },
  load: { warn: 1, warnClear: 0.9, crit: 2, critClear: 1.8 },
  cpu: { warn: 80, warnClear: 77, crit: 95, critClear: 92 },
};

export type SignalKey = keyof typeof THRESHOLDS | `disk-${string}` | `drive-${string}` | `gpu-${string}`;

export const LEVEL_WORD: Record<Level, string> = { ok: "Normal", warn: "High", crit: "Critical" };

export interface Signal {
  key: SignalKey;
  level: Level;
  /** "Disk 96% full": a measured fact, no diagnosis. */
  phrase: string;
}

export type CpuCoverageStatus = "ready" | "partial" | "collecting" | "unavailable";

export interface CpuWindowState {
  status: CpuCoverageStatus;
  /** Sample-weighted mean over the trailing 300 s window when points exist. */
  mean: number | null;
  /** Populated duration inside the 300 s window, in ms. */
  coveredMs: number;
  /** Latest sample bucket midpoint, or null if no points. */
  lastSampleAt: number | null;
  /** When this window was last successfully fetched from the gateway. */
  fetchedAt: number | null;
  samples: number;
}

export interface HostHealth {
  signals: Signal[];
  cpu: CpuWindowState;
  /** True only when CPU 5-min history is ready (not partial/collecting/stale) and no signal is elevated. */
  canClaimHealthy: boolean;
  evaluatedAt: number;
}

export type HysteresisMemory = Partial<Record<SignalKey, Level>>;

export function hostCapabilities(device: Device): Map<string, Capability> {
  const map = new Map<string, Capability>();
  for (const e of device.endpoints) for (const c of e.capabilities) if (/^x\.(host|conol)\./.test(c.id)) map.set(c.id, c);
  return map;
}

// Reserve dynamic storage ids even when their readings have been cleared.
// Otherwise the generic endpoint renderer also requests their history.
export const VOLUME_METRIC = /^x\.host\.(disk-[a-z0-9_-]+)-(mount|free|used|total)$/;

const STORAGE_METRIC = new Set<string>([HOST.diskFree, HOST.diskUsed, HOST.diskTotal]);

export function isHostStorage(id: string): boolean {
  return STORAGE_METRIC.has(id) || VOLUME_METRIC.test(id);
}

export function isHost(device: Device): boolean {
  return device.endpoints.some((e) =>
    e.capabilities.some((c) => c.id === HOST.cpu || c.id === HOST.memory || isHostStorage(c.id)),
  );
}

const num = (c: Capability | undefined) => (c && typeof c.value === "number" && Number.isFinite(c.value) ? c.value : null);
const text = (c: Capability | undefined) => (c && typeof c.value === "string" && c.value.trim() ? c.value.trim() : null);

export function reading(caps: Map<string, Capability>, id: string): number | null {
  return num(caps.get(id));
}

export function coreCapability(caps: Map<string, Capability>): Capability | undefined {
  return caps.get(HOST.cpuCount) ?? [...caps.values()].find((c) => CORES.test(c.id));
}

export function cores(caps: Map<string, Capability>): number | null {
  const n = num(coreCapability(caps));
  return n !== null && n >= 1 ? Math.round(n) : null;
}

/** Ids the host view draws. Anything else stays in the generic panels. */
export function consumed(caps: Map<string, Capability>): Set<string> {
  const ids = new Set<string>(Object.values(HOST));
  for (const id of caps.keys()) {
    if (
      VOLUME_METRIC.test(id) ||
      id.startsWith("x.conol.") ||
      id.startsWith(AGENT_PREFIX) ||
      DRIVE_CAP.test(id) ||
      GPU_CAP.test(id) ||
      CORES.test(id) ||
      CPU_MODEL.test(id) ||
      OS_VERSION.test(id) ||
      UPTIME.test(id)
    ) {
      ids.add(id);
    }
  }
  return ids;
}

export function agentKinds(caps: Map<string, Capability>): Capability[] {
  return [...caps.values()].filter((c) => c.id.startsWith(AGENT_PREFIX));
}

/** Harmonise CLI process names with Conol session names on the web side. */
const KIND_LABEL: Record<string, string> = {
  "x.host.agents-claude": "Claude Code",
};

export function agentKindLabel(c: Capability): string {
  return KIND_LABEL[c.id] ?? c.label ?? c.id;
}

/** Persistent colour token per coding-agent kind so rank changes never recolour history. */
const KIND_TONE: Record<string, string> = {
  "x.host.agents-claude": "s1",
  "x.host.agents-codex": "s2",
  "x.host.agents-cursor-agent": "s3",
  "x.host.agents-agy": "s4",
  "x.host.agents-opencode": "s5",
  "x.host.agents-grok": "s6",
  "x.host.agents-gemini": "s6",
  "x.host.agents-aider": "s6",
};
const FALLBACK_TONES = ["s1", "s2", "s3", "s4", "s5", "s6"];

export function agentTone(id: string): string {
  const mapped = KIND_TONE[id];
  if (mapped) return mapped;
  let h = 0;
  for (let i = 0; i < id.length; i++) h = (h * 31 + id.charCodeAt(i)) >>> 0;
  return FALLBACK_TONES[h % FALLBACK_TONES.length]!;
}

/**
 * Evaluate a reading against its warn/crit thresholds using hysteresis so
 * values hovering near a boundary (e.g. a disk at 94.8–95.1%) do not flap.
 */
export function levelWithHysteresis(value: number, t: Threshold, previous?: Level): Level {
  if (previous === "crit") {
    if (value >= t.critClear) return "crit";
    return value >= t.warnClear ? "warn" : "ok";
  }
  if (previous === "warn") {
    if (value >= t.crit) return "crit";
    return value >= t.warnClear ? "warn" : "ok";
  }
  return value >= t.crit ? "crit" : value >= t.warn ? "warn" : "ok";
}

/**
 * Evaluate a dedicated trailing 300 s CPU telemetry response.
 * Only buckets whose midpoints fall strictly inside [to - 300 s, to] count,
 * weighted by sample count. Coverage below 4 min reports "partial" / "collecting".
 */
export function evaluateCpuWindow(
  points: Point[] | undefined,
  from: number,
  to: number,
  bucketMs: number,
  fetchedAt: number | null,
  now: number,
  failed = false,
): CpuWindowState {
  if (failed || (fetchedAt !== null && now - fetchedAt > CPU_FETCH_TTL_MS)) {
    return { status: "unavailable", mean: null, coveredMs: 0, lastSampleAt: null, fetchedAt, samples: 0 };
  }
  if (fetchedAt === null || !points || points.length === 0) {
    return { status: "collecting", mean: null, coveredMs: 0, lastSampleAt: null, fetchedAt, samples: 0 };
  }
  const cutoff = Math.max(from, to - CPU_WINDOW_MS);
  let sum = 0;
  let samples = 0;
  let populated = 0;
  let lastSampleAt: number | null = null;
  for (const p of points) {
    if (p.t >= cutoff && p.t <= to && p.n > 0) {
      sum += p.v * p.n;
      samples += p.n;
      populated++;
      if (lastSampleAt === null || p.t > lastSampleAt) lastSampleAt = p.t;
    }
  }
  if (!samples || lastSampleAt === null) {
    return { status: "collecting", mean: null, coveredMs: 0, lastSampleAt: null, fetchedAt, samples: 0 };
  }
  if (now - lastSampleAt > CPU_SAMPLE_TTL_MS) {
    return { status: "unavailable", mean: null, coveredMs: 0, lastSampleAt, fetchedAt, samples };
  }
  const mean = sum / samples;
  const coveredMs = Math.min(CPU_WINDOW_MS, populated * bucketMs);
  const status: CpuCoverageStatus = coveredMs >= CPU_MIN_COVERAGE_MS ? "ready" : "partial";
  return { status, mean, coveredMs, lastSampleAt, fetchedAt, samples };
}

export function cpuCoverageLabel(cpu: CpuWindowState): string | null {
  if (cpu.status === "ready") return null;
  if (cpu.status === "collecting") return "Collecting CPU history";
  if (cpu.status === "unavailable") return "CPU history unavailable";
  const mins = Math.max(1, Math.round(cpu.coveredMs / 60_000));
  return `Partial · ${mins} min`;
}

interface Volume {
  key: "disk" | `disk-${string}`;
  mount: string;
  label: string;
  free: number;
  total: number;
  used: number;
  percentUsed: number;
}

export function hostVolumes(caps: Map<string, Capability>): Volume[] {
  const volumes: Volume[] = [];
  const windows = /windows/i.test(osVersion(caps) ?? "");
  const rootTime = caps.get(HOST.diskFree)?.reported_at;
  const add = (key: Volume["key"], mount: string) => {
    const free = reading(caps, `x.host.${key}-free`);
    const total = reading(caps, `x.host.${key}-total`);
    if (free === null || !total || free < 0 || free > total) return;
    const used = total - free;
    const label = key === "disk" ? (windows ? "System drive" : "Root volume · /") : `Volume ${mount}`;
    volumes.push({ key, mount, label, free, total, used, percentUsed: (used / total) * 100 });
  };
  add("disk", "/");
  for (const [id, cap] of caps) {
    const match = VOLUME_METRIC.exec(id);
    if (!match || match[2] !== "mount" || typeof cap.value !== "string") continue;
    if (!(cap.value.startsWith("/") || /^[A-Z]:\\$/.test(cap.value))) continue;
    // Ingest timestamps the entire batch together. Keep offline devices'
    // last complete sample but discard mixed or retired mount readings.
    const time = cap.reported_at;
    if (time == null || (rootTime != null && time !== rootTime)) continue;
    const key = match[1] as `disk-${string}`;
    if (["free", "total"].some((suffix) => caps.get(`x.host.${key}-${suffix}`)?.reported_at !== time)) continue;
    add(key, cap.value);
  }
  return volumes.sort((a, b) => (a.key === "disk" ? -1 : b.key === "disk" ? 1 : a.mount < b.mount ? -1 : a.mount > b.mount ? 1 : 0));
}

export function swapPercent(caps: Map<string, Capability>): number | null {
  const used = reading(caps, HOST.swapUsed);
  const total = reading(caps, HOST.swapTotal);
  return used !== null && total ? (used / total) * 100 : null;
}

export function loadRatio(caps: Map<string, Capability>): number | null {
  const load = reading(caps, HOST.load5);
  const n = cores(caps);
  return load !== null && n ? load / n : null;
}

/**
 * Pure signal evaluation against hysteresis memory.
 * CPU only produces a 5-min alert when the dedicated 300 s window is ready.
 */
export function signals(
  caps: Map<string, Capability>,
  cpuMean: number | null = null,
  previous?: HysteresisMemory,
  now = Date.now(),
): Signal[] {
  const out: Signal[] = [];
  const volumes = hostVolumes(caps);
  for (const { key, mount, percentUsed } of volumes) {
    out.push({
      key,
      level: levelWithHysteresis(percentUsed, THRESHOLDS.disk, previous?.[key]),
      phrase: `Disk ${volumes.length > 1 || mount !== "/" ? mount + " " : ""}${percent(percentUsed)} full`,
    });
  }
  for (const ds of driveSignals(caps, previous, now)) {
    out.push(ds);
  }
  const memory = reading(caps, HOST.memory);
  if (memory !== null) {
    out.push({
      key: "memory",
      level: levelWithHysteresis(memory, THRESHOLDS.memory, previous?.memory),
      phrase: `RAM ${percent(memory)} used`,
    });
  }
  const swap = swapPercent(caps);
  if (swap !== null) {
    out.push({
      key: "swap",
      level: levelWithHysteresis(swap, THRESHOLDS.swap, previous?.swap),
      phrase: `Swap ${percent(swap)} in use`,
    });
  }
  const ratio = loadRatio(caps);
  if (ratio !== null) {
    out.push({
      key: "load",
      level: levelWithHysteresis(ratio, THRESHOLDS.load, previous?.load),
      phrase: `5 min load ${ratio.toFixed(1)}× cores`,
    });
  }
  if (cpuMean !== null) {
    out.push({
      key: "cpu",
      level: levelWithHysteresis(cpuMean, THRESHOLDS.cpu, previous?.cpu),
      phrase: `CPU ${percent(cpuMean)} over 5 min`,
    });
  }
  out.push(...gpuSignals(caps, previous));
  return out;
}

/**
 * Pure evaluation of a host's health and updated hysteresis state.
 * Call once per new observation (outside render) so every view shares one result.
 */
export function evaluateHostHealth(
  caps: Map<string, Capability>,
  cpu: CpuWindowState,
  previous: HysteresisMemory | undefined,
  now: number,
): { health: HostHealth; nextLevels: HysteresisMemory } {
  const readyCpuMean = cpu.status === "ready" ? cpu.mean : null;
  const list = signals(caps, readyCpuMean, previous, now);
  // Retain fixed-signal and GPU hysteresis memory; drop volume and drive keys when absent, stale or replaced.
  const nextLevels: HysteresisMemory = {};
  for (const k of Object.keys(previous ?? {}) as SignalKey[]) {
    if (!k.startsWith("disk-") && !k.startsWith("drive-")) nextLevels[k] = previous?.[k];
  }
  for (const s of list) nextLevels[s.key] = s.level;
  const hasCpuCap = caps.has(HOST.cpu);
  const canClaimHealthy = (!hasCpuCap || cpu.status === "ready") && offenders(list).length === 0;
  return {
    health: { signals: list, cpu, canClaimHealthy, evaluatedAt: now },
    nextLevels,
  };
}

const RANK: Record<Level, number> = { crit: 0, warn: 1, ok: 2 };
/** Within one level: volume fullness, then drive health, then memory, then compute, then GPU. */
function signalOrder(key: SignalKey): number {
  if (key === "disk" || key.startsWith("disk-")) return 0;
  if (key.startsWith("drive-")) return 1;
  if (key === "memory") return 2;
  if (key === "swap") return 3;
  if (key === "load") return 4;
  if (key === "cpu") return 5;
  return 6;
}

export function worst(list: Signal[]): Level {
  return list.reduce<Level>((w, s) => (RANK[s.level] < RANK[w] ? s.level : w), "ok");
}

/** The offenders, worst first. Empty when healthy. */
export function offenders(list: Signal[]): Signal[] {
  return list
    .filter((s) => s.level !== "ok")
    .sort(
      (a, b) =>
        RANK[a.level] - RANK[b.level] ||
        signalOrder(a.key) - signalOrder(b.key) ||
        a.key.localeCompare(b.key),
    );
}

export function signal(list: Signal[], key: SignalKey): Signal | undefined {
  return list.find((s) => s.key === key);
}

/** Headline for the verdict banner; avoid claiming active pressure from allocated swap alone. */
export function verdictHeadline(bad: Signal[]): string {
  if (!bad.length) return "";
  const top = worst(bad);
  if (top === "crit") {
    const onlySwapCrit = bad.every((s) => s.level !== "crit" || s.key === "swap");
    return onlySwapCrit ? "High swap allocation" : "Under pressure";
  }
  return "Running high";
}

/** Tidy raw CPU brand strings like "13th Gen Intel(R) Core(TM) i5-13420H" → "Intel Core i5-13420H". */
export function cleanCpuModel(raw: string): string {
  return raw
    .replace(/\((?:R|TM|C)\)|[®™]/gi, "")
    .replace(/^\d+(?:st|nd|rd|th)\s+Gen\s+/i, "")
    .replace(/\s+/g, " ")
    .trim();
}

export function osVersion(caps: Map<string, Capability>): string | null {
  return text(caps.get(HOST.osVersion) ?? [...caps.values()].find((c) => OS_VERSION.test(c.id)));
}

export function isMacOs(caps: Map<string, Capability>): boolean {
  const os = osVersion(caps);
  return os !== null && /macOS|Darwin/i.test(os);
}

/** Show the identity reported by the host, including tidied CPU model and non-breaking OS version. */
export function identity(caps: Map<string, Capability>): string {
  const parts: string[] = [];
  const rawModel = text(caps.get(HOST.cpuModel) ?? [...caps.values()].find((c) => CPU_MODEL.test(c.id)));
  if (rawModel) parts.push(cleanCpuModel(rawModel));
  const n = cores(caps);
  if (n) parts.push(`${n} cores`);
  const memory = reading(caps, HOST.memoryTotal);
  if (memory) parts.push(`${bytes(memory, "B", true).replace(/\.0+(?=\u00a0)/, "")} RAM`);
  const disk = reading(caps, HOST.diskTotal);
  const count = hostVolumes(caps).length;
  if (count > 1) parts.push(`${count} volumes`);
  else if (disk) parts.push(`${bytes(disk)} disk`);
  const os = osVersion(caps);
  if (os) parts.push(os.replace(/^(\S+)\s+(\d)/, "$1\u00a0$2"));
  const agentVer = text(caps.get(HOST.agentVersion));
  if (agentVer) parts.push(`agent\u00a0${agentVer}`);
  return parts.join(" · ");
}
