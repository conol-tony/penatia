// Fixture manifest helper implementing Contract §8.1 canonical query, SHA-256 filenames, and strict lookup.
const assert = require("node:assert/strict");
const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");

function encodeRfc3986(value) {
  const buf = Buffer.from(String(value), "utf8");
  let out = "";
  for (const byte of buf) {
    const isUnreserved =
      (byte >= 0x41 && byte <= 0x5a) || // A-Z
      (byte >= 0x61 && byte <= 0x7a) || // a-z
      (byte >= 0x30 && byte <= 0x39) || // 0-9
      byte === 0x2d || // -
      byte === 0x2e || // .
      byte === 0x5f || // _
      byte === 0x7e;   // ~
    out += isUnreserved ? String.fromCharCode(byte) : `%${byte.toString(16).toUpperCase().padStart(2, "0")}`;
  }
  return out;
}

function byteCompare(a, b) {
  return a < b ? -1 : a > b ? 1 : 0;
}

function canonicalQuery(input) {
  let pairs = [];
  if (typeof input === "string") {
    const trimmed = input.startsWith("?") ? input.slice(1) : input;
    if (!trimmed) return "";
    const sp = new URLSearchParams(trimmed);
    for (const [k, v] of sp.entries()) pairs.push([k, v]);
  } else if (input instanceof URLSearchParams) {
    for (const [k, v] of input.entries()) pairs.push([k, v]);
  } else if (Array.isArray(input)) {
    pairs = input.map(([k, v]) => [String(k), String(v)]);
  } else if (input && typeof input === "object") {
    for (const [k, v] of Object.entries(input)) {
      if (v !== undefined && v !== null) pairs.push([k, String(v)]);
    }
  }
  const encoded = pairs
    .map(([k, v]) => [encodeRfc3986(k), encodeRfc3986(v)])
    .sort((a, b) => byteCompare(a[0], b[0]) || byteCompare(a[1], b[1]));
  return encoded.map(([k, v]) => `${k}=${v}`).join("&");
}

function entryKeyString({ overlay, role, method, path: reqPath, query, step }) {
  return `${overlay}\n${role}\n${method}\n${reqPath}\n${query}\n${step}`;
}

function entryFileName(key) {
  const digest = crypto.createHash("sha256").update(entryKeyString(key), "utf8").digest("hex");
  return `${digest}.json`;
}

function sortEntries(entries) {
  return [...entries].sort(
    (a, b) =>
      byteCompare(a.overlay, b.overlay) ||
      byteCompare(a.role, b.role) ||
      byteCompare(a.path, b.path) ||
      byteCompare(a.query, b.query) ||
      byteCompare(a.method, b.method) ||
      byteCompare(a.step, b.step),
  );
}

function verifyContractCheckValues() {
  assert.equal(
    entryFileName({
      overlay: "base",
      role: "owner",
      method: "GET",
      path: "/api/v1/insights/spending/work",
      query: canonicalQuery("fixed=1&range=mtd"),
      step: "",
    }),
    "07e65c0b20112cf3953818f11c3fd72486918b1a00f1c10155da66490139f23f.json",
  );
  assert.equal(
    entryFileName({
      overlay: "move-nas",
      role: "admin",
      method: "POST",
      path: "/api/v1/locations",
      query: "",
      step: "move-nas/001",
    }),
    "c0e25e495ed210d39e042d4353e18ed1c47538a85b306021480a6d736642386c.json",
  );
  assert.equal(
    entryFileName({
      overlay: "move-nas",
      role: "admin",
      method: "POST",
      path: "/api/v1/locations",
      query: "",
      step: "move-nas/003",
    }),
    "3b6fe8f7f8ee8b96057583726d882d0c5105d282123d466d34e0aabdfdb91077.json",
  );
}

function loadManifest(dir = __dirname) {
  const raw = JSON.parse(fs.readFileSync(path.join(dir, "manifest.json"), "utf8"));
  assert.equal(raw.version, 1);
  const byFile = new Map();
  for (const entry of raw.entries) {
    const expected = entryFileName(entry);
    assert.equal(entry.file, expected, `Manifest digest mismatch for ${entryKeyString(entry)}`);
    assert.ok(!byFile.has(entry.file), `Duplicate manifest entry for ${entry.file}`);
    byFile.set(entry.file, entry);
  }
  return { dir, entries: raw.entries, byFile };
}

function lookupResponse(manifest, key) {
  const normalized = {
    overlay: key.overlay,
    role: key.role,
    method: key.method.toUpperCase(),
    path: key.path,
    query: canonicalQuery(key.query || ""),
    step: key.step || "",
  };
  const file = entryFileName(normalized);
  const entry = manifest.byFile.get(file);
  if (!entry) {
    throw new Error(
      `Missing fixture entry: overlay=${normalized.overlay} role=${normalized.role} ${normalized.method} ${normalized.path}?${normalized.query} step=${normalized.step} (expected ${file})`,
    );
  }
  const bodyPath = path.join(manifest.dir, "bodies", entry.file);
  const json = JSON.parse(fs.readFileSync(bodyPath, "utf8"));
  return { entry, status: entry.status, json };
}

module.exports = {
  encodeRfc3986,
  canonicalQuery,
  entryKeyString,
  entryFileName,
  sortEntries,
  verifyContractCheckValues,
  loadManifest,
  lookupResponse,
};
