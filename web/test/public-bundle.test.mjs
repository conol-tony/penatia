import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { build } from "vite";

const WEB_ROOT = path.resolve(import.meta.dirname, "..");
const PUBLIC_DIST = path.join(WEB_ROOT, "dist");
const PRIVATE_DIST = path.join(WEB_ROOT, "dist-private");
const PRIVATE_ENTRY = path.join(WEB_ROOT, "src/insights/module.tsx");

// CONTRACT.md §5.1 Bundle acceptance rules:
// Scan public bytes case-insensitively for Insights, ledger, wealth, spending, budget,
// Money & work, Hide amounts, /api/v1/insights and class pattern \bins-[a-z].
// Left-boundary matching catches both standalone words and camelCase identifiers (e.g. insightsToday, spendingWork).
const FORBIDDEN_PUBLIC_PATTERNS = [
  { name: "word/prefix insights", re: /\binsights/i },
  { name: "word/prefix ledger", re: /\bledger/i },
  { name: "word/prefix wealth", re: /\bwealth/i },
  { name: "word/prefix spending", re: /\bspending/i },
  { name: "word/prefix budget", re: /\bbudget/i },
  { name: "label Money & work", re: /Money\s*&\s*work/i },
  { name: "label Hide amounts", re: /Hide\s+amounts/i },
  { name: "path /api/v1/insights", re: /\/api\/v1\/insights/i },
  { name: "class prefix ins-", re: /\bins-[a-z]/i },
];

// Full §8 fixture merchant names, account aliases, symbols (as whole string literals/labels) and distinctive amounts.
const FORBIDDEN_FIXTURE_LITERALS = [
  { name: "fixture amount 298,179.55", re: /298,179\.55|298179\.55/ },
  { name: "fixture amount 2,066.25", re: /2,066\.25|2066\.25/ },
  { name: "fixture amount 488.29", re: /\b488\.29\b/ },
  { name: "fixture merchant Burnt Ends", re: /\bBurnt Ends\b/i },
  { name: "fixture merchant Ya Kun Kaya Toast", re: /\bYa Kun Kaya Toast\b/i },
  { name: "fixture merchant Din Tai Fung", re: /\bDin Tai Fung\b/i },
  { name: "fixture merchant PS.Cafe", re: /\bPS\.Cafe\b/i },
  { name: "fixture merchant Simply Fitness", re: /\bSimply Fitness\b/i },
  { name: "fixture merchant NTUC FairPrice", re: /\bNTUC FairPrice\b/i },
  { name: "fixture merchant Cold Storage", re: /\bCold Storage\b/i },
  { name: "fixture merchant Sheng Siong", re: /\bSheng Siong\b/i },
  { name: "fixture merchant Uniqlo Orchard", re: /\bUniqlo Orchard\b/i },
  { name: "fixture merchant Raffles Medical", re: /\bRaffles Medical\b/i },
  { name: "fixture merchant Netflix", re: /\bNetflix\b/i },
  { name: "fixture merchant Disney+", re: /\bDisney\+/i },
  { name: "fixture merchant Spotify", re: /\bSpotify\b/i },
  { name: "fixture merchant Strava", re: /\bStrava\b/i },
  { name: "fixture merchant iCloud+", re: /\biCloud\+/i },
  { name: "fixture merchant YouTube Premium", re: /\bYouTube Premium\b/i },
  { name: "fixture merchant Grab ride", re: /\bGrab ride\b/i },
  { name: "fixture merchant SimplyGo", re: /\bSimplyGo\b/i },
  { name: "fixture merchant Singtel", re: /\bSingtel\b/i },
  { name: "fixture merchant SP Group", re: /\bSP Group\b/i },
  { name: "fixture merchant Toast Box", re: /\bToast Box\b/i },
  { name: "fixture merchant SQ *KIOSK", re: /SQ \*KIOSK/i },
  { name: "fixture merchant AMZN MKTP SG", re: /\bAMZN MKTP SG\b/i },
  { name: "fixture merchant PAYNOW 8841 LIM", re: /\bPAYNOW 8841 LIM\b/i },
  { name: "fixture merchant HNH TRADING PL", re: /\bHNH TRADING PL\b/i },
  { name: "fixture merchant SHOPEE SG", re: /\bSHOPEE SG\b/i },
  { name: "fixture account alias dbs-savings", re: /\bdbs-savings\b/i },
  { name: "fixture account alias ocbc-card", re: /\bocbc-card\b/i },
  { name: "fixture symbol D05.SI", re: /["'`>]\s*D05\.SI\s*["'`<]/ },
  { name: "fixture symbol QQQ", re: /["'`>]\s*QQQ\s*["'`<]/ },
  { name: "fixture symbol ETH", re: /["'`>]\s*ETH\s*["'`<]/ },
];

function walkFiles(dir, base = dir) {
  const out = [];
  if (!fs.existsSync(dir)) return out;
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    const rel = path.relative(base, full);
    if (entry.isDirectory()) out.push(...walkFiles(full, base));
    else out.push({ full, rel });
  }
  return out;
}

function scanPublicText(text, label) {
  const hits = [];
  for (const pat of FORBIDDEN_PUBLIC_PATTERNS) {
    if (pat.re.test(text)) hits.push(`${label}: matched ${pat.name}`);
  }
  for (const pat of FORBIDDEN_FIXTURE_LITERALS) {
    if (pat.re.test(text)) hits.push(`${label}: matched ${pat.name}`);
  }
  return hits;
}

function scanFixtureLeakage(text, label) {
  const hits = [];
  for (const pat of FORBIDDEN_FIXTURE_LITERALS) {
    if (pat.re.test(text)) hits.push(`${label}: matched ${pat.name}`);
  }
  return hits;
}

function normalizeId(id) {
  return String(id).replaceAll("\\", "/").replace(/^\0/, "");
}

function stripCommentsAndStrings(code) {
  // Replace comments with spaces and string literals with empty quotes so
  // static/side-effect `import ""` and expression-position `import(...)` remain detectable.
  return code
    .replace(/\/\*[\s\S]*?\*\//g, " ")
    .replace(/(^|[^:\\])\/\/[^\n]*/g, "$1 ")
    .replace(/(["'`])(?:\\.|(?!\1)[^\\])*\1/g, '""');
}

function hasPrivateImportStatement(code) {
  const stripped = stripCommentsAndStrings(code);
  // 1. Static / side-effect ES import statements: `import x from ""`, `import {a} from ""`, `import * as a from ""`, `import ""`
  if (/(?:^|[;{}\n])\s*import\s*(?:[\w*{]|"")/m.test(stripped)) return true;
  // 2. Dynamic `import(...)` in any expression position (`await import(...)`, `const x = import(...)`, `return import(...)`)
  if (/(?:^|[^\w$.])import\s*\(/m.test(stripped)) return true;
  return false;
}

function assertEmittedDirectories(publicDir, privateDir, requirePrivate) {
  assert.ok(fs.existsSync(publicDir), "web/dist must exist after build");
  const publicFiles = walkFiles(publicDir);
  assert.ok(publicFiles.length > 0, "web/dist must not be empty");
  for (const { full, rel } of publicFiles) {
    assert.equal(rel.endsWith(".map"), false, `no source maps in web/dist: ${rel}`);
    const content = fs.readFileSync(full, "utf8");
    const hits = scanPublicText(content, `dist/${rel}`);
    assert.deepEqual(hits, [], `dist/${rel} leaked forbidden content: ${hits.join("; ")}`);
  }

  if (requirePrivate) {
    assert.ok(fs.existsSync(privateDir), "web/dist-private must exist whenever src/insights/module.tsx exists");
    const privateFiles = walkFiles(privateDir);
    assert.deepEqual(
      privateFiles.map((f) => f.rel).sort(),
      ["module.css", "module.js"],
      "web/dist-private must contain exactly module.js and module.css",
    );
    const js = fs.readFileSync(path.join(privateDir, "module.js"), "utf8");
    assert.equal(hasPrivateImportStatement(js), false, "emitted dist-private/module.js must have no import statements");
    assert.deepEqual(scanFixtureLeakage(js, "dist-private/module.js"), []);
  }
}

test("scanner catches camelCase identifiers, all §8 fixture merchants, and every import form while ignoring innocuous text", () => {
  assert.deepEqual(scanPublicText('const method = "GET"; const ethernet = true;', "innocuous"), []);
  assert.ok(scanPublicText("const insightsToday = 1;", "camel-insights").length > 0);
  assert.ok(scanPublicText("const spendingWork = 1;", "camel-spending").length > 0);
  assert.ok(scanPublicText("const wealthView = 1;", "camel-wealth").length > 0);
  assert.ok(scanPublicText("const ledgerRow = 1;", "camel-ledger").length > 0);
  assert.ok(scanPublicText("const budgetLimit = 1;", "camel-budget").length > 0);
  assert.ok(scanPublicText('const x = "ETH";', "literal-eth").length > 0);
  assert.ok(scanPublicText('const x = "Netflix";', "literal-netflix").length > 0);
  assert.ok(scanPublicText('const x = "Toast Box";', "literal-toast").length > 0);
  assert.ok(scanPublicText('const x = "dbs-savings";', "literal-alias").length > 0);
  assert.ok(scanPublicText('const x = "298,179.55";', "literal-amt").length > 0);
  assert.ok(scanPublicText('const x = "2,066.25";', "literal-spend").length > 0);
  assert.ok(scanPublicText('const cls = "ins-panel";', "ins-class").length > 0);
  assert.ok(scanPublicText('fetch("/api/v1/insights/today")', "api-path").length > 0);
  assert.ok(scanPublicText("<span>Money & work</span>", "rail-label").length > 0);
  assert.ok(scanPublicText("<button>Hide amounts</button>", "privacy-label").length > 0);

  // Import scanner must catch expression-position dynamic imports and bare side-effect imports
  assert.equal(hasPrivateImportStatement('const s = "import x from y"; console.log(s);'), false);
  assert.equal(hasPrivateImportStatement('const obj = { ["import"]: () => 1 }; obj.import("x");'), false);
  assert.equal(hasPrivateImportStatement('import { x } from "react";'), true);
  assert.equal(hasPrivateImportStatement('import "./side-effect.js";'), true);
  assert.equal(hasPrivateImportStatement('async function f(){ return await import("https://cdn.example/x.js"); }'), true);
  assert.equal(hasPrivateImportStatement('const p = import("./chunk.js");'), true);

  // Missing dist-private/ must fail when src/insights/module.tsx exists
  assert.throws(
    () => assertEmittedDirectories(PUBLIC_DIST, path.join(WEB_ROOT, "dist-private-nonexistent"), true),
    /web\/dist-private must exist/,
  );
});

test("in-memory Vite builds enforce module graph isolation, zero Rollup imports, and zero React copy in private output", async () => {
  const publicModuleIds = [];
  const publicChunks = [];

  await build({
    root: WEB_ROOT,
    configFile: path.join(WEB_ROOT, "vite.config.ts"),
    logLevel: "silent",
    build: { write: false },
    plugins: [
      {
        name: "public-bundle-probe",
        enforce: "post",
        generateBundle: {
          order: "post",
          handler(_opts, bundle) {
            for (const [fileName, item] of Object.entries(bundle)) {
              if (fileName.endsWith(".map")) {
                throw new Error(`Unexpected source map in public bundle: ${fileName}`);
              }
              if (item.type === "chunk") {
                for (const id of Object.keys(item.modules)) publicModuleIds.push(normalizeId(id));
                publicChunks.push({ fileName, content: item.code });
              } else {
                const content = typeof item.source === "string" ? item.source : Buffer.from(item.source).toString("utf8");
                publicChunks.push({ fileName, content });
              }
            }
          },
        },
      },
    ],
  });

  assert.ok(publicModuleIds.length > 0, "public bundle must have modules");
  for (const id of publicModuleIds) {
    assert.equal(id.includes("/src/insights/"), false, `public graph must not include src/insights: ${id}`);
    assert.equal(id.includes("/test/") || id.includes("/fixtures/"), false, `public graph must not include test/fixtures: ${id}`);
  }
  for (const chunk of publicChunks) {
    const hits = scanPublicText(chunk.content, chunk.fileName);
    assert.deepEqual(hits, [], `public chunk ${chunk.fileName} leaked forbidden content: ${hits.join("; ")}`);
  }

  // Private build probe (unconditional when src/insights/module.tsx exists)
  assert.ok(fs.existsSync(PRIVATE_ENTRY), "src/insights/module.tsx must exist");
  const privateModuleIds = [];
  const privateFiles = new Map();
  const privateChunkImports = [];

  await build({
    root: WEB_ROOT,
    configFile: path.join(WEB_ROOT, "vite.insights.config.ts"),
    logLevel: "silent",
    build: { write: false },
    plugins: [
      {
        name: "private-bundle-probe",
        enforce: "post",
        generateBundle: {
          order: "post",
          handler(_opts, bundle) {
            for (const [fileName, item] of Object.entries(bundle)) {
              if (fileName.endsWith(".map")) {
                throw new Error(`Unexpected source map in private bundle: ${fileName}`);
              }
              if (item.type === "chunk") {
                for (const id of Object.keys(item.modules)) privateModuleIds.push(normalizeId(id));
                privateChunkImports.push(...(item.imports ?? []), ...(item.dynamicImports ?? []));
                privateFiles.set(fileName, item.code);
              } else {
                const content = typeof item.source === "string" ? item.source : Buffer.from(item.source).toString("utf8");
                privateFiles.set(fileName, content);
              }
            }
          },
        },
      },
    ],
  });

  assert.deepEqual([...privateFiles.keys()].sort(), ["module.css", "module.js"]);
  assert.deepEqual(privateChunkImports, [], `private bundle must have zero Rollup chunk imports/dynamicImports: ${privateChunkImports.join(", ")}`);

  for (const id of privateModuleIds) {
    assert.equal(id.includes("/test/") || id.includes("/fixtures/"), false, `private graph must not include test/fixtures: ${id}`);
    const isNodeModulesReact =
      id.includes("/node_modules/react/") ||
      id.includes("/node_modules/react-dom/") ||
      id.includes("/node_modules/scheduler/");
    assert.equal(isNodeModulesReact, false, `private graph must not bundle React/ReactDOM/scheduler: ${id}`);
  }

  const moduleJs = privateFiles.get("module.js") ?? "";
  assert.equal(hasPrivateImportStatement(moduleJs), false, "private module.js must contain no remaining import statements");
  const fixtureHits = scanFixtureLeakage(moduleJs, "module.js");
  assert.deepEqual(fixtureHits, [], `private module.js must not contain fixture sample data: ${fixtureHits.join("; ")}`);
});

test("deliberate violations are caught by the Vite graph and scanner probes", async () => {
  // 1. Deliberate forbidden import & merchant literal into public graph caught by probe
  const virtualBadId = "\0virtual-bad-public";
  const caughtIds = [];
  let badCode = "";
  await build({
    root: WEB_ROOT,
    configFile: false,
    logLevel: "silent",
    build: {
      write: false,
      rollupOptions: { input: virtualBadId },
    },
    plugins: [
      {
        name: "deliberate-violation",
        resolveId(id) {
          if (id === virtualBadId) return id;
          if (id === "fake-insights") return path.join(WEB_ROOT, "src/insights/fake.ts");
          return null;
        },
        load(id) {
          if (id === virtualBadId) return 'import { x } from "fake-insights"; console.log(x);';
          if (id.endsWith("src/insights/fake.ts")) return 'export const x = "Hide amounts ins-test 298,179.55 Netflix";';
          return null;
        },
        generateBundle(_opts, bundle) {
          for (const item of Object.values(bundle)) {
            if (item.type === "chunk") {
              for (const mid of Object.keys(item.modules)) caughtIds.push(normalizeId(mid));
              badCode += item.code;
            }
          }
        },
      },
    ],
  });
  assert.ok(caughtIds.some((id) => id.includes("/src/insights/")), "probe must detect src/insights module ID");
  assert.ok(scanPublicText(badCode, "bad").length >= 4, "scanner must catch forbidden label, class, fixture amount, and merchant");

  // 2. Deliberate React bundling in private probe caught
  const reactIds = [];
  await build({
    root: WEB_ROOT,
    configFile: false,
    logLevel: "silent",
    build: {
      write: false,
      rollupOptions: { input: "\0virtual-bad-react" },
    },
    plugins: [
      {
        name: "deliberate-react",
        resolveId(id) {
          if (id === "\0virtual-bad-react") return id;
          return null;
        },
        load(id) {
          if (id === "\0virtual-bad-react") return 'import * as React from "react"; console.log(React.version);';
          return null;
        },
        generateBundle(_opts, bundle) {
          for (const item of Object.values(bundle)) {
            if (item.type === "chunk") {
              for (const mid of Object.keys(item.modules)) reactIds.push(normalizeId(mid));
            }
          }
        },
      },
    ],
  });
  assert.ok(reactIds.some((id) => id.includes("/node_modules/react/")), "probe must detect bundled node_modules/react");

  // 3. Deliberate dynamic external import in private output caught by both AST/text scanner and Rollup metadata
  let dynCode = "";
  const dynImports = [];
  await build({
    root: WEB_ROOT,
    configFile: false,
    logLevel: "silent",
    build: {
      write: false,
      rollupOptions: {
        input: "\0virtual-bad-dyn",
        external: ["https://cdn.example/x.js"],
      },
    },
    plugins: [
      {
        name: "deliberate-dyn-import",
        resolveId(id) {
          if (id === "\0virtual-bad-dyn") return id;
          return null;
        },
        load(id) {
          if (id === "\0virtual-bad-dyn") return 'globalThis.__dynProbe = async () => await import("https://cdn.example/x.js");';
          return null;
        },
        generateBundle(_opts, bundle) {
          for (const item of Object.values(bundle)) {
            if (item.type === "chunk") {
              dynCode += item.code;
              dynImports.push(...(item.imports ?? []), ...(item.dynamicImports ?? []));
            }
          }
        },
      },
    ],
  });
  assert.equal(hasPrivateImportStatement(dynCode), true, "scanner must catch expression-position await import(...)");
  assert.ok(dynImports.length > 0, "Rollup chunk metadata must report dynamic import");
});

test("emitted dist/ and dist-private/ directories satisfy exact file and content boundaries", () => {
  assertEmittedDirectories(PUBLIC_DIST, PRIVATE_DIST, fs.existsSync(PRIVATE_ENTRY));
});
