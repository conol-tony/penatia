// Pure per-drive SMART health model, strict parser, alert rules, and volume join (Penatia #12).

import type { Capability } from "./api";
import { ago } from "./format.ts";

export const DRIVE_CAP =
  /^x\.host\.drive-(?:scan$|([0-9a-f]{12})-(info|health|temperature|wear|reallocated|pending|uncorrectable|media-errors|critical-warning|power-on-hours|written)$)/;

export const DRIVE_SCAN_CAP = "x.host.drive-scan";
export const DRIVE_STALE_MS = 45 * 60_000;
export const MAX_INFO_BYTES = 700;
export const MAX_MOUNT_BYTES = 128;

export type DriveLevel = "ok" | "warn" | "crit";

export interface DriveThreshold {
  warn: number;
  warnClear: number;
  crit: number;
  critClear: number;
}

/** Per-drive-class temperature and wear thresholds with hysteresis clear bands (section 7.2). */
export const DRIVE_THRESHOLDS: Record<"tempHdd" | "tempSsd" | "tempNvme" | "wear", DriveThreshold> = {
  tempHdd: { warn: 50, warnClear: 47, crit: 60, critClear: 57 },
  tempSsd: { warn: 60, warnClear: 57, crit: 70, critClear: 67 },
  tempNvme: { warn: 70, warnClear: 67, crit: 80, critClear: 77 },
  wear: { warn: 90, warnClear: 88, crit: 100, critClear: 98 },
};

export type DriveBus = "nvme" | "sata" | "sas" | "usb" | "mmc" | "virtual" | "other";
export type DriveKind = "ssd" | "hdd" | "unknown";
export type DriveState = "ok" | "partial" | "asleep" | "unavailable";
export type DriveReason =
  | "tool-missing"
  | "tool-incompatible"
  | "permission"
  | "unsupported"
  | "timeout"
  | "invalid"
  | "export-stale"
  | "export-mismatch";
export type DriveSource = "smartctl" | "export" | "sysfs" | "diskutil" | "windows" | "none";
export type DriveOsVerdict = "verified" | "failing" | "healthy" | "warning" | "unhealthy";
export type ScanState = "ok" | "error" | "disabled";

export interface DriveScan {
  v: 1;
  state: ScanState;
  n: number;
  more: boolean;
  reason?: DriveReason;
  reportedAt: number | null;
}

export interface DriveInfo {
  v: 1;
  node: string;
  model?: string;
  sn?: string;
  bus: DriveBus;
  kind: DriveKind;
  cap?: number;
  state: DriveState;
  reason?: DriveReason;
  src: DriveSource;
  os?: DriveOsVerdict;
  flags?: number;
  weak?: boolean;
  age: number;
  root?: boolean;
  mounts: string[];
  more?: boolean;
}

export interface DriveMetric<T> {
  value: T | null;
  reportedAt: number | null;
}

export interface Drive {
  id: string;
  info: DriveInfo;
  infoReportedAt: number | null;
  checkedAt: number | null;
  stale: boolean;
  health: DriveMetric<boolean>;
  temperature: DriveMetric<number>;
  wear: DriveMetric<number>;
  reallocated: DriveMetric<number>;
  pending: DriveMetric<number>;
  uncorrectable: DriveMetric<number>;
  mediaErrors: DriveMetric<number>;
  criticalWarning: DriveMetric<number>;
  powerOnHours: DriveMetric<number>;
  written: DriveMetric<number>;
}

export interface DriveSignal {
  key: `drive-${string}`;
  level: DriveLevel;
  phrase: string;
}

export type DriveRowBadgeStatus =
  | "crit"
  | "warn"
  | "unavailable"
  | "asleep"
  | "expired"
  | "unmeasured"
  | "offline"
  | "ok";

const VALID_BUS = new Set<string>(["nvme", "sata", "sas", "usb", "mmc", "virtual", "other"]);
const VALID_KIND = new Set<string>(["ssd", "hdd", "unknown"]);
const VALID_STATE = new Set<string>(["ok", "partial", "asleep", "unavailable"]);
const VALID_REASON = new Set<string>([
  "tool-missing",
  "tool-incompatible",
  "permission",
  "unsupported",
  "timeout",
  "invalid",
  "export-stale",
  "export-mismatch",
]);
const VALID_SRC = new Set<string>(["smartctl", "export", "sysfs", "diskutil", "windows", "none"]);
const VALID_OS = new Set<string>(["verified", "failing", "healthy", "warning", "unhealthy"]);
const VALID_SCAN_STATE = new Set<string>(["ok", "error", "disabled"]);

const INFO_KEYS = new Set<string>([
  "v",
  "node",
  "model",
  "sn",
  "bus",
  "kind",
  "cap",
  "state",
  "reason",
  "src",
  "os",
  "flags",
  "weak",
  "age",
  "root",
  "mounts",
  "more",
]);
const SCAN_KEYS = new Set<string>(["v", "state", "n", "more", "reason"]);

const SUFFIX_LABELS: Record<string, string> = {
  info: "Drive info",
  health: "SMART health",
  temperature: "Drive temperature",
  wear: "Drive wear",
  reallocated: "Reallocated sectors",
  pending: "Pending sectors",
  uncorrectable: "Uncorrectable sectors",
  "media-errors": "Media errors",
  "critical-warning": "Critical warning",
  "power-on-hours": "Power-on hours",
  written: "Data written",
};

const UTF8 = new TextEncoder();
const utf8Len = (s: string) => UTF8.encode(s).length;

export function driveLabel(id: string): string | null {
  if (id === DRIVE_SCAN_CAP) return "Disk health scan";
  const m = DRIVE_CAP.exec(id);
  if (!m || !m[1] || !m[2]) return null;
  const base = SUFFIX_LABELS[m[2]];
  return base ? `Drive ${m[1].slice(0, 6)} · ${base}` : null;
}

function isObject(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

function hasControlChar(s: string): boolean {
  for (let i = 0; i < s.length; i++) {
    const c = s.charCodeAt(i);
    if (c < 0x20 || (c >= 0x7f && c <= 0x9f)) return true;
  }
  return false;
}

function isValidMount(s: string): boolean {
  if (s.length === 0 || utf8Len(s) > MAX_MOUNT_BYTES || hasControlChar(s)) return false;
  if (s.startsWith("/")) return s !== "/";
  return /^[A-Za-z]:\\$/.test(s);
}

function finiteTimestamp(v: unknown): number | null {
  return typeof v === "number" && Number.isFinite(v) ? v : null;
}

function parseScan(cap: Capability | undefined): DriveScan | null {
  if (!cap || typeof cap.value !== "string" || utf8Len(cap.value) > 256) return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(cap.value);
  } catch {
    return null;
  }
  if (!isObject(parsed)) return null;
  for (const key of Object.keys(parsed)) {
    if (!SCAN_KEYS.has(key)) return null;
  }
  if (parsed.v !== 1) return null;
  if (typeof parsed.state !== "string" || !VALID_SCAN_STATE.has(parsed.state)) return null;
  if (typeof parsed.n !== "number" || !Number.isInteger(parsed.n) || parsed.n < 0 || parsed.n > 16) return null;
  if (typeof parsed.more !== "boolean") return null;
  let reason: DriveReason | undefined;
  if (parsed.reason !== undefined) {
    if (typeof parsed.reason !== "string" || !VALID_REASON.has(parsed.reason)) return null;
    reason = parsed.reason as DriveReason;
  }
  if (parsed.state === "ok" && reason !== undefined) return null;
  if (parsed.state === "error" && reason === undefined) return null;
  if (parsed.state === "disabled" && (parsed.n !== 0 || reason !== undefined)) return null;
  return {
    v: 1,
    state: parsed.state as ScanState,
    n: parsed.n,
    more: parsed.more,
    reason,
    reportedAt: finiteTimestamp(cap.reported_at),
  };
}

function parseInfo(raw: unknown): DriveInfo | null {
  if (typeof raw !== "string" || utf8Len(raw) > MAX_INFO_BYTES) return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return null;
  }
  if (!isObject(parsed)) return null;
  for (const key of Object.keys(parsed)) {
    if (!INFO_KEYS.has(key)) return null;
  }
  if (parsed.v !== 1) return null;
  if (typeof parsed.node !== "string" || !/^[A-Za-z0-9._-]{1,16}$/.test(parsed.node)) return null;
  if (typeof parsed.bus !== "string" || !VALID_BUS.has(parsed.bus)) return null;
  if (typeof parsed.kind !== "string" || !VALID_KIND.has(parsed.kind)) return null;
  if (typeof parsed.state !== "string" || !VALID_STATE.has(parsed.state)) return null;
  if (typeof parsed.src !== "string" || !VALID_SRC.has(parsed.src)) return null;
  if (
    typeof parsed.age !== "number" ||
    !Number.isInteger(parsed.age) ||
    parsed.age < 0 ||
    parsed.age > 1800
  ) {
    return null;
  }

  let model: string | undefined;
  if (parsed.model !== undefined) {
    if (typeof parsed.model !== "string" || !/^[\x20-\x7e]{1,40}$/.test(parsed.model)) return null;
    model = parsed.model;
  }
  let sn: string | undefined;
  if (parsed.sn !== undefined) {
    if (typeof parsed.sn !== "string" || !/^[A-Za-z0-9]{1,4}$/.test(parsed.sn)) return null;
    sn = parsed.sn;
  }
  let cap: number | undefined;
  if (parsed.cap !== undefined) {
    if (
      typeof parsed.cap !== "number" ||
      !Number.isInteger(parsed.cap) ||
      parsed.cap < 1 ||
      parsed.cap > Number.MAX_SAFE_INTEGER
    ) {
      return null;
    }
    cap = parsed.cap;
  }
  let reason: DriveReason | undefined;
  if (parsed.reason !== undefined) {
    if (typeof parsed.reason !== "string" || !VALID_REASON.has(parsed.reason)) return null;
    reason = parsed.reason as DriveReason;
  }
  const state = parsed.state as DriveState;
  if ((state === "ok" || state === "asleep") && reason !== undefined) return null;
  if ((state === "partial" || state === "unavailable") && reason === undefined) return null;

  let os: DriveOsVerdict | undefined;
  if (parsed.os !== undefined) {
    if (typeof parsed.os !== "string" || !VALID_OS.has(parsed.os)) return null;
    os = parsed.os as DriveOsVerdict;
  }
  let flags: number | undefined;
  if (parsed.flags !== undefined) {
    if (
      typeof parsed.flags !== "number" ||
      !Number.isInteger(parsed.flags) ||
      parsed.flags < 0 ||
      parsed.flags > 255 ||
      (parsed.flags & 0x07) !== 0
    ) {
      return null;
    }
    flags = parsed.flags;
  }
  let weak: boolean | undefined;
  if (parsed.weak !== undefined) {
    if (typeof parsed.weak !== "boolean") return null;
    weak = parsed.weak;
  }
  let root: boolean | undefined;
  if (parsed.root !== undefined) {
    if (typeof parsed.root !== "boolean") return null;
    root = parsed.root;
  }
  const mounts: string[] = [];
  if (parsed.mounts !== undefined) {
    if (!Array.isArray(parsed.mounts) || parsed.mounts.length > 8) return null;
    const seen = new Set<string>();
    for (const item of parsed.mounts) {
      if (typeof item !== "string" || !isValidMount(item) || seen.has(item)) return null;
      seen.add(item);
      mounts.push(item);
    }
  }
  let more: boolean | undefined;
  if (parsed.more !== undefined) {
    if (typeof parsed.more !== "boolean") return null;
    more = parsed.more;
  }

  return {
    v: 1,
    node: parsed.node,
    model,
    sn,
    bus: parsed.bus as DriveBus,
    kind: parsed.kind as DriveKind,
    cap,
    state,
    reason,
    src: parsed.src as DriveSource,
    os,
    flags,
    weak,
    age: parsed.age,
    root,
    mounts,
    more,
  };
}

function numMetric(cap: Capability | undefined): DriveMetric<number> {
  const reportedAt = finiteTimestamp(cap?.reported_at);
  if (!cap || typeof cap.value !== "number" || !Number.isFinite(cap.value)) {
    return { value: null, reportedAt };
  }
  return { value: cap.value, reportedAt };
}

function boolMetric(cap: Capability | undefined): DriveMetric<boolean> {
  const reportedAt = finiteTimestamp(cap?.reported_at);
  if (!cap || typeof cap.value !== "boolean") {
    return { value: null, reportedAt };
  }
  return { value: cap.value, reportedAt };
}

export function isMetricStale(metric: { reportedAt: number | null }, now: number): boolean {
  return metric.reportedAt === null || now - metric.reportedAt > DRIVE_STALE_MS;
}

/** Parse and strictly validate `drive-scan` and all live drives from capability map. */
export function readDrives(
  caps: Map<string, Capability>,
  now: number,
): { scan: DriveScan | null; drives: Drive[] } {
  const scan = parseScan(caps.get(DRIVE_SCAN_CAP));
  const ids = new Set<string>();
  for (const id of caps.keys()) {
    const m = DRIVE_CAP.exec(id);
    if (m && m[1]) ids.add(m[1]);
  }

  const drives: Drive[] = [];
  for (const id of [...ids].sort()) {
    const get = (suffix: string) => caps.get(`x.host.drive-${id}-${suffix}`);
    const infoCap = get("info");
    if (!infoCap) continue;
    const info = parseInfo(infoCap.value);
    if (!info) continue;
    const infoReportedAt = finiteTimestamp(infoCap.reported_at);
    const checkedAt = infoReportedAt !== null ? infoReportedAt - info.age * 1000 : null;
    // A missing timestamp can never be treated as current evidence.
    const stale = checkedAt === null || now - checkedAt > DRIVE_STALE_MS;

    drives.push({
      id,
      info,
      infoReportedAt,
      checkedAt,
      stale,
      health: boolMetric(get("health")),
      temperature: numMetric(get("temperature")),
      wear: numMetric(get("wear")),
      reallocated: numMetric(get("reallocated")),
      pending: numMetric(get("pending")),
      uncorrectable: numMetric(get("uncorrectable")),
      mediaErrors: numMetric(get("media-errors")),
      criticalWarning: numMetric(get("critical-warning")),
      powerOnHours: numMetric(get("power-on-hours")),
      written: numMetric(get("written")),
    });
  }

  return { scan, drives };
}

export function temperatureThreshold(info: Pick<DriveInfo, "bus" | "kind">): DriveThreshold {
  if (info.bus === "nvme") return DRIVE_THRESHOLDS.tempNvme;
  if (info.kind === "ssd") return DRIVE_THRESHOLDS.tempSsd;
  // HDD and unknown drive classes use the safer HDD threshold.
  return DRIVE_THRESHOLDS.tempHdd;
}

export function driveLevelWithHysteresis(
  value: number,
  t: DriveThreshold,
  previous?: DriveLevel,
): DriveLevel {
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

export function driveTag(info: Pick<DriveInfo, "sn" | "node">): string {
  return info.sn ? `Drive …${info.sn}` : `Drive ${info.node}`;
}

function sourceWord(src: DriveSource): string {
  switch (src) {
    case "smartctl":
    case "export":
      return "SMART";
    case "sysfs":
      return "hwmon";
    case "diskutil":
      return "macOS";
    case "windows":
      return "Windows";
    case "none":
      return "host";
  }
}

/** Evaluate drive health signals for all non-stale drives (section 7.2). */
export function driveSignals(
  caps: Map<string, Capability>,
  previous: Partial<Record<string, DriveLevel>> | undefined,
  now: number,
): DriveSignal[] {
  const { drives } = readDrives(caps, now);
  const out: DriveSignal[] = [];

  for (const d of drives) {
    if (d.stale) continue;
    const tag = driveTag(d.info);
    const src = sourceWord(d.info.src);
    const flags = d.info.flags ?? 0;
    const isAsleep = d.info.state === "asleep";

    // 1. SMART overall (health === false or exit bits 3 or 4). Persistent across sleep.
    const smartBitFail = (flags & 0x08) !== 0;
    const smartBitPrefail = (flags & 0x10) !== 0;
    if (d.health.value === false || smartBitFail) {
      out.push({
        key: `drive-${d.id}-smart`,
        level: "crit",
        phrase: `${tag} failed SMART`,
      });
    } else if (smartBitPrefail) {
      out.push({
        key: `drive-${d.id}-smart`,
        level: "crit",
        phrase: `${tag} SMART prefail threshold`,
      });
    } else if (d.health.value === true) {
      out.push({
        key: `drive-${d.id}-smart`,
        level: "ok",
        phrase: `${tag} SMART passed`,
      });
    }

    // 2. OS verdict.
    if (d.info.os) {
      const osOrigin =
        d.info.os === "verified" || d.info.os === "failing"
          ? "macOS"
          : "Windows";
      if (d.info.os === "failing") {
        out.push({
          key: `drive-${d.id}-os`,
          level: "crit",
          phrase: `${tag} ${osOrigin} reports Failing`,
        });
      } else if (d.info.os === "unhealthy") {
        out.push({
          key: `drive-${d.id}-os`,
          level: "crit",
          phrase: `${tag} ${osOrigin} reports Unhealthy`,
        });
      } else if (d.info.os === "warning") {
        out.push({
          key: `drive-${d.id}-os`,
          level: "warn",
          phrase: `${tag} ${osOrigin} reports Warning`,
        });
      } else {
        out.push({
          key: `drive-${d.id}-os`,
          level: "ok",
          phrase: `${tag} ${osOrigin} reports ${d.info.os === "verified" ? "Verified" : "Healthy"}`,
        });
      }
    }

    // 3. NVMe critical warning (bit 1 temperature expires on asleep drives; bits 0,2,3,4 are persistent).
    if (d.criticalWarning.value !== null) {
      const cw = Math.trunc(d.criticalWarning.value);
      const critBits = cw & 0x1d;
      const tempBit = cw & 0x02;
      const cwTempExpired = isAsleep && isMetricStale(d.criticalWarning, now);
      if (critBits !== 0) {
        out.push({
          key: `drive-${d.id}-crit`,
          level: "crit",
          phrase: `${tag} NVMe critical warning 0x${cw.toString(16)} (${src})`,
        });
      } else if (tempBit !== 0 && !cwTempExpired) {
        out.push({
          key: `drive-${d.id}-crit`,
          level: "warn",
          phrase: `${tag} NVMe temperature warning (${src})`,
        });
      } else if (!cwTempExpired) {
        out.push({
          key: `drive-${d.id}-crit`,
          level: "ok",
          phrase: `${tag} NVMe status normal`,
        });
      }
    }

    // 4. Temperature (per drive class with hysteresis; skip expired retained readings on asleep drives).
    if (d.temperature.value !== null && (!isAsleep || !isMetricStale(d.temperature, now))) {
      const key: `drive-${string}` = `drive-${d.id}-temp`;
      const temp = d.temperature.value;
      const level = driveLevelWithHysteresis(temp, temperatureThreshold(d.info), previous?.[key]);
      out.push({
        key,
        level,
        phrase: `${tag} ${Math.round(temp)}\u00a0°C (${src})`,
      });
    }

    // 5. Sector and media error counts (> 0 warns; persistent hardware faults).
    const countRules: [string, number | null, string][] = [
      ["reallocated", d.reallocated.value, "reallocated sectors"],
      ["pending", d.pending.value, "pending sectors"],
      ["uncorrectable", d.uncorrectable.value, "uncorrectable sectors"],
      ["media-errors", d.mediaErrors.value, "media errors"],
    ];
    for (const [suffix, val, noun] of countRules) {
      if (val !== null) {
        const count = Math.round(val);
        out.push({
          key: `drive-${d.id}-${suffix}`,
          level: count > 0 ? "warn" : "ok",
          phrase: `${tag} ${count} ${noun} (${src})`,
        });
      }
    }

    // 6. Wear used (>= 90% warn, >= 100% crit, with hysteresis; persistent).
    if (d.wear.value !== null) {
      const key: `drive-${string}` = `drive-${d.id}-wear`;
      const wear = d.wear.value;
      const level = driveLevelWithHysteresis(wear, DRIVE_THRESHOLDS.wear, previous?.[key]);
      out.push({
        key,
        level,
        phrase: `${tag} ${Math.round(wear)}% wear used (${src})`,
      });
    }
  }

  return out;
}

export function drivesForMount(drives: Drive[], mount: string): Drive[] {
  return drives.filter((d) => d.info.mounts.includes(mount));
}

export function drivesForRoot(drives: Drive[]): Drive[] {
  return drives.filter((d) => d.info.root === true);
}

/** Whether a drive currently holds a measured overall health result. */
export function hasMeasuredHealth(d: Drive): boolean {
  return d.health.value !== null || d.info.os !== undefined;
}

/**
 * Human-readable verdict summary for a drive row. Always surfaces concurrent
 * OS faults and active NVMe critical/temperature warnings alongside SMART
 * pass/fail, and dates retained warnings from the metric's own timestamp.
 */
export function driveVerdictText(d: Drive, now: number): string {
  if (d.stale) return "Last check expired";
  const retainedStamp = (metric: { reportedAt: number | null }): string => {
    if (metric.reportedAt === null) return "";
    if (
      d.info.state === "asleep" ||
      (d.checkedAt !== null && d.checkedAt - metric.reportedAt > 60_000)
    ) {
      return ` (last read ${ago(metric.reportedAt, now)})`;
    }
    return "";
  };

  const parts: string[] = [];
  const flags = d.info.flags ?? 0;
  const smartStamp = retainedStamp(d.health);
  if (d.health.value === false || (flags & 0x08) !== 0) {
    parts.push(`SMART failed${smartStamp}`);
  } else if ((flags & 0x10) !== 0) {
    parts.push(`SMART prefail threshold${smartStamp}`);
  } else if (d.health.value === true) {
    parts.push(`SMART passed${smartStamp}`);
  }

  if (d.info.os === "failing") {
    parts.push("macOS reports Failing");
  } else if (d.info.os === "unhealthy") {
    parts.push("Windows reports Unhealthy");
  } else if (d.info.os === "warning") {
    parts.push("Windows reports Warning");
  } else if (parts.length === 0) {
    if (d.info.os === "verified") parts.push("macOS reports Verified");
    else if (d.info.os === "healthy") parts.push("Windows reports Healthy");
  }

  if (d.criticalWarning.value !== null) {
    const cw = Math.trunc(d.criticalWarning.value);
    const critBits = cw & 0x1d;
    const tempBit = cw & 0x02;
    const cwStamp = retainedStamp(d.criticalWarning);
    const cwTempExpired = d.info.state === "asleep" && isMetricStale(d.criticalWarning, now);
    if (critBits !== 0) {
      parts.push(`NVMe critical warning 0x${cw.toString(16)}${cwStamp}`);
    } else if (tempBit !== 0 && !cwTempExpired) {
      parts.push(`NVMe temperature warning${cwStamp}`);
    }
  }

  if (parts.length > 0) return parts.join(" · ");
  if (d.info.state === "asleep") return "Asleep · no SMART reading yet";
  return "No overall result";
}

/** Neutral coverage summary for Overview tile secondary text and section header. */
export function driveCoverageNote(scan: DriveScan | null, drives: Drive[]): string | null {
  if (scan?.state === "disabled") return "Disk health disabled";
  // Prioritize scan error even when retained drive rows are still present.
  if (scan?.state === "error") return "Disk health scan failed";
  if (drives.length > 0) {
    const missingSmart = drives.filter(
      (d) => !d.stale && (d.info.state === "partial" || d.info.state === "unavailable"),
    ).length;
    if (missingSmart > 0) {
      return `SMART unavailable on ${missingSmart} ${missingSmart === 1 ? "drive" : "drives"}`;
    }
    const expired = drives.filter((d) => d.stale).length;
    if (expired === drives.length) {
      return "Disk health check expired";
    }
    const checked = drives.filter(
      (d) => !d.stale && d.info.state === "ok" && hasMeasuredHealth(d),
    ).length;
    if (checked > 0) {
      return `Disk health · ${checked} checked`;
    }
    const asleep = drives.filter((d) => !d.stale && d.info.state === "asleep").length;
    if (asleep > 0) {
      return `Disk health · ${asleep} asleep`;
    }
    return `SMART unavailable on ${drives.length} ${drives.length === 1 ? "drive" : "drives"}`;
  }
  return null;
}

/** Stable signature for `useHostHealth` caching (scan, info, timestamps, metric expiry, alerting values). */
export function driveSignature(caps: Map<string, Capability>, now: number): string {
  const scanCap = caps.get(DRIVE_SCAN_CAP);
  const { drives } = readDrives(caps, now);
  const parts: string[] = [`scan:${scanCap?.value ?? "null"}`];
  for (const d of drives) {
    const infoRaw = caps.get(`x.host.drive-${d.id}-info`)?.value ?? "";
    const tempStale = d.info.state === "asleep" && isMetricStale(d.temperature, now) ? "tExp" : "tFresh";
    const critStale = d.info.state === "asleep" && isMetricStale(d.criticalWarning, now) ? "cExp" : "cFresh";
    parts.push(
      [
        d.id,
        infoRaw,
        d.infoReportedAt ?? "null",
        d.stale ? "stale" : "fresh",
        tempStale,
        critStale,
        d.health.value ?? "null",
        d.temperature.value ?? "null",
        d.wear.value ?? "null",
        d.reallocated.value ?? "null",
        d.pending.value ?? "null",
        d.uncorrectable.value ?? "null",
        d.mediaErrors.value ?? "null",
        d.criticalWarning.value ?? "null",
      ].join(","),
    );
  }
  return parts.join(";");
}

/** Worst level for a single drive, reusing evaluated host signals (with hysteresis). */
export function driveRowStatus(
  drive: Drive,
  signals: readonly { key: string; level: DriveLevel }[],
  live = true,
): DriveRowBadgeStatus {
  if (!live) return "offline";
  if (drive.stale) return "expired";
  const prefix = `drive-${drive.id}-`;
  let level: DriveLevel = "ok";
  for (const s of signals) {
    if (!s.key.startsWith(prefix)) continue;
    if (s.level === "crit") return "crit";
    if (s.level === "warn") level = "warn";
  }
  if (level === "warn") return "warn";
  if (drive.info.state === "asleep") return "asleep";
  if (drive.info.state === "unavailable" || drive.info.state === "partial") {
    return "unavailable";
  }
  if (drive.health.value === true || drive.info.os === "verified" || drive.info.os === "healthy") {
    return "ok";
  }
  return "unmeasured";
}

const ROW_ORDER: Record<DriveRowBadgeStatus, number> = {
  crit: 0,
  warn: 1,
  unavailable: 2,
  expired: 2,
  unmeasured: 2,
  asleep: 3,
  offline: 3,
  ok: 4,
};

export function sortDrives(
  drives: Drive[],
  signals: readonly { key: string; level: DriveLevel }[],
  live = true,
): Drive[] {
  return [...drives].sort(
    (a, b) =>
      ROW_ORDER[driveRowStatus(a, signals, live)] - ROW_ORDER[driveRowStatus(b, signals, live)] ||
      a.info.node.localeCompare(b.info.node),
  );
}
