// The computer page's model: which readings exist, what is healthy, and how
// to say it. Thresholds live here and nowhere else.

import type { Capability, Device, Point } from "./api";
import { bytes, percent } from "./format";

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
} as const;

export const AGENT_PREFIX = "x.host.agents-";

/**
 * The agent may report its logical CPU count. Until it does, load has no
 * reference: never substitute the browser's own core count.
 */
const CORES = /^x\.host\.(cpu-?(count|cores|logical)|cores|cpus|logical-?cpus?|ncpus?)$/;

export type Level = "ok" | "warn" | "crit";

/** Warning and critical thresholds, compared with `>=`. */
export const THRESHOLDS = {
  disk: { warn: 85, crit: 95 },
  memory: { warn: 80, crit: 90 },
  swap: { warn: 25, crit: 75 },
  load: { warn: 1, crit: 2 },
  cpu: { warn: 80, crit: 95 },
} as const;

export type SignalKey = keyof typeof THRESHOLDS;

export const LEVEL_WORD: Record<Level, string> = { ok: "Normal", warn: "High", crit: "Critical" };

export interface Signal {
  key: SignalKey;
  level: Level;
  /** "Disk 96% full": a measured fact, no diagnosis. */
  phrase: string;
}

export function hostCapabilities(device: Device): Map<string, Capability> {
  const map = new Map<string, Capability>();
  for (const e of device.endpoints) for (const c of e.capabilities) if (c.id.startsWith("x.host.")) map.set(c.id, c);
  return map;
}

export function isHost(device: Device): boolean {
  return device.endpoints.some((e) => e.capabilities.some((c) => c.id === HOST.cpu || c.id === HOST.memory));
}

const num = (c: Capability | undefined) => (c && typeof c.value === "number" && Number.isFinite(c.value) ? c.value : null);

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
  for (const id of caps.keys()) if (id.startsWith(AGENT_PREFIX) || CORES.test(id)) ids.add(id);
  return ids;
}

export function agentKinds(caps: Map<string, Capability>): Capability[] {
  return [...caps.values()].filter((c) => c.id.startsWith(AGENT_PREFIX));
}

function level(value: number, t: { warn: number; crit: number }): Level {
  return value >= t.crit ? "crit" : value >= t.warn ? "warn" : "ok";
}

/** Mean of the readings in the last `ms` of a series. */
export function recentMean(points: Point[], ms: number): number | null {
  const last = points[points.length - 1];
  if (!last) return null;
  let sum = 0;
  let n = 0;
  for (const p of points) {
    if (p.t >= last.t - ms) {
      sum += p.v * p.n;
      n += p.n;
    }
  }
  return n ? sum / n : null;
}

export function diskUsedPercent(caps: Map<string, Capability>): number | null {
  const free = reading(caps, HOST.diskFree);
  const total = reading(caps, HOST.diskTotal);
  return free !== null && total ? ((total - free) / total) * 100 : null;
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
 * Every signal that has the readings it needs. CPU is judged on its
 * five-minute mean, so it only counts when history is at hand; load uses the
 * five-minute average the OS already smooths, and only with a core count.
 */
export function signals(caps: Map<string, Capability>, cpuMean: number | null = null): Signal[] {
  const out: Signal[] = [];
  const disk = diskUsedPercent(caps);
  if (disk !== null) out.push({ key: "disk", level: level(disk, THRESHOLDS.disk), phrase: `Disk ${percent(disk)} full` });
  const memory = reading(caps, HOST.memory);
  if (memory !== null) out.push({ key: "memory", level: level(memory, THRESHOLDS.memory), phrase: `Memory ${percent(memory)} used` });
  const swap = swapPercent(caps);
  if (swap !== null) out.push({ key: "swap", level: level(swap, THRESHOLDS.swap), phrase: `Swap ${percent(swap)} in use` });
  const ratio = loadRatio(caps);
  if (ratio !== null) out.push({ key: "load", level: level(ratio, THRESHOLDS.load), phrase: `Load ${ratio.toFixed(1)}× cores` });
  if (cpuMean !== null) out.push({ key: "cpu", level: level(cpuMean, THRESHOLDS.cpu), phrase: `CPU ${percent(cpuMean)} over 5 min` });
  return out;
}

const RANK: Record<Level, number> = { crit: 0, warn: 1, ok: 2 };
/** Within one level: running out of space first, then memory, then compute. */
const ORDER: SignalKey[] = ["disk", "memory", "swap", "load", "cpu"];

export function worst(list: Signal[]): Level {
  return list.reduce<Level>((w, s) => (RANK[s.level] < RANK[w] ? s.level : w), "ok");
}

/** The offenders, worst first. Empty when healthy. */
export function offenders(list: Signal[]): Signal[] {
  return list
    .filter((s) => s.level !== "ok")
    .sort((a, b) => RANK[a.level] - RANK[b.level] || ORDER.indexOf(a.key) - ORDER.indexOf(b.key));
}

export function signal(list: Signal[], key: SignalKey): Signal | undefined {
  return list.find((s) => s.key === key);
}

/** Show the identity reported by the host, including optional text fields. */
export function identity(caps: Map<string, Capability>): string {
  const parts: string[] = [];
  const model = caps.get(HOST.cpuModel)?.value;
  if (typeof model === "string" && model.trim()) parts.push(model.trim());
  const n = cores(caps);
  if (n) parts.push(`${n} cores`);
  const memory = reading(caps, HOST.memoryTotal);
  if (memory) parts.push(`${bytes(memory, "B", true).replace(/\.0+(?=\u00a0)/, "")} RAM`);
  const disk = reading(caps, HOST.diskTotal);
  if (disk) parts.push(`${bytes(disk)} disk`);
  const os = caps.get(HOST.osVersion)?.value;
  if (typeof os === "string" && os.trim()) parts.push(os.trim());
  return parts.join(" · ");
}
