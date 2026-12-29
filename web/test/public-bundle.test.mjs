import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { build } from "vite";

const WEB_ROOT = path.resolve(import.meta.dirname, "..");
const PUBLIC_DIST = path.join(WEB_ROOT, "dist");
const PRIVATE_DIST = path.join(WEB_ROOT, "dist-private");

// CONTRACT.md §5.1 Bundle acceptance rules:
// Scan public bytes case-insensitively for Insights, ledger, wealth, spending, budget,
// Money & work, Hide amounts, /api/v1/insights and class pattern \bins-[a-z].
// Use token boundaries for individual words so innocuous substrings (e.g. ETH in method) are not false positives.
const FORBIDDEN_PUBLIC_PATTERNS = [
  { name: "word insights", re: /\binsights\b/i },
  { name: "word ledger", re: /\bledger\b/i },
  { name: "word wealth", re: /\bwealth\b/i },
  { name: "word spending", re: /\bspending\b/i },
  { name: "word budget", re: /\bbudget\b/i },
  { name: "label Money & work", re: /Money\s*&\s*work/i },
  { name: "label Hide amounts", re: /Hide\s+amounts/i },
  { name: "path /api/v1/insights", re: /\/api\/v1\/insights/i },
  { name: "class prefix ins-", re: /\bins-[a-z]/i },
];

// Fixture merchants, symbols (as whole string literals / labels) and distinctive formatted fixture amounts (§8).
const FORBIDDEN_FIXTURE_LITERALS = [
  { name: "fixture amount 298,179.55", re: /298,179\.55|298179\.55/ },
  { name: "fixture amount 2,066.25", re: /2,066\.25|2066\.25/ },
  { name: "fixture merchant Burnt Ends", re: /\bBurnt Ends\b/ },
  { name: "fixture merchant Ya Kun Kaya Toast", re: /\bYa Kun Kaya Toast\b/ },
  { name: "fixture merchant Simply Fitness", re: /\bSimply Fitness\b/ },
  { name: "fixture merchant NTUC FairPrice", re: /\bNTUC FairPrice\b/ },
  { name: "fixture merchant Uniqlo Orchard", re: /\bUniqlo Orchard\b/ },
  { name: "fixture merchant Raffles Medical", re: /\bRaffles Medical\b/ },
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

function hasPrivateImportStatement(code) {
  // After inlineDynamicImports + library ES output, zero static or dynamic import statements may remain.
  const withoutStrings = code.replace(/(["'`])(?:\\.|(?!\1)[^\\])*\1/g, '""');
  return /(?:^|[;{}\n])\s*import\s*(?:[\w*{]|\()/m.test(withoutStrings);
}

test("scanner distinguishes innocuous substrings like 'method' from true fixture leakage", () => {
  assert.deepEqual(scanPublicText('const method = "GET"; const ethernet = true;', "innocuous"), []);
  assert.ok(scanPublicText('const x = "ETH";', "literal-eth").length > 0);
  assert.ok(scanPublicText('const x = "298,179.55";', "literal-amt").length > 0);
  assert.ok(scanPublicText('const x = "2,066.25";', "literal-spend").length > 0);
  assert.ok(scanPublicText('const cls = "ins-panel";', "ins-class").length > 0);
  assert.ok(scanPublicText('fetch("/api/v1/insights/today")', "api-path").length > 0);
  assert.ok(scanPublicText('<span>Money & work</span>', "rail-label").length > 0);
  assert.ok(scanPublicText('<button>Hide amounts</button>', "privacy-label").length > 0);
});

test("in-memory Vite builds enforce module graph isolation and zero React copy in private output", async () => {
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

  // Private build probe (if module.tsx exists)
  const privateEntry = path.join(WEB_ROOT, "src/insights/module.tsx");
  if (fs.existsSync(privateEntry)) {
    const privateModuleIds = [];
    const privateFiles = new Map();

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
  }
});

test("deliberate violations are caught by the Vite graph and scanner probes", async () => {
  // 1. Deliberate forbidden import into public graph caught by probe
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
          if (id.endsWith("src/insights/fake.ts")) return 'export const x = "Hide amounts ins-test 298,179.55";';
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
  assert.ok(scanPublicText(badCode, "bad").length >= 3, "scanner must catch forbidden label, class and fixture amount");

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
});

test("emitted dist/ and dist-private/ directories satisfy exact file and content boundaries", () => {
  assert.ok(fs.existsSync(PUBLIC_DIST), "web/dist must exist after build");
  const publicFiles = walkFiles(PUBLIC_DIST);
  assert.ok(publicFiles.length > 0, "web/dist must not be empty");
  for (const { full, rel } of publicFiles) {
    assert.equal(rel.endsWith(".map"), false, `no source maps in web/dist: ${rel}`);
    const content = fs.readFileSync(full, "utf8");
    const hits = scanPublicText(content, `dist/${rel}`);
    assert.deepEqual(hits, [], `dist/${rel} leaked forbidden content: ${hits.join("; ")}`);
  }

  const privateEntry = path.join(WEB_ROOT, "src/insights/module.tsx");
  if (fs.existsSync(privateEntry) && fs.existsSync(PRIVATE_DIST)) {
    const privateFiles = walkFiles(PRIVATE_DIST);
    assert.deepEqual(
      privateFiles.map((f) => f.rel).sort(),
      ["module.css", "module.js"],
      "web/dist-private must contain exactly module.js and module.css",
    );
    const js = fs.readFileSync(path.join(PRIVATE_DIST, "module.js"), "utf8");
    assert.equal(hasPrivateImportStatement(js), false, "emitted dist-private/module.js must have no import statements");
    assert.deepEqual(scanFixtureLeakage(js, "dist-private/module.js"), []);
  }
});
