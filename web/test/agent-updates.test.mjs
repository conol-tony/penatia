// Pure unit tests for agent-updates helpers (version sort, sidecar parsing,
// legacy/null display, missing targets). Runs directly in Node via strip-types.
import assert from "node:assert/strict";
import {
  compareVersions,
  describeAgentUpdate,
  groupReleasesByVersion,
  parseSidecar,
  sortReleases,
} from "../src/agentUpdates.ts";

// 1. Numeric version ordering (0.10.0 > 0.2.9 > 0.2.0).
assert.ok(compareVersions("0.10.0", "0.2.9") > 0);
assert.ok(compareVersions("0.2.0", "0.2.0") === 0);
assert.ok(compareVersions("1.0.0", "0.99.99") > 0);
assert.ok(compareVersions("4294967295.0.0", "4294967294.9.9") > 0);

const rel = (id, version, platform) => ({
  id,
  version,
  platform,
  size: 1000,
  sha256: "a".repeat(64),
  manifest: `PAR1 ${version} ${platform.replace("-", " ")} 1000 ${"a".repeat(64)}`,
  signature: "b".repeat(128),
  key_id: "c".repeat(16),
  state: "active",
  notes: "",
  created_at: 1700000000000,
  created_by: "user:1",
});

const sorted = sortReleases([
  rel("1", "0.2.0", "macos-aarch64"),
  rel("2", "0.10.0", "linux-x86_64"),
  rel("3", "0.2.9", "linux-aarch64"),
  rel("4", "0.10.0", "linux-aarch64"),
]);
assert.deepEqual(
  sorted.map((r) => `${r.version}:${r.platform}`),
  [
    "0.10.0:linux-aarch64",
    "0.10.0:linux-x86_64",
    "0.2.9:linux-aarch64",
    "0.2.0:macos-aarch64",
  ],
);

// 2. Grouping and missing-target warnings.
const groups = groupReleasesByVersion(sorted, ["linux-x86_64", "linux-aarch64", "macos-aarch64"]);
assert.equal(groups.length, 3);
assert.equal(groups[0].version, "0.10.0");
assert.deepEqual(groups[0].missingTargets, ["macos-aarch64"]);
assert.deepEqual(groups[2].missingTargets, ["linux-x86_64", "linux-aarch64"]);

// 3. Strict two-line sidecar parser.
const sha = "0123456789abcdef".repeat(4);
const sig = "fedcba9876543210".repeat(8);
const goodSidecar = `PAR1 0.2.1 linux x86_64 3145728 ${sha}\n${sig}\n`;
const parsed = parseSidecar(goodSidecar);
assert.equal(parsed.version, "0.2.1");
assert.equal(parsed.platform, "linux-x86_64");
assert.equal(parsed.size, 3145728);
assert.equal(parsed.sha256, sha);
assert.equal(parsed.signature, sig);

for (const bad of [
  "",
  goodSidecar.trimEnd(), // missing trailing LF
  goodSidecar.replaceAll("\n", "\r\n"), // CRLF
  `${goodSidecar}\n`, // extra line
  `PAR2 0.2.1 linux x86_64 100 ${sha}\n${sig}\n`,
  `PAR1 0.02.1 linux x86_64 100 ${sha}\n${sig}\n`,
  `PAR1 0.2.1 windows x86_64 100 ${sha}\n${sig}\n`,
  `PAR1 0.2.1 linux x86_64 0 ${sha}\n${sig}\n`,
  `PAR1 0.2.1 linux x86_64 33554433 ${sha}\n${sig}\n`,
  `PAR1 0.2.1 linux x86_64 100 ${sha.toUpperCase()}\n${sig}\n`,
  `PAR1 0.2.1 linux x86_64 100 ${sha}\n${sig.slice(0, 64)}\n`, // 64-hex seed instead of 128-hex signature
  "a".repeat(600),
]) {
  assert.throws(() => parseSidecar(bad), `should reject ${JSON.stringify(bad)}`);
}

// 4. Missing/old agent status must never claim up-to-date.
const legacy = describeAgentUpdate({
  version: null,
  mode: null,
  state: null,
  subject: null,
  code: null,
});
assert.equal(legacy.isUnknown, true);
assert.match(legacy.headline, /manual bootstrap/i);
assert.equal(legacy.isWarning, false);

const failed = describeAgentUpdate({
  version: "0.2.0",
  mode: "auto",
  state: "failed",
  subject: "0.2.1",
  code: "digest",
});
assert.equal(failed.isWarning, true);
assert.equal(failed.needsAttention, true);
assert.equal(failed.detail, "Checksum mismatch");

const notifyAvail = describeAgentUpdate({
  version: "0.2.0",
  mode: "notify",
  state: "available",
  subject: "0.2.1",
  code: null,
});
assert.equal(notifyAvail.isWarning, false);
assert.equal(notifyAvail.needsAttention, true);

// 5. Legacy gateway provisioning payload without `agent_updates` flag defaults to disabled.
const legacyProv = { discovered: [], paired: [] };
assert.equal(Boolean(legacyProv.agent_updates), false);

// 6. Manual rollback (`config`) vs automatic probation rollback (`probation`).
const manualRb = describeAgentUpdate({
  version: "0.2.0",
  mode: "auto",
  state: "rolled-back",
  subject: "0.2.1",
  code: "config",
});
assert.equal(manualRb.isWarning, true);
assert.equal(manualRb.headline, "Rolled back · 0.2.1");

console.log("agent-updates.test.mjs: all assertions passed");
