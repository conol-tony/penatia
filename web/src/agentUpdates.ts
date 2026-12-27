// Pure formatting, sorting, sidecar parsing and status logic for agent updates.
// Imported by both the React UI and Node unit tests (web/test/agent-updates.test.mjs).

import type { AgentRelease, ReleaseStage, UpdatePolicy } from "./api";

export const MAX_SIDECAR_BYTES = 512;
export const MAX_ARTIFACT_SIZE = 33_554_432;

const SUPPORTED_TARGETS = new Set(["linux-x86_64", "linux-aarch64", "macos-aarch64"]);

export const STAGE_LABELS: Record<ReleaseStage, string> = {
  draft: "Draft",
  canary: "Canary",
  active: "Active",
  withdrawn: "Withdrawn",
};

export const POLICY_LABELS: Record<UpdatePolicy, string> = {
  auto: "Auto (active)",
  canary: "Canary (preview + active)",
  hold: "Hold (paused)",
};

export const MODE_LABELS: Record<string, string> = {
  auto: "Automatic",
  notify: "Notify only",
  off: "Off",
  manual: "Manual",
};

export const STATE_LABELS: Record<string, string> = {
  idle: "Idle",
  available: "Update available",
  downloading: "Downloading",
  staged: "Staged",
  probation: "Verifying",
  applied: "Updated",
  failed: "Update failed",
  "rolled-back": "Rolled back",
};

export const REASON_LABELS: Record<string, string> = {
  sig: "Invalid signature",
  digest: "Checksum mismatch",
  size: "Invalid size",
  target: "Target mismatch",
  downgrade: "Version not newer",
  format: "Invalid executable",
  offset: "Chunk offset mismatch",
  io: "Filesystem error",
  space: "Insufficient disk space",
  selftest: "Self-test failed",
  swap: "Binary swap failed",
  exec: "Restart failed",
  probation: "Probation failed",
  gone: "Release unavailable",
  timeout: "Timed out",
  config: "Invalid configuration",
  history: "Update history error",
  unsupported: "Unsupported install",
};

export interface ParsedSidecar {
  manifest: string;
  signature: string;
  version: string;
  platform: string;
  size: number;
  sha256: string;
}

function isCanonicalUint32(part: string): boolean {
  if (!/^(?:0|[1-9][0-9]*)$/.test(part)) return false;
  const n = Number(part);
  return Number.isSafeInteger(n) && n >= 0 && n <= 4_294_967_295;
}

export function parseVersionTuple(version: string): [number, number, number] | null {
  const parts = version.split(".");
  if (parts.length !== 3 || !parts.every(isCanonicalUint32)) return null;
  return [Number(parts[0]), Number(parts[1]), Number(parts[2])];
}

/** Numeric semantic version comparison: negative if a < b, 0 if equal, positive if a > b. */
export function compareVersions(a: string, b: string): number {
  const va = parseVersionTuple(a);
  const vb = parseVersionTuple(b);
  if (!va && !vb) return a.localeCompare(b);
  if (!va) return -1;
  if (!vb) return 1;
  for (let i = 0; i < 3; i++) {
    if (va[i] !== vb[i]) return va[i]! - vb[i]!;
  }
  return 0;
}

/** Sort releases by numeric version descending, then platform ascending. */
export function sortReleases(releases: readonly AgentRelease[]): AgentRelease[] {
  return [...releases].sort(
    (a, b) => compareVersions(b.version, a.version) || a.platform.localeCompare(b.platform) || Number(b.id) - Number(a.id),
  );
}

/** Group releases by version (numeric descending) and flag missing target platforms per version. */
export function groupReleasesByVersion(
  releases: readonly AgentRelease[],
  targets: readonly string[],
): { version: string; rows: AgentRelease[]; missingTargets: string[] }[] {
  const sorted = sortReleases(releases);
  const byVersion = new Map<string, AgentRelease[]>();
  for (const r of sorted) {
    const list = byVersion.get(r.version) ?? [];
    list.push(r);
    byVersion.set(r.version, list);
  }
  const out: { version: string; rows: AgentRelease[]; missingTargets: string[] }[] = [];
  for (const [version, rows] of byVersion) {
    const present = new Set(rows.map((r) => r.platform));
    const missingTargets = targets.filter((t) => !present.has(t));
    out.push({ version, rows, missingTargets });
  }
  return out;
}

/**
 * Parse a two-line `.release` sidecar locally for preview before upload.
 * The gateway remains authoritative for signature and binary verification.
 */
export function parseSidecar(text: string): ParsedSidecar {
  const byteLen = new TextEncoder().encode(text).length;
  if (byteLen === 0 || byteLen > MAX_SIDECAR_BYTES) {
    throw new Error("Release sidecar must be 1–512 bytes.");
  }
  if (text.includes("\r")) {
    throw new Error("Release sidecar must use LF line endings only.");
  }
  if (!text.endsWith("\n")) {
    throw new Error("Release sidecar must end with a single newline.");
  }
  const lines = text.slice(0, -1).split("\n");
  if (lines.length !== 2) {
    throw new Error("Release sidecar must contain exactly one manifest line and one signature line.");
  }
  const [manifest, signature] = lines as [string, string];
  const tokens = manifest.split(" ");
  if (tokens.length !== 6 || tokens[0] !== "PAR1") {
    throw new Error("Manifest line must match PAR1 <version> <os> <arch> <size> <sha256>.");
  }
  const [, version, os, arch, sizeStr, sha256] = tokens as [string, string, string, string, string, string];
  if (!parseVersionTuple(version)) {
    throw new Error("Manifest contains an invalid version.");
  }
  const platform = `${os}-${arch}`;
  if (!SUPPORTED_TARGETS.has(platform)) {
    throw new Error(`Unsupported target platform: ${platform}.`);
  }
  if (!/^[1-9][0-9]*$/.test(sizeStr)) {
    throw new Error("Manifest contains an invalid byte size.");
  }
  const size = Number(sizeStr);
  if (!Number.isSafeInteger(size) || size < 1 || size > MAX_ARTIFACT_SIZE) {
    throw new Error("Manifest size must be between 1 and 33,554,432 bytes.");
  }
  if (!/^[0-9a-f]{64}$/.test(sha256)) {
    throw new Error("Manifest sha256 must be 64 lowercase hex characters.");
  }
  if (!/^[0-9a-f]{128}$/.test(signature)) {
    throw new Error("Signature must be 128 lowercase hex characters.");
  }
  return { manifest, signature, version, platform, size, sha256 };
}

export interface AgentUpdateSummary {
  headline: string;
  detail: string | null;
  isWarning: boolean;
  needsAttention: boolean;
  isUnknown: boolean;
}

/**
 * Describe a computer's update state without inferring health from absent
 * (legacy / unreported) fields.
 */
export function describeAgentUpdate(input: {
  version: string | null;
  mode: string | null;
  state: string | null;
  subject: string | null;
  code: string | null;
}): AgentUpdateSummary {
  if (!input.state) {
    return {
      headline: "No check received · may need manual bootstrap",
      detail: null,
      isWarning: false,
      needsAttention: false,
      isUnknown: true,
    };
  }
  const stateLabel = STATE_LABELS[input.state] ?? input.state;
  const reasonLabel = input.code ? (REASON_LABELS[input.code] ?? input.code) : null;
  const isWarning = input.state === "failed" || input.state === "rolled-back";
  const manualAvailable =
    input.state === "available" && (input.mode === "notify" || input.mode === "manual");
  const headline = input.subject ? `${stateLabel} · ${input.subject}` : stateLabel;
  return {
    headline,
    detail: reasonLabel,
    isWarning,
    needsAttention: isWarning || manualAvailable,
    isUnknown: false,
  };
}
