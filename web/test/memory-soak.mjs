#!/usr/bin/env node
// CDP-free macOS external memory soak sampler & GET-only loopback forwarder (Penatia #4).
//
// Zero Playwright, zero DevTools, zero CDP flags/connections, zero shipped bundle instrumentation.
// Test-only visibility/navigation/chart-in-viewport/reload beacon lives strictly inside this
// forwarder's HTML response (never in web/src or web/dist).
// In --auto-token-env mode, the real owner bearer NEVER leaves the forwarder process:
//   - browser receives only a run-scoped opaque session token via one-time /__soak_bootstrap
//   - forwarder swaps it for the real owner bearer ONLY on allowlisted upstream GET/HEAD API paths
//   - child processes (Chrome, vmmap, ps, pmset) run with a sanitized env stripped of owner secrets
//   - summary.json explicitly discloses auto-bootstrap vs manual login

import { execFileSync, spawn, spawnSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import readline from "node:readline/promises";
import { pathToFileURL } from "node:url";
import zlib from "node:zlib";
import {
  ACCEPTANCE_INTERVAL_SEC,
  FORBIDDEN_FLAGS,
  evaluateSoakRun,
  isEligibleTabRendererCommand,
  parseVmmapSummary,
} from "./memory-soak-assert.mjs";

const ALLOWLISTED_UPSTREAM_GET_PATH = /^\/api\/v1\/(devices(\/\d+(\/telemetry)?)?|provisioning|audit)$/;

export function parseArgs(argv) {
  const args = {
    upstream: "http://127.0.0.1:18080",
    out: path.join(os.tmpdir(), `penatia-soak-${Date.now()}`),
    minutes: 60,
    intervalSec: ACCEPTANCE_INTERVAL_SEC,
    device: 5,
    buckets: 240,
    rangeKey: null,
    overview: false,
    overnight: false,
    pid: null,
    autoTokenEnv: null,
    scrollTarget: null,
    fixture4Gpu: false,
    distDir: path.resolve(path.dirname(new URL(import.meta.url).pathname), "../dist"),
    chrome: "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  };
  for (let i = 2; i < argv.length; i++) {
    const k = argv[i];
    if (k === "--upstream") args.upstream = argv[++i];
    else if (k === "--out") args.out = argv[++i];
    else if (k === "--minutes") args.minutes = Number(argv[++i]);
    else if (k === "--interval") args.intervalSec = Number(argv[++i]);
    else if (k === "--device") args.device = Number(argv[++i]);
    else if (k === "--buckets") args.buckets = Number(argv[++i]);
    else if (k === "--range") args.rangeKey = argv[++i];
    else if (k === "--overview") args.overview = true;
    else if (k === "--overnight") args.overnight = true;
    else if (k === "--pid") args.pid = Number(argv[++i]);
    else if (k === "--auto-token-env") args.autoTokenEnv = argv[++i];
    else if (k === "--scroll-target") args.scrollTarget = argv[++i];
    else if (k === "--fixture-4gpu") args.fixture4Gpu = true;
    else if (k === "--dist-dir") args.distDir = path.resolve(argv[++i]);
    else if (k === "--chrome") args.chrome = argv[++i];
    else throw new Error(`Unknown option: ${k}`);
  }
  if (!args.rangeKey && !args.overview) {
    const map = { 90: "15m", 120: "1h", 180: "6h", 240: "24h" };
    args.rangeKey = map[args.buckets] ?? "24h";
  }
  return args;
}

/** Strip owner credential variables and any variable holding the secret value from child process env. */
export function buildSanitizedChildEnv(parentEnv, { secretEnvName = null, secretValue = null } = {}) {
  const clean = {};
  for (const [k, v] of Object.entries(parentEnv)) {
    if (k === "PENATIA_OWNER_TOKEN" || (secretEnvName && k === secretEnvName)) continue;
    if (secretValue && typeof v === "string" && v.includes(secretValue)) continue;
    clean[k] = v;
  }
  return clean;
}

/** Filter Chrome child processes strictly to eligible page tab renderers (no GPU/utility/extension/webui). */
export function selectEligibleRenderers(children, rootPid) {
  return children.filter((p) => p.ppid === rootPid && isEligibleTabRendererCommand(p.command));
}

/** Verify disposable profile has no DevToolsActivePort file or auto-open DevTools preferences, and root has no listening debug socket. */
export function verifyDisposableProfileClean(userDataDir, rootPid, childEnv = process.env) {
  const devToolsPortPath = userDataDir ? path.join(userDataDir, "DevToolsActivePort") : null;
  const devToolsPortFilePresent = Boolean(devToolsPortPath && fs.existsSync(devToolsPortPath));
  let prefsClean = Boolean(userDataDir);
  if (userDataDir) {
    const prefsPath = path.join(userDataDir, "Default", "Preferences");
    if (fs.existsSync(prefsPath)) {
      try {
        const raw = fs.readFileSync(prefsPath, "utf8");
        if (/"auto_open_devtools_for_tabs"\s*:\s*true/i.test(raw)) prefsClean = false;
      } catch {
        prefsClean = false;
      }
    }
  }
  let lsofChecked = false;
  let debuggingListenerDetected = false;
  if (Number.isInteger(rootPid) && rootPid > 0) {
    const res = spawnSync("lsof", ["-w", "-nP", "-a", "-p", String(rootPid), "-iTCP", "-sTCP:LISTEN"], {
      encoding: "utf8",
      env: childEnv,
      stdio: ["ignore", "pipe", "pipe"],
    });
    if (!res.error) {
      const stderr = String(res.stderr || "").trim();
      const stdout = String(res.stdout || "").trim();
      if (res.status === 0) {
        lsofChecked = true;
        if (stdout.split("\n").filter(Boolean).length > 1) debuggingListenerDetected = true;
      } else if (res.status === 1 && stderr.length === 0) {
        // lsof exits 1 with empty stderr when there are zero matching listening TCP sockets.
        lsofChecked = true;
      }
    }
  }
  return {
    clean: !devToolsPortFilePresent && prefsClean && lsofChecked && !debuggingListenerDetected,
    devToolsPortFilePresent,
    prefsClean,
    lsofChecked,
    debuggingListenerDetected,
  };
}

function decompressBuffer(buf, encoding) {
  const enc = (encoding || "identity").toLowerCase().trim();
  if (enc === "gzip") return zlib.gunzipSync(buf);
  if (enc === "deflate") return zlib.inflateSync(buf);
  if (enc === "br") return zlib.brotliDecompressSync(buf);
  return buf;
}

function makeForwarderInjectedScript({ autoBootstrap, expectedHash, scrollTarget }) {
  // Test-only visibility/navigation/chart-in-viewport/reload logger injected strictly by the soak
  // forwarder (NEVER in web/src or web/dist). Strictly GET-only beacons, zero owner secrets.
  return `<script>(function(){
    var send = function(kind, extra){
      try {
        var q = "/__soak_event?kind=" + encodeURIComponent(kind)
          + "&hidden=" + (document.hidden ? "1" : "0")
          + "&hash=" + encodeURIComponent(location.hash || "#/")
          + (extra || "");
        fetch(q, { cache: "no-store", keepalive: true }).catch(function(){});
      } catch(e){}
    };
    ${
      autoBootstrap
        ? `try {
            var xhr = new XMLHttpRequest();
            xhr.open("GET", "/__soak_bootstrap", false);
            xhr.send();
            if (xhr.status === 200) {
              var cfg = JSON.parse(xhr.responseText);
              if (cfg.token) localStorage.setItem("penatia.token", cfg.token);
              if (cfg.rangeStorageKey && cfg.rangeKey) localStorage.setItem(cfg.rangeStorageKey, cfg.rangeKey);
              if (cfg.hash && location.hash !== cfg.hash) location.hash = cfg.hash;
            }
          } catch(e){}`
        : ""
    }
    document.addEventListener("visibilitychange", function(){ send(document.hidden ? "hidden" : "visible"); });
    window.addEventListener("hashchange", function(){ send("hashchange"); });
    window.addEventListener("pagehide", function(){ send("pagehide"); });
    window.addEventListener("beforeunload", function(){ send("beforeunload"); });
    window.addEventListener("load", function(){
      send("load");
      var targetId = ${JSON.stringify(scrollTarget || null)};
      var expectedHash = ${JSON.stringify(expectedHash || "#/")};
      var tries = 0;
      var iv = setInterval(function(){
        tries++;
        var hashOk = (location.hash || "#/") === expectedHash;
        if (hashOk && !document.hidden) {
          if (targetId) {
            var el = document.getElementById(targetId);
            var hasChart = el && Boolean(el.querySelector("svg .line, svg path, svg"));
            if (el && hasChart) {
              el.scrollIntoView({ behavior: "instant", block: "start" });
              var r = el.getBoundingClientRect();
              var inView = r.width > 0 && r.height > 0 && r.bottom > 0 && r.top < window.innerHeight;
              if (inView) {
                clearInterval(iv);
                send("ready", "&chartId=" + encodeURIComponent(targetId) + "&chartInViewport=1");
                return;
              }
            }
          } else {
            var content = document.querySelector(".tile, .device-tile, .panel, .chart-panel, .device-head, svg, main a");
            if (content) {
              clearInterval(iv);
              send("ready", "&chartInViewport=1");
              return;
            }
          }
        }
        if (tries >= 200) {
          clearInterval(iv);
          send("ready_timeout", "&chartId=" + encodeURIComponent(targetId || "") + "&chartInViewport=0");
        }
      }, 250);
    });
  })();</script>`;
}

export function startGetOnlyForwarder(upstreamBase, logPath, validityPath, opts = {}) {
  const upstream = new URL(upstreamBase);
  const entries = [];
  const validityEvents = [];
  let bootstrapUsed = false;

  // Confine real owner token strictly to the forwarder process; browser only gets an opaque token.
  const realOwnerToken = opts.realOwnerToken || null;
  const browserOpaqueToken = realOwnerToken ? `soak-${crypto.randomBytes(24).toString("hex")}` : null;
  const bootstrapPayload =
    opts.bootstrapConfig && browserOpaqueToken
      ? {
          token: browserOpaqueToken,
          hash: opts.bootstrapConfig.hash,
          rangeStorageKey: opts.bootstrapConfig.rangeStorageKey,
          rangeKey: opts.bootstrapConfig.rangeKey,
        }
      : null;

  const injectedTag = makeForwarderInjectedScript({
    autoBootstrap: Boolean(bootstrapPayload),
    expectedHash: opts.expectedHash || "#/",
    scrollTarget: opts.scrollTarget || null,
  });

  const server = http.createServer((req, res) => {
    if (req.method !== "GET" && req.method !== "HEAD") {
      res.writeHead(405, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ error: "GET-only soak forwarder" }));
      return;
    }
    const url = new URL(req.url || "/", `http://${upstream.host}`);

    if (url.pathname === "/__soak_bootstrap") {
      if (!bootstrapPayload || bootstrapUsed) {
        res.writeHead(404, { "Content-Type": "application/json", "Cache-Control": "no-store" });
        res.end("{}");
        return;
      }
      bootstrapUsed = true;
      res.writeHead(200, { "Content-Type": "application/json", "Cache-Control": "no-store" });
      res.end(JSON.stringify(bootstrapPayload));
      return;
    }

    if (url.pathname === "/__soak_event") {
      const ev = {
        ts: Date.now(),
        kind: url.searchParams.get("kind") || "unknown",
        hidden: url.searchParams.get("hidden") === "1",
        hash: url.searchParams.get("hash") || "#/",
        chartId: url.searchParams.get("chartId") || null,
        chartInViewport: url.searchParams.has("chartInViewport")
          ? url.searchParams.get("chartInViewport") === "1"
          : null,
      };
      validityEvents.push(ev);
      if (validityPath) fs.appendFileSync(validityPath, JSON.stringify(ev) + "\n");
      res.writeHead(204, { "Cache-Control": "no-store" });
      res.end();
      return;
    }

    const proxyHeaders = { ...req.headers, host: upstream.host, "accept-encoding": "identity" };
    // Substitute real owner bearer ONLY on allowlisted upstream GET/HEAD API paths when the browser
    // presents the run-scoped opaque token. Never forward the real token anywhere else.
    if (browserOpaqueToken && realOwnerToken) {
      const auth = String(req.headers.authorization || "");
      if (auth === `Bearer ${browserOpaqueToken}`) {
        if (ALLOWLISTED_UPSTREAM_GET_PATH.test(url.pathname)) {
          proxyHeaders.authorization = `Bearer ${realOwnerToken}`;
        } else {
          delete proxyHeaders.authorization;
        }
      }
    }

    const proxyReq = http.request(
      {
        hostname: upstream.hostname,
        port: upstream.port || 80,
        path: url.pathname + url.search,
        method: req.method,
        headers: proxyHeaders,
      },
      (proxyRes) => {
        const chunks = [];
        proxyRes.on("data", (chunk) => chunks.push(chunk));
        proxyRes.on("end", () => {
          const rawBuf = Buffer.concat(chunks);
          const contentEncoding = String(proxyRes.headers["content-encoding"] || "identity");
          let decodedBuf = rawBuf;
          try {
            decodedBuf = decompressBuffer(rawBuf, contentEncoding);
          } catch {}

          const isHtmlDoc =
            (url.pathname === "/" || url.pathname === "/index.html") &&
            String(proxyRes.headers["content-type"] || "").includes("text/html");

          if (isHtmlDoc && req.method === "GET") {
            const html = decodedBuf.toString("utf8");
            const patched = html.includes("</head>")
              ? html.replace("</head>", `${injectedTag}</head>`)
              : `${injectedTag}${html}`;
            const outBuf = Buffer.from(patched, "utf8");
            const headers = { ...proxyRes.headers };
            delete headers["content-encoding"];
            headers["content-length"] = String(outBuf.length);
            res.writeHead(proxyRes.statusCode || 200, headers);
            res.end(outBuf);
          } else {
            res.writeHead(proxyRes.statusCode || 502, proxyRes.headers);
            res.end(rawBuf);
          }

          const deviceMatch = /^\/api\/v1\/devices\/(\d+)\/telemetry$/.exec(url.pathname);
          const caps = url.searchParams.has("capabilities")
            ? (url.searchParams.get("capabilities") || "").split(",").filter(Boolean)
            : [];
          const from = url.searchParams.has("from") ? Number(url.searchParams.get("from")) : null;
          const to = url.searchParams.has("to") ? Number(url.searchParams.get("to")) : null;
          const buckets = url.searchParams.has("buckets") ? Number(url.searchParams.get("buckets")) : null;
          const bucketMs =
            Number.isFinite(from) && Number.isFinite(to) && Number.isFinite(buckets) && buckets > 0
              ? (to - from) / buckets
              : null;
          const hasCpu = caps.includes("x.host.cpu-percent");
          const hasMemoryPct = caps.includes("x.host.memory-percent");
          const isCpuStream =
            Boolean(deviceMatch) &&
            caps.length === 1 &&
            hasCpu &&
            buckets === 30 &&
            Number.isFinite(from) &&
            Number.isFinite(to) &&
            to - from === 300_000;
          const isMiniStream =
            Boolean(deviceMatch) &&
            !isCpuStream &&
            bucketMs !== null &&
            Math.abs(bucketMs - 60_000) < 1 &&
            (buckets === 60 || buckets === 2) &&
            caps.length <= 4;
          const isGpuStream =
            Boolean(deviceMatch) &&
            !isCpuStream &&
            !isMiniStream &&
            caps.length > 0 &&
            caps.every((id) => id.startsWith("x.host.gpu-"));
          const isMainStream = Boolean(deviceMatch) && !isCpuStream && !isMiniStream && !isGpuStream;

          const entry = {
            ts: Date.now(),
            status: proxyRes.statusCode || 0,
            wireBytes: rawBuf.length,
            decodedBytes: decodedBuf.length,
            contentEncoding,
            pathname: url.pathname,
            device: deviceMatch ? Number(deviceMatch[1]) : null,
            from,
            to,
            buckets,
            bucketMs,
            capCount: deviceMatch ? caps.length : null,
            hasCpu: deviceMatch ? hasCpu : null,
            hasMemoryPct: deviceMatch ? hasMemoryPct : null,
            isCpuStream: deviceMatch ? isCpuStream : null,
            isMiniStream: deviceMatch ? isMiniStream : null,
            isGpuStream: deviceMatch ? isGpuStream : null,
            isMainStream: deviceMatch ? isMainStream : null,
            format: url.searchParams.get("format"),
          };
          entries.push(entry);
          if (logPath) fs.appendFileSync(logPath, JSON.stringify(entry) + "\n");
        });
      },
    );
    proxyReq.on("error", () => {
      if (!res.headersSent) res.writeHead(502);
      res.end();
    });
    proxyReq.end();
  });

  return new Promise((resolve) => {
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      resolve({ server, port: addr.port, entries, validityEvents, browserOpaqueToken });
    });
  });
}

function readProcessInfo(pid, childEnv = process.env) {
  try {
    const out = execFileSync("ps", ["-o", "pid=,ppid=,rss=,lstart=,command=", "-p", String(pid)], {
      encoding: "utf8",
      env: childEnv,
    }).trim();
    if (!out) return null;
    const m = /^\s*(\d+)\s+(\d+)\s+(\d+)\s+([A-Z][a-z]{2}\s+[A-Z][a-z]{2}\s+\d+\s+[\d:]+\s+\d{4})\s+(.*)$/.exec(out);
    if (!m) return null;
    return {
      pid: Number(m[1]),
      ppid: Number(m[2]),
      rssMiB: Number((Number(m[3]) / 1024).toFixed(2)),
      startTime: m[4].trim(),
      command: m[5],
    };
  } catch {
    return null;
  }
}

function listChildProcesses(rootPid, childEnv = process.env) {
  const out = execFileSync("ps", ["-axo", "pid=,ppid=,rss=,lstart=,command="], {
    encoding: "utf8",
    maxBuffer: 8 * 1024 * 1024,
    env: childEnv,
  });
  const list = [];
  for (const line of out.trim().split("\n")) {
    const m = /^\s*(\d+)\s+(\d+)\s+(\d+)\s+([A-Z][a-z]{2}\s+[A-Z][a-z]{2}\s+\d+\s+[\d:]+\s+\d{4})\s+(.*)$/.exec(line);
    if (!m) continue;
    const ppid = Number(m[2]);
    if (ppid !== rootPid) continue;
    list.push({
      pid: Number(m[1]),
      ppid,
      rssMiB: Number((Number(m[3]) / 1024).toFixed(2)),
      startTime: m[4].trim(),
      command: m[5],
    });
  }
  return list;
}

function readAuxProcesses(chromeRootPid, childEnv = process.env) {
  let gpuMiB = 0;
  let networkMiB = 0;
  for (const proc of listChildProcesses(chromeRootPid, childEnv)) {
    if (proc.command.includes("--type=gpu-process")) gpuMiB += proc.rssMiB;
    if (proc.command.includes("--utility-sub-type=network.mojom.NetworkService")) networkMiB += proc.rssMiB;
  }
  return { gpuMiB: Number(gpuMiB.toFixed(2)), networkMiB: Number(networkMiB.toFixed(2)) };
}

async function checkMacOsSleepBetween(startTs, endTs, childEnv = process.env) {
  return await new Promise((resolve) => {
    const events = [];
    let settled = false;
    const finish = (checked) => {
      if (settled) return;
      settled = true;
      resolve({ checked, sleepEvents: events });
    };
    try {
      const child = spawn("/usr/bin/pmset", ["-g", "log"], {
        stdio: ["ignore", "pipe", "ignore"],
        env: childEnv,
      });
      let buf = "";
      child.stdout.setEncoding("utf8");
      child.stdout.on("data", (chunk) => {
        buf += chunk;
        let idx;
        while ((idx = buf.indexOf("\n")) !== -1) {
          const line = buf.slice(0, idx);
          buf = buf.slice(idx + 1);
          if (!/\b(Entering Sleep|DarkWake|Wake from)\b/.test(line)) continue;
          const m = /^(\d{4}-\d{2}-\d{2}\s+\d{2}:\d{2}:\d{2}\s+[+-]\d{4})/.exec(line);
          if (!m) continue;
          const ts = Date.parse(m[1]);
          if (Number.isFinite(ts) && ts >= startTs && ts <= endTs) {
            events.push(line.trim());
          }
        }
      });
      child.on("error", () => finish(false));
      child.on("close", (code) => finish(code === 0));
    } catch {
      finish(false);
    }
  });
}

function captureVmmap(pid, dumpFile = null, childEnv = process.env) {
  const raw = execFileSync("vmmap", ["-summary", String(pid)], {
    encoding: "utf8",
    maxBuffer: 4 * 1024 * 1024,
    env: childEnv,
  });
  if (dumpFile) fs.writeFileSync(dumpFile, raw);
  return parseVmmapSummary(raw);
}

function hasForbiddenFlag(cmd) {
  return FORBIDDEN_FLAGS.some((f) => typeof cmd === "string" && cmd.includes(f));
}

/** Pure sampler-to-evaluator input builder (exported for direct unit testing of truthful propagation). */
export function buildEvaluationInput({
  diagnosticOnly,
  chromeRootProc,
  profileCheck,
  launchFlags,
  cdpDetected,
  pmsetSleep,
  monoWallDriftSleep,
  rendererCandidates,
  taskManagerConfirmed,
  samples,
  args,
  startTs,
  endTs,
  forwarderEntries,
  validityEvents,
  expectedHash,
}) {
  const sanitizedFlags = (launchFlags || []).map((f) =>
    f.startsWith("--user-data-dir=") ? "--user-data-dir=<disposable>" : f,
  );
  const effectiveDiagnostic = Boolean(diagnosticOnly) || args.intervalSec !== ACCEPTANCE_INTERVAL_SEC;
  return {
    diagnosticOnly: effectiveDiagnostic,
    chromeRootPid: chromeRootProc?.pid ?? null,
    chromeRootStartTime: chromeRootProc?.startTime ?? null,
    chromeRootCommand: chromeRootProc?.command ?? null,
    chromeSettingsVerified: Boolean(profileCheck?.clean),
    rendererCandidates: (rendererCandidates || []).map((c) => ({
      pid: c.pid,
      rssMiB: c.rssMiB,
      startTime: c.startTime,
    })),
    taskManagerConfirmed: Boolean(taskManagerConfirmed),
    launchFlags: sanitizedFlags,
    cdpDetected: Boolean(cdpDetected),
    // Propagate pmsetSleep.checked truthfully (never hardcode true); monotonic drift is a second check.
    sleepCheckPresent: Boolean(pmsetSleep?.checked),
    sleepDetected: Boolean(monoWallDriftSleep) || Boolean(pmsetSleep?.sleepEvents?.length),
    samples,
    expectedMinutes: args.minutes,
    intervalSec: args.intervalSec,
    overnight: Boolean(args.overnight),
    startTs,
    endTs,
    forwarderEntries,
    visibilityEvents: validityEvents,
    expectedHash,
    expectedScrollTarget: args.scrollTarget || null,
    expectedDevice: args.overview ? undefined : args.device,
    expectedRangeBuckets: args.overview ? undefined : args.buckets,
    isOverview: Boolean(args.overview),
  };
}

/**
 * Self-contained loopback upstream serving built `web/dist` and a large host
 * fixture with 4 full discrete GPUs (12 GPU history series) for live browser
 * memory-soak runs (`--fixture-4gpu`).
 */
export function startFourGpuFixtureServer(distDir, deviceId = 5) {
  const mime = (p) =>
    p.endsWith(".html")
      ? "text/html; charset=utf-8"
      : p.endsWith(".js")
        ? "application/javascript; charset=utf-8"
        : p.endsWith(".css")
          ? "text/css; charset=utf-8"
          : p.endsWith(".svg")
            ? "image/svg+xml"
            : "application/octet-stream";

  const makeCap = (id, value, at, unit = null) => ({
    id,
    label: id,
    type: typeof value === "string" ? "text" : "float",
    unit,
    min: null,
    max: null,
    readable: true,
    writable: false,
    reportable: true,
    nullable: true,
    can_set: false,
    fidelity: "reported",
    choices: [],
    value,
    reported_at: at,
    pending: false,
  });

  const buildDevice = (at) => {
    const gpuCaps = [
      makeCap("x.host.gpu-scan", JSON.stringify({ v: 1, n: 4, more: 0 }), at),
      ...[1, 2, 3, 4].flatMap((n) => {
        const gid = `f0000000000${n}`;
        const info = JSON.stringify({
          v: 1,
          model: `NVIDIA RTX 4090 #${n}`,
          vendor: "nvidia",
          driver: "nvidia 560.35.03",
          kind: "discrete",
          mem: "dedicated",
          state: "ok",
          src: "nvidia-smi",
          vram_total: 24 * 1024 ** 3,
          power_limit: 450,
          clock_max: 2520,
        });
        return [
          makeCap(`x.host.gpu-${gid}-info`, info, at),
          makeCap(`x.host.gpu-${gid}-utilization`, 25 + n * 12, at, "%"),
          makeCap(`x.host.gpu-${gid}-awake`, null, at, "%"),
          makeCap(`x.host.gpu-${gid}-vram-used`, n * 3 * 1024 ** 3, at, "B"),
          makeCap(`x.host.gpu-${gid}-shared-used`, null, at, "B"),
          makeCap(`x.host.gpu-${gid}-temperature`, 58 + n * 4, at, "°C"),
          makeCap(`x.host.gpu-${gid}-power`, 160 + n * 35, at, "W"),
          makeCap(`x.host.gpu-${gid}-clock`, 2100 + n * 60, at, "MHz"),
        ];
      }),
    ];
    return {
      id: deviceId,
      plugin: "dev.conol.host@soak-4gpu",
      key: "host",
      name: "Quad GPU Soak Host",
      vendor: null,
      model: "Penatia Agent",
      lifecycle: "ready",
      availability: "available",
      endpoints: [
        {
          number: 1,
          device_type: null,
          label: "Processor",
          capabilities: [
            makeCap("x.host.cpu-percent", 22, at, "%"),
            makeCap("x.host.cpu-count", 16, at),
            makeCap("x.host.load-1m", 1.2, at),
            makeCap("x.host.load-5m", 1.1, at),
            makeCap("x.host.load-15m", 0.9, at),
            ...gpuCaps,
          ],
        },
        {
          number: 2,
          device_type: null,
          label: "Memory",
          capabilities: [
            makeCap("x.host.memory-percent", 42, at, "%"),
            makeCap("x.host.memory-used", 26e9, at, "B"),
            makeCap("x.host.memory-total", 64e9, at, "B"),
            makeCap("x.host.swap-used", 0, at, "B"),
            makeCap("x.host.swap-total", 8e9, at, "B"),
          ],
        },
        {
          number: 3,
          device_type: null,
          label: "Network",
          capabilities: [
            makeCap("x.host.network-rx-bps", 420_000, at, "B/s"),
            makeCap("x.host.network-tx-bps", 180_000, at, "B/s"),
          ],
        },
        {
          number: 4,
          device_type: null,
          label: "Storage",
          capabilities: [
            makeCap("x.host.disk-used", 400e9, at, "B"),
            makeCap("x.host.disk-free", 600e9, at, "B"),
            makeCap("x.host.disk-read-bps", 120_000, at, "B/s"),
            makeCap("x.host.disk-write-bps", 90_000, at, "B/s"),
          ],
        },
        {
          number: 5,
          device_type: null,
          label: "Agents",
          capabilities: [makeCap("x.host.agents", 2, at)],
        },
      ],
    };
  };

  const sendJson = (req, res, payload) => {
    const raw = Buffer.from(JSON.stringify(payload), "utf8");
    if (String(req.headers["accept-encoding"] || "").includes("gzip")) {
      const gz = zlib.gzipSync(raw);
      res.writeHead(200, {
        "content-type": "application/json",
        "content-encoding": "gzip",
        "content-length": String(gz.length),
      });
      res.end(gz);
    } else {
      res.writeHead(200, {
        "content-type": "application/json",
        "content-length": String(raw.length),
      });
      res.end(raw);
    }
  };

  const server = http.createServer((req, res) => {
    const u = new URL(req.url || "/", "http://127.0.0.1");
    const at = Date.now();
    if (u.pathname === "/api/v1/devices") {
      return sendJson(req, res, { devices: [buildDevice(at)] });
    }
    if (u.pathname === "/api/v1/provisioning") {
      return sendJson(req, res, { discovered: [], paired: [] });
    }
    if (u.pathname === "/api/v1/audit") {
      return sendJson(req, res, { audit: [] });
    }
    if (u.pathname === `/api/v1/devices/${deviceId}/telemetry`) {
      const caps = (u.searchParams.get("capabilities") || "").split(",").filter(Boolean);
      const from = Number(u.searchParams.get("from")) || at - 86_400_000;
      const to = Number(u.searchParams.get("to")) || at;
      const buckets = Math.max(1, Number(u.searchParams.get("buckets")) || 120);
      const format = u.searchParams.get("format");
      const bucketMs = (to - from) / buckets;
      const series = caps.map((c, sIdx) => {
        const points = [];
        for (let i = 0; i < buckets; i++) {
          const v = c.endsWith("-vram-used")
            ? 6 * 1024 ** 3 + ((i + sIdx) % 7) * 128 * 1024 ** 2
            : 30 + ((i + sIdx) % 30);
          points.push(
            format === "compact-v1"
              ? [i, v, v - 1, v + 1, 2]
              : { t: Math.round(from + (i + 0.5) * bucketMs), v, min: v - 1, max: v + 1, n: 2 },
          );
        }
        return { endpoint: 1, capability: c, unit: null, fidelity: "reported", points };
      });
      return sendJson(req, res, {
        ...(format === "compact-v1" ? { format: "compact-v1" } : {}),
        device: deviceId,
        from,
        to,
        bucket_ms: bucketMs,
        series,
      });
    }
    const rel = u.pathname === "/" ? "index.html" : u.pathname.replace(/^\/+/, "");
    const filePath = path.resolve(distDir, rel);
    if (!filePath.startsWith(path.resolve(distDir)) || !fs.existsSync(filePath) || fs.statSync(filePath).isDirectory()) {
      res.writeHead(404);
      res.end("not found");
      return;
    }
    const body = fs.readFileSync(filePath);
    res.writeHead(200, { "content-type": mime(filePath), "content-length": String(body.length) });
    res.end(body);
  });

  return new Promise((resolve) => {
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      resolve({ server, port: addr.port, url: `http://127.0.0.1:${addr.port}` });
    });
  });
}

async function main() {
  const args = parseArgs(process.argv);
  fs.mkdirSync(args.out, { recursive: true });
  const forwarderLog = path.join(args.out, "forwarder.jsonl");
  const validityLog = path.join(args.out, "validity.jsonl");
  const sampleLog = path.join(args.out, "samples.jsonl");
  fs.writeFileSync(forwarderLog, "");
  fs.writeFileSync(validityLog, "");
  fs.writeFileSync(sampleLog, "");

  const expectedHash = args.overview ? "#/" : `#/devices/${args.device}`;
  let realOwnerToken = null;
  let bootstrapConfig = null;
  let fixtureUpstream = null;
  if (args.fixture4Gpu) {
    fixtureUpstream = await startFourGpuFixtureServer(args.distDir, args.device);
    args.upstream = fixtureUpstream.url;
    realOwnerToken = "fixture-4gpu-token";
    bootstrapConfig = {
      hash: expectedHash,
      rangeStorageKey: args.overview ? null : `penatia.range.${args.device}`,
      rangeKey: args.overview ? null : args.rangeKey,
    };
  } else if (args.autoTokenEnv) {
    realOwnerToken = process.env[args.autoTokenEnv] || null;
    if (!realOwnerToken) throw new Error(`Environment variable ${args.autoTokenEnv} is not set`);
    bootstrapConfig = {
      hash: expectedHash,
      rangeStorageKey: args.overview ? null : `penatia.range.${args.device}`,
      rangeKey: args.overview ? null : args.rangeKey,
    };
  }
  const childEnv = buildSanitizedChildEnv(process.env, {
    secretEnvName: args.autoTokenEnv,
    secretValue: realOwnerToken,
  });

  let forwarder = null;
  let chromeChild = null;
  let userDataDir = null;

  try {
    forwarder = await startGetOnlyForwarder(args.upstream, forwarderLog, validityLog, {
      realOwnerToken,
      bootstrapConfig,
      expectedHash,
      scrollTarget: args.scrollTarget,
    });
    const url = `http://127.0.0.1:${forwarder.port}/${expectedHash}`;
    console.log(`GET-only forwarder listening on http://127.0.0.1:${forwarder.port}/ -> ${args.upstream}`);

    let launchFlags = [];
    let chromeVersion = "unknown";
    let chromeRootProc = null;
    let profileCheck = { clean: false, devToolsPortFilePresent: false, prefsClean: false, debuggingListenerDetected: false };
    let rendererCandidates = [];
    let taskManagerConfirmed = false;
    const diagnosticOnly = Boolean(args.pid) || args.intervalSec !== ACCEPTANCE_INTERVAL_SEC;

    try {
      chromeVersion = execFileSync(args.chrome, ["--version"], { encoding: "utf8", env: childEnv }).trim();
    } catch {}

    if (args.pid) {
      console.warn("WARNING: --pid mode is diagnostic only and will fail acceptance.");
    } else {
      userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), "penatia-clean-profile-"));
      launchFlags = [
        "--incognito",
        `--user-data-dir=${userDataDir}`,
        "--disable-extensions",
        "--disable-features=SpareRendererForSitePerProcess",
        "--no-first-run",
        "--no-default-browser-check",
        "--window-size=1440,900",
        url,
      ];
      chromeChild = spawn(args.chrome, launchFlags, { stdio: "ignore", env: childEnv });
      await new Promise((r) => setTimeout(r, 1500));
      chromeRootProc = readProcessInfo(chromeChild.pid, childEnv);
      if (!chromeRootProc) throw new Error(`Launched Chrome root PID=${chromeChild.pid} exited early`);
      if (hasForbiddenFlag(chromeRootProc.command)) {
        throw new Error("Refusing instrumented Chrome root process");
      }
      profileCheck = verifyDisposableProfileClean(userDataDir, chromeRootProc.pid, childEnv);
      if (!profileCheck.clean) {
        throw new Error(`Disposable Chrome profile failed cleanliness verification: ${JSON.stringify(profileCheck)}`);
      }
      console.log(`Launched clean headed Incognito Chrome (root PID=${chromeRootProc.pid}, ${chromeVersion})`);

      if (bootstrapConfig) {
        // Require explicit `ready` (including in-viewport chart confirmation when requested) + expected initial traffic.
        const deadline = Date.now() + 60_000;
        let setupReady = false;
        while (Date.now() < deadline) {
          const timedOut = forwarder.validityEvents.some((e) => e.kind === "ready_timeout");
          if (timedOut) {
            throw new Error(`Page failed to confirm expected route/chart (${args.scrollTarget || expectedHash})`);
          }
          const readyEv = [...forwarder.validityEvents].reverse().find((e) => e.kind === "ready");
          const readyOk =
            readyEv &&
            readyEv.hidden === false &&
            readyEv.hash === expectedHash &&
            (!args.scrollTarget || (readyEv.chartId === args.scrollTarget && readyEv.chartInViewport === true));
          const hasTraffic = forwarder.entries.some((e) =>
            args.overview
              ? e.status === 200 && e.isMiniStream
              : e.status === 200 && e.isMainStream && e.device === args.device && e.buckets === args.buckets,
          );
          if (readyOk && hasTraffic) {
            setupReady = true;
            break;
          }
          await new Promise((r) => setTimeout(r, 500));
        }
        if (!setupReady) {
          throw new Error(`Setup readiness timeout waiting for visible route ${expectedHash} and target ${args.scrollTarget || "content"}`);
        }

        const children = listChildProcesses(chromeRootProc.pid, childEnv);
        rendererCandidates = selectEligibleRenderers(children, chromeRootProc.pid);
        if (rendererCandidates.length === 0) {
          throw new Error("No eligible tab renderer child found under launched Chrome root");
        }
        rendererCandidates.sort((a, b) => b.rssMiB - a.rssMiB);
        if (rendererCandidates.length > 1) {
          console.warn(
            `WARNING: ${rendererCandidates.length} eligible renderers under root ${chromeRootProc.pid}: ${JSON.stringify(rendererCandidates.map((c) => ({ pid: c.pid, rssMiB: c.rssMiB })))}`,
          );
        }
        args.pid = rendererCandidates[0].pid;
        await new Promise((r) => setTimeout(r, 2000));
      } else {
        console.log("1. Log in normally in the opened window (do NOT open DevTools).");
        console.log("2. Navigate to target route/range and scroll CPU chart into view for hosts.");
        console.log("3. Open Chrome Task Manager (Window -> Task Manager) and enter the tab PID:");
        const rl = readline.createInterface({ input: process.stdin, output: process.stdout });
        const answer = await rl.question("Renderer PID: ");
        rl.close();
        args.pid = Number(answer.trim());
        rendererCandidates = selectEligibleRenderers(listChildProcesses(chromeRootProc.pid, childEnv), chromeRootProc.pid);
        taskManagerConfirmed = rendererCandidates.some((c) => c.pid === args.pid);
      }
    }

    if (!Number.isInteger(args.pid) || args.pid <= 0) {
      throw new Error(`Invalid renderer PID: ${args.pid}`);
    }

    const initialProc = readProcessInfo(args.pid, childEnv);
    if (!initialProc) throw new Error(`Process ${args.pid} not found`);
    if (!args.pid || (!diagnosticOnly && chromeRootProc && initialProc.ppid !== chromeRootProc.pid)) {
      throw new Error(`Renderer PID ${args.pid} is not a child of launched Chrome root ${chromeRootProc?.pid}`);
    }
    if (!isEligibleTabRendererCommand(initialProc.command)) {
      throw new Error(`PID ${args.pid} is not an eligible tab renderer process`);
    }

    const cdpDetected =
      hasForbiddenFlag(initialProc.command) ||
      (chromeRootProc ? hasForbiddenFlag(chromeRootProc.command) : false);
    if (cdpDetected) {
      throw new Error("Refusing instrumented Chrome process with debugging/tracing flags");
    }

    const startTs = Date.now();
    const startMono = process.hrtime.bigint();
    const totalSec = args.minutes * 60;
    const totalSlots = Math.ceil(totalSec / args.intervalSec);
    const samples = [];
    let monoWallDriftSleep = false;

    console.log(
      `Sampling locked renderer PID=${initialProc.pid} (started ${initialProc.startTime}, candidates=${rendererCandidates.length}) for ${args.minutes} min (${totalSlots + 1} scheduled slots @ ${args.intervalSec}s)`,
    );

    let slot = 0;
    while (slot <= totalSlots) {
      const deadlineMs = startTs + slot * args.intervalSec * 1000;
      const waitMs = deadlineMs - Date.now();
      if (waitMs > 0) {
        await new Promise((r) => setTimeout(r, waitMs));
      }

      const now = Date.now();
      const monoElapsedMs = Number(process.hrtime.bigint() - startMono) / 1e6;
      const wallElapsedMs = now - startTs;
      if (Math.abs(wallElapsedMs - monoElapsedMs) > 5_000) {
        monoWallDriftSleep = true;
      }

      const elapsedSec = Number(((now - startTs) / 1000).toFixed(2));
      const isFirst = samples.length === 0;
      const isLast = slot === totalSlots;
      const proc = readProcessInfo(args.pid, childEnv);
      const rootNow = chromeRootProc ? readProcessInfo(chromeRootProc.pid, childEnv) : null;
      const midProfileCheck = userDataDir
        ? verifyDisposableProfileClean(userDataDir, chromeRootProc?.pid ?? null, childEnv)
        : {
            clean: false,
            devToolsPortFilePresent: false,
            prefsClean: false,
            lsofChecked: false,
            debuggingListenerDetected: false,
          };

      let vm = null;
      if (proc) {
        try {
          vm = captureVmmap(
            args.pid,
            isFirst ? path.join(args.out, "vmmap-start.txt") : isLast ? path.join(args.out, "vmmap-end.txt") : null,
            childEnv,
          );
        } catch {}
      }
      const aux = proc ? readAuxProcesses(proc.ppid, childEnv) : { gpuMiB: null, networkMiB: null };
      const sample = {
        ts: new Date(now).toISOString(),
        elapsedSec,
        rendererPid: proc?.pid ?? null,
        rendererStartTime: proc?.startTime ?? null,
        rendererCommand: proc?.command ?? null,
        // Never substitute initial root identity if a live read fails!
        chromeRootPid: rootNow?.pid ?? null,
        chromeRootStartTime: rootNow?.startTime ?? null,
        chromeRootCommand: rootNow?.command ?? null,
        devToolsPortFilePresent: midProfileCheck.devToolsPortFilePresent,
        prefsClean: midProfileCheck.prefsClean,
        lsofChecked: midProfileCheck.lsofChecked,
        debuggingListenerDetected: midProfileCheck.debuggingListenerDetected,
        physFootprintMiB: vm?.physFootprintMiB ?? null,
        physPeakMiB: vm?.physPeakMiB ?? null,
        tag14MiB: vm?.tag14MiB ?? null,
        tag14Regions: vm?.tag14Regions ?? null,
        tag16MiB: vm?.tag16MiB ?? null,
        tag16Regions: vm?.tag16Regions ?? null,
        rendererRssMiB: proc?.rssMiB ?? null,
        gpuRssMiB: aux.gpuMiB,
        networkRssMiB: aux.networkMiB,
      };
      samples.push(sample);
      fs.appendFileSync(sampleLog, JSON.stringify(sample) + "\n");
      console.log(
        `slot=${slot}/${totalSlots} t=${elapsedSec}s fp=${sample.physFootprintMiB}MiB t14=${sample.tag14MiB}MiB/${sample.tag14Regions}r t16=${sample.tag16MiB}MiB rss=${sample.rendererRssMiB}MiB gpu=${sample.gpuRssMiB}MiB net=${sample.networkRssMiB}MiB`,
      );

      if (slot === totalSlots) break;
      // Advance to the next unmissed slot rather than firing rapid catch-up bursts into the same slot.
      slot += 1;
      while (slot < totalSlots && Date.now() > startTs + (slot + 1) * args.intervalSec * 1000) {
        slot += 1;
      }
    }

    const endTs = Date.now();
    const pmsetSleep = await checkMacOsSleepBetween(startTs, endTs, childEnv);
    const evalInput = buildEvaluationInput({
      diagnosticOnly,
      chromeRootProc,
      profileCheck,
      launchFlags,
      cdpDetected,
      pmsetSleep,
      monoWallDriftSleep,
      rendererCandidates,
      taskManagerConfirmed,
      samples,
      args,
      startTs,
      endTs,
      forwarderEntries: forwarder.entries,
      validityEvents: forwarder.validityEvents,
      expectedHash,
    });
    const evaluation = evaluateSoakRun(evalInput);

    const loginMode = bootstrapConfig ? "auto-forwarder-bootstrap" : "manual";
    const report = {
      chromeVersion,
      diagnosticOnly: evalInput.diagnosticOnly,
      loginMode,
      loginDisclosure:
        loginMode === "auto-forwarder-bootstrap"
          ? "Page was authenticated via forwarder test-only opaque session token (not manual UI login); real owner bearer remained confined to forwarder upstream GETs."
          : "Page was logged in manually by operator.",
      launchFlags: evalInput.launchFlags,
      chromeRootPid: evalInput.chromeRootPid,
      chromeRootStartTime: evalInput.chromeRootStartTime,
      profileCheck,
      rendererPid: initialProc.pid,
      rendererStartTime: initialProc.startTime,
      rendererCandidates: evalInput.rendererCandidates,
      taskManagerConfirmed,
      sleepCheck: {
        pmsetChecked: pmsetSleep.checked,
        pmsetEvents: pmsetSleep.sleepEvents,
        monoWallDriftSleep,
      },
      evaluation,
    };
    fs.writeFileSync(path.join(args.out, "summary.json"), JSON.stringify(report, null, 2) + "\n");
    console.log("SOAK RESULT:", JSON.stringify(evaluation, null, 2));
    if (!evaluation.pass) process.exitCode = 1;
  } finally {
    if (forwarder?.server) {
      try {
        forwarder.server.close();
      } catch {}
    }
    if (fixtureUpstream?.server) {
      try {
        fixtureUpstream.server.close();
      } catch {}
    }
    if (chromeChild) {
      try {
        chromeChild.kill("SIGTERM");
      } catch {}
    }
    if (userDataDir) {
      try {
        await new Promise((r) => setTimeout(r, 800));
        fs.rmSync(userDataDir, { recursive: true, force: true });
      } catch {}
    }
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  main().catch((err) => {
    console.error(err.message);
    process.exitCode = 1;
  });
}
