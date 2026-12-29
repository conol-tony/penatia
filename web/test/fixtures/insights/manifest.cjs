// Shared Insights fixture manifest helper (CONTRACT.md §8.1).
// Canonicalises queries, computes SHA-256 entry filenames and performs strict lookup with zero fallback.

const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");

const DEFAULT_MONTH = "2026-12";

/** RFC 3986 percent-encoding: unreserved A-Z a-z 0-9 - . _ ~ stay; every other UTF-8 byte becomes %XX upper-case. */
function pctEncode(str) {
  const bytes = Buffer.from(String(str), "utf8");
  let out = "";
  for (const b of bytes) {
    if (
      (b >= 0x41 && b <= 0x5a) ||
      (b >= 0x61 && b <= 0x7a) ||
      (b >= 0x30 && b <= 0x39) ||
      b === 0x2d ||
      b === 0x2e ||
      b === 0x5f ||
      b === 0x7e
    ) {
      out += String.fromCharCode(b);
    } else {
      out += `%${b.toString(16).toUpperCase().padStart(2, "0")}`;
    }
  }
  return out;
}

/** Materialise concrete defaults for Insights GET endpoints at pinned clock T (§8.1). Preserves duplicate keys. */
function applyInsightsDefaults(reqPath, pairs) {
  const out = [...pairs];
  const has = (key) => out.some(([k]) => k === key);

  if (reqPath === "/api/v1/insights/activity") {
    if (!has("range")) out.push(["range", "30d"]);
  } else if (reqPath === "/api/v1/insights/activity/repo") {
    if (!has("range")) out.push(["range", "30d"]);
  } else if (reqPath === "/api/v1/insights/spending/work") {
    if (!has("range")) out.push(["range", "mtd"]);
    if (!has("fixed")) out.push(["fixed", "1"]);
  } else if (reqPath === "/api/v1/insights/spending/personal") {
    if (!has("month")) out.push(["month", DEFAULT_MONTH]);
  } else if (reqPath === "/api/v1/insights/wealth") {
    if (!has("range")) out.push(["range", "12m"]);
    if (!has("ccy")) out.push(["ccy", "SGD"]);
    if (!has("scope")) out.push(["scope", "all"]);
  }
  return out;
}

/** Canonicalise a query string or URLSearchParams per CONTRACT.md §8.1. */
function canonicalQuery(reqPath, rawQuery, opts = {}) {
  const pairs = [];
  if (typeof rawQuery === "string") {
    const clean = rawQuery.startsWith("?") ? rawQuery.slice(1) : rawQuery;
    if (clean.length > 0) {
      for (const part of clean.split("&")) {
        if (!part) continue;
        const eq = part.indexOf("=");
        const rawK = eq >= 0 ? part.slice(0, eq) : part;
        const rawV = eq >= 0 ? part.slice(eq + 1) : "";
        const k = decodeURIComponent(rawK.replaceAll("+", "%20"));
        const v = decodeURIComponent(rawV.replaceAll("+", "%20"));
        pairs.push([k, v]);
      }
    }
  } else if (rawQuery && typeof rawQuery === "object") {
    const entries = rawQuery instanceof URLSearchParams ? [...rawQuery.entries()] : Object.entries(rawQuery);
    for (const [k, v] of entries) {
      if (v !== undefined && v !== null && v !== "") pairs.push([k, String(v)]);
    }
  }

  const withDefaults = opts.materialiseDefaults === false ? pairs : applyInsightsDefaults(reqPath, pairs);
  const encoded = withDefaults.map(([k, v]) => [pctEncode(k), pctEncode(v)]);
  encoded.sort((a, b) => {
    const cmpK = Buffer.compare(Buffer.from(a[0], "utf8"), Buffer.from(b[0], "utf8"));
    if (cmpK !== 0) return cmpK;
    return Buffer.compare(Buffer.from(a[1], "utf8"), Buffer.from(b[1], "utf8"));
  });
  return encoded.map(([k, v]) => `${k}=${v}`).join("&");
}

function entryKey({ overlay, role, method, path: reqPath, query, step }) {
  return `${overlay}\n${role}\n${method}\n${reqPath}\n${query}\n${step}`;
}

function entryFileName(fields) {
  const hash = crypto.createHash("sha256").update(entryKey(fields), "utf8").digest("hex");
  return `${hash}.json`;
}

function loadManifest(dir = __dirname) {
  const manifestPath = path.join(dir, "manifest.json");
  const manifest = JSON.parse(fs.readFileSync(manifestPath, "utf8"));
  const byFile = new Map();
  for (const entry of manifest.entries) {
    const expected = entryFileName(entry);
    if (entry.file !== expected) {
      throw new Error(`Manifest file mismatch for ${entryKey(entry)}: expected ${expected}, got ${entry.file}`);
    }
    if (byFile.has(entry.file)) {
      throw new Error(`Duplicate manifest entry: ${entry.file}`);
    }
    byFile.set(entry.file, entry);
  }

  function lookup({ overlay, role = "owner", method, path: reqPath, query = "", step = "" }) {
    const canonQ = canonicalQuery(reqPath, query);
    const file = entryFileName({ overlay, role, method, path: reqPath, query: canonQ, step });
    const entry = byFile.get(file);
    if (!entry) {
      throw new Error(
        `Missing fixture manifest entry: overlay=${overlay} role=${role} method=${method} path=${reqPath} query=${canonQ} step=${step} (file=${file})`,
      );
    }
    const bodyPath = path.join(dir, "bodies", entry.file);
    const body = JSON.parse(fs.readFileSync(bodyPath, "utf8"));
    return { entry, body };
  }

  function readRequestFile(relPath) {
    return fs.readFileSync(path.join(dir, relPath));
  }

  return { manifest, byFile, lookup, readRequestFile };
}

module.exports = {
  pctEncode,
  canonicalQuery,
  entryKey,
  entryFileName,
  loadManifest,
};
