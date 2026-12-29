// Fixture manifest helper implementing Contract §8.1 canonical query, SHA-256 filenames, and strict lookup.
const assert = require("node:assert/strict");
const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");
const { T, KNOWN_SINCE } = require("./engine.cjs");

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

function queryPairs(input) {
  let pairs = [];
  if (typeof input === "string") {
    const trimmed = input.startsWith("?") ? input.slice(1) : input;
    if (!trimmed) return [];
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
  return pairs;
}

function canonicalQuery(input) {
  const encoded = queryPairs(input)
    .map(([k, v]) => [encodeRfc3986(k), encodeRfc3986(v)])
    .sort((a, b) => byteCompare(a[0], b[0]) || byteCompare(a[1], b[1]));
  return encoded.map(([k, v]) => `${k}=${v}`).join("&");
}

/**
 * §8.1: write out every key that has a concrete default for this path and mode at the pinned clock T.
 * Filters, cursors and absent lists have no default and stay absent; bucket defaults never enter point mode or the reverse.
 */
function materializeDefaults(reqPath, input) {
  const pairs = queryPairs(input);
  const has = (key) => pairs.some(([k]) => k === key);
  const put = (key, value) => {
    if (!has(key)) pairs.push([key, String(value)]);
  };
  if (reqPath === "/api/v1/locations/placements") {
    put("from", KNOWN_SINCE);
    put("to", T);
  } else if (reqPath === "/api/v1/locations/telemetry") {
    if (has("at")) {
      put("max_age_ms", 900_000);
    } else {
      // Same defaults as device telemetry (§4.2): the hour before `to`, in 120 buckets.
      put("to", T);
      put("from", Number(pairs.find(([k]) => k === "to")[1]) - 3_600_000);
      put("buckets", 120);
    }
  } else if (reqPath === "/api/v1/locations/audit") {
    put("limit", 50);
  } else if (/^\/api\/v1\/devices\/\d+\/measurements$/.test(reqPath)) {
    put("from", T - 24 * 3_600_000);
    put("to", T);
  }
  return pairs;
}

/** The canonical query of a request: its own keys plus the materialised defaults. Used for recording and for lookup. */
function requestQuery(reqPath, input) {
  return canonicalQuery(materializeDefaults(reqPath, input));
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
    assert.equal(entry.query, requestQuery(entry.path, entry.query), `Defaults not written out in ${entryKeyString(entry)}`);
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
    query: requestQuery(key.path, key.query || ""),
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

/** Entries of one script slug in operation order. Numbers must run 001, 002, … without gaps or sharing. */
function scriptEntries(manifest, overlay, role, slug) {
  const list = manifest.entries
    .filter((e) => e.overlay === overlay && e.role === role && e.step.startsWith(`${slug}/`))
    .sort((a, b) => byteCompare(a.step, b.step));
  assert.ok(list.length > 0, `No script ${slug} for ${overlay}/${role}`);
  list.forEach((e, i) => assert.equal(e.step, `${slug}/${String(i + 1).padStart(3, "0")}`, `Script ${slug} must number its operations 1, 2, 3, …`));
  return list;
}

/**
 * Turn scripts into the states a replay walks through: `{ write, reads }`, where `reads` maps a request to its step.
 * A slug alone is split at its writes. Otherwise each state names its write and the scripts (or single steps) of its reads.
 */
function scriptStates(manifest, overlay, role, script) {
  const readKey = (e) => `${e.path}?${e.query}`;
  const states = [];
  const addRead = (state, e) => {
    assert.equal(e.method, "GET", `${e.step} must be a read`);
    assert.ok(!state.reads.has(readKey(e)), `One state records ${readKey(e)} twice`);
    state.reads.set(readKey(e), e.step);
  };
  if (typeof script === "string") {
    states.push({ write: null, reads: new Map() });
    for (const e of scriptEntries(manifest, overlay, role, script)) {
      if (e.method === "GET") addRead(states.at(-1), e);
      else states.push({ write: e, reads: new Map() });
    }
    return states;
  }
  const one = (step) => {
    const found = scriptEntries(manifest, overlay, role, step.split("/")[0]).find((e) => e.step === step);
    assert.ok(found, `No operation ${step}`);
    return found;
  };
  for (const { write, reads } of script) {
    const state = { write: write ? one(write) : null, reads: new Map() };
    for (const name of reads) {
      for (const e of name.includes("/") ? [one(name)] : scriptEntries(manifest, overlay, role, name)) addRead(state, e);
    }
    states.push(state);
  }
  return states;
}

module.exports = {
  materializeDefaults,
  requestQuery,
  scriptEntries,
  scriptStates,
  encodeRfc3986,
  canonicalQuery,
  entryKeyString,
  entryFileName,
  sortEntries,
  verifyContractCheckValues,
  loadManifest,
  lookupResponse,
};
