#!/usr/bin/env node
// CDP-free macOS external memory soak sampler & GET-only loopback forwarder (Penatia #4).
//
// Zero Playwright, zero DevTools, zero CDP flags/connections, zero shipped bundle instrumentation.
// Test-only visibility/navigation/reload beacon lives strictly inside this forwarder's HTML response
// (never in web/src or web/dist). Arbitrary --pid runs are marked diagnostic-only.
//
// Usage:
//   node web/test/memory-soak.mjs \
//     --upstream http://127.0.0.1:18080 \
//     --out /tmp/penatia-soak-24h \
//     --minutes 60 \
//     --device 5 \
//     --buckets 240 \
//     [--range 24h] \
//     [--overview] \
//     [--overnight] \
//     [--auto-token-env PENATIA_OWNER_TOKEN] \
//     [--scroll-target chart-cpu] \
//     [--pid <renderer_pid>]   # diagnostic only; fails acceptance

import { execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import readline from "node:readline/promises";
import zlib from "node:zlib";
import { FORBIDDEN_FLAGS, evaluateSoakRun, parseVmmapSummary } from "./memory-soak-assert.mjs";

function parseArgs(argv) {
  const args = {
    upstream: "http://127.0.0.1:18080",
    out: path.join(os.tmpdir(), `penatia-soak-${Date.now()}`),
    minutes: 60,
    intervalSec: 30,
    device: 5,
    buckets: 240,
    rangeKey: null,
    overview: false,
    overnight: false,
    pid: null,
    autoTokenEnv: null,
    scrollTarget: null,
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
    else if (k === "--chrome") args.chrome = argv[++i];
    else throw new Error(`Unknown option: ${k}`);
  }
  if (!args.rangeKey && !args.overview) {
    const map = { 90: "15m", 120: "1h", 180: "6h", 240: "24h" };
    args.rangeKey = map[args.buckets] ?? "24h";
  }
  return args;
}

function decompressBuffer(buf, encoding) {
  const enc = (encoding || "identity").toLowerCase().trim();
  if (enc === "gzip") return zlib.gunzipSync(buf);
  if (enc === "deflate") return zlib.inflateSync(buf);
  if (enc === "br") return zlib.brotliDecompressSync(buf);
  return buf;
}

function makeForwarderInjectedScript({ autoBootstrap, scrollTarget }) {
  // Test-only visibility/navigation/reload logger injected strictly by the soak forwarder
  // (NEVER in web/src or web/dist). Strictly GET-only beacons, zero tokens or bodies logged.
  return `<script>(function(){
    var send = function(kind){
      try {
        var q = "/__soak_event?kind=" + encodeURIComponent(kind)
          + "&hidden=" + (document.hidden ? "1" : "0")
          + "&hash=" + encodeURIComponent(location.hash || "#/");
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
      ${
        scrollTarget
          ? `var tries = 0; var iv = setInterval(function(){
              tries++;
              var el = document.getElementById(${JSON.stringify(scrollTarget)});
              if (el) { el.scrollIntoView({ behavior: "instant", block: "start" }); clearInterval(iv); send("ready"); }
              else if (tries > 120) { clearInterval(iv); send("ready"); }
            }, 250);`
          : `setTimeout(function(){ send("ready"); }, 500);`
      }
    });
  })();</script>`;
}

function startGetOnlyForwarder(upstreamBase, logPath, validityPath, opts = {}) {
  const upstream = new URL(upstreamBase);
  const entries = [];
  const validityEvents = [];
  let bootstrapUsed = false;
  const injectedTag = makeForwarderInjectedScript({
    autoBootstrap: Boolean(opts.bootstrapPayload),
    scrollTarget: opts.scrollTarget || null,
  });

  const server = http.createServer((req, res) => {
    if (req.method !== "GET" && req.method !== "HEAD") {
      res.writeHead(405, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ error: "GET-only soak forwarder" }));
      return;
    }
    const url = new URL(req.url || "/", `http://${upstream.host}`);

    // One-time test-only bootstrap (in-memory only, never logged).
    if (url.pathname === "/__soak_bootstrap") {
      if (!opts.bootstrapPayload || bootstrapUsed) {
        res.writeHead(404, { "Content-Type": "application/json", "Cache-Control": "no-store" });
        res.end("{}");
        return;
      }
      bootstrapUsed = true;
      res.writeHead(200, { "Content-Type": "application/json", "Cache-Control": "no-store" });
      res.end(JSON.stringify(opts.bootstrapPayload));
      return;
    }

    // Test-only visibility/navigation/reload beacon (sanitized: kind, hidden, hash, ts only).
    if (url.pathname === "/__soak_event") {
      const ev = {
        ts: Date.now(),
        kind: url.searchParams.get("kind") || "unknown",
        hidden: url.searchParams.get("hidden") === "1",
        hash: url.searchParams.get("hash") || "#/",
      };
      validityEvents.push(ev);
      fs.appendFileSync(validityPath, JSON.stringify(ev) + "\n");
      res.writeHead(204, { "Cache-Control": "no-store" });
      res.end();
      return;
    }

    const proxyHeaders = { ...req.headers, host: upstream.host, "accept-encoding": "identity" };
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
          const isMainStream = Boolean(deviceMatch) && !isCpuStream && !isMiniStream;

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
            isMainStream: deviceMatch ? isMainStream : null,
            format: url.searchParams.get("format"),
          };
          entries.push(entry);
          fs.appendFileSync(logPath, JSON.stringify(entry) + "\n");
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
      resolve({ server, port: addr.port, entries, validityEvents });
    });
  });
}

function readProcessInfo(pid) {
  try {
    const out = execFileSync("ps", ["-o", "pid=,ppid=,rss=,lstart=,command=", "-p", String(pid)], {
      encoding: "utf8",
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

function listChildProcesses(rootPid) {
  const out = execFileSync("ps", ["-axo", "pid=,ppid=,rss=,lstart=,command="], {
    encoding: "utf8",
    maxBuffer: 8 * 1024 * 1024,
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

function readAuxProcesses(chromeRootPid) {
  let gpuMiB = 0;
  let networkMiB = 0;
  for (const proc of listChildProcesses(chromeRootPid)) {
    if (proc.command.includes("--type=gpu-process")) gpuMiB += proc.rssMiB;
    if (proc.command.includes("--utility-sub-type=network.mojom.NetworkService")) networkMiB += proc.rssMiB;
  }
  return { gpuMiB: Number(gpuMiB.toFixed(2)), networkMiB: Number(networkMiB.toFixed(2)) };
}

async function checkMacOsSleepBetween(startTs, endTs) {
  return await new Promise((resolve) => {
    const events = [];
    let settled = false;
    const finish = (checked) => {
      if (settled) return;
      settled = true;
      resolve({ checked, sleepEvents: events });
    };
    try {
      const child = spawn("/usr/bin/pmset", ["-g", "log"], { stdio: ["ignore", "pipe", "ignore"] });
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

function captureVmmap(pid, dumpFile = null) {
  const raw = execFileSync("vmmap", ["-summary", String(pid)], {
    encoding: "utf8",
    maxBuffer: 4 * 1024 * 1024,
  });
  if (dumpFile) fs.writeFileSync(dumpFile, raw);
  return parseVmmapSummary(raw);
}

function hasForbiddenFlag(cmd) {
  return FORBIDDEN_FLAGS.some((f) => typeof cmd === "string" && cmd.includes(f));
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
  let bootstrapPayload = null;
  if (args.autoTokenEnv) {
    const token = process.env[args.autoTokenEnv];
    if (!token) throw new Error(`Environment variable ${args.autoTokenEnv} is not set`);
    bootstrapPayload = {
      token,
      hash: expectedHash,
      rangeStorageKey: args.overview ? null : `penatia.range.${args.device}`,
      rangeKey: args.overview ? null : args.rangeKey,
    };
  }

  let forwarder = null;
  let chromeChild = null;
  let userDataDir = null;

  try {
    forwarder = await startGetOnlyForwarder(args.upstream, forwarderLog, validityLog, {
      bootstrapPayload,
      scrollTarget: args.scrollTarget,
    });
    const url = `http://127.0.0.1:${forwarder.port}/${expectedHash}`;
    console.log(`GET-only forwarder listening on http://127.0.0.1:${forwarder.port}/ -> ${args.upstream}`);

    let launchFlags = [];
    let chromeVersion = "unknown";
    let chromeRootProc = null;
    let chromeSettingsVerified = false;
    const diagnosticOnly = Boolean(args.pid);

    try {
      chromeVersion = execFileSync(args.chrome, ["--version"], { encoding: "utf8" }).trim();
    } catch {}

    if (diagnosticOnly) {
      console.warn("WARNING: --pid mode is diagnostic only and will fail acceptance.");
    } else {
      userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), "penatia-clean-profile-"));
      launchFlags = [
        "--incognito",
        `--user-data-dir=${userDataDir}`,
        "--disable-extensions",
        "--no-first-run",
        "--no-default-browser-check",
        "--window-size=1440,900",
        url,
      ];
      chromeChild = spawn(args.chrome, launchFlags, { stdio: "ignore" });
      await new Promise((r) => setTimeout(r, 1500));
      chromeRootProc = readProcessInfo(chromeChild.pid);
      if (!chromeRootProc) throw new Error(`Launched Chrome root PID=${chromeChild.pid} exited early`);
      if (hasForbiddenFlag(chromeRootProc.command)) {
        throw new Error("Refusing instrumented Chrome root process");
      }
      chromeSettingsVerified = true;
      console.log(`Launched clean headed Incognito Chrome (root PID=${chromeRootProc.pid}, ${chromeVersion})`);

      if (bootstrapPayload) {
        // Wait until the tab signals ready AND has issued at least one telemetry/devices request.
        const deadline = Date.now() + 60_000;
        while (Date.now() < deadline) {
          const ready = forwarder.validityEvents.some((e) => e.kind === "ready" || e.kind === "load");
          const hasTraffic = forwarder.entries.some((e) =>
            args.overview
              ? e.status === 200 && e.isMiniStream
              : e.status === 200 && e.isMainStream && e.device === args.device && e.buckets === args.buckets,
          );
          if (ready && hasTraffic) break;
          await new Promise((r) => setTimeout(r, 500));
        }
        // Identify the actual tab renderer process owned by our launched Chrome root!
        const renderers = listChildProcesses(chromeRootProc.pid).filter(
          (p) =>
            p.command.includes("--type=renderer") &&
            !p.command.includes("--top-chrome-webui") &&
            !p.command.includes("--extension-process") &&
            !p.command.includes("--instant-process"),
        );
        if (renderers.length === 0) throw new Error("No renderer child found under launched Chrome root");
        // Pick the active highest-RSS renderer tab under our disposable root (Incognito single-tab).
        renderers.sort((a, b) => b.rssMiB - a.rssMiB);
        args.pid = renderers[0].pid;
        // Wait 2 s after initial setup load so measurement window starts strictly after setup traffic.
        await new Promise((r) => setTimeout(r, 2000));
      } else {
        console.log("1. Log in normally in the opened window (do NOT open DevTools).");
        console.log("2. Navigate to target route/range and scroll CPU chart into view for hosts.");
        console.log("3. Open Chrome Task Manager (Window -> Task Manager) and enter the tab PID:");
        const rl = readline.createInterface({ input: process.stdin, output: process.stdout });
        const answer = await rl.question("Renderer PID: ");
        rl.close();
        args.pid = Number(answer.trim());
      }
    }

    if (!Number.isInteger(args.pid) || args.pid <= 0) {
      throw new Error(`Invalid renderer PID: ${args.pid}`);
    }

    const initialProc = readProcessInfo(args.pid);
    if (!initialProc) throw new Error(`Process ${args.pid} not found`);
    if (!diagnosticOnly && chromeRootProc && initialProc.ppid !== chromeRootProc.pid) {
      throw new Error(`Renderer PID ${args.pid} is not a child of launched Chrome root ${chromeRootProc.pid}`);
    }

    const cdpDetected =
      hasForbiddenFlag(initialProc.command) ||
      (chromeRootProc ? hasForbiddenFlag(chromeRootProc.command) : false);
    if (cdpDetected) {
      throw new Error("Refusing instrumented Chrome process with debugging/tracing flags");
    }

    // Record an explicit visible state checkpoint at measurement start if ready event already fired.
    const startTs = Date.now();
    const startMono = process.hrtime.bigint();
    const totalSec = args.minutes * 60;
    const totalSlots = Math.ceil(totalSec / args.intervalSec);
    const samples = [];
    let monoWallDriftSleep = false;

    console.log(
      `Sampling locked renderer PID=${initialProc.pid} (started ${initialProc.startTime}) for ${args.minutes} min (${totalSlots + 1} scheduled slots @ ${args.intervalSec}s)`,
    );

    for (let slot = 0; slot <= totalSlots; slot++) {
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
      const isFirst = slot === 0;
      const isLast = slot === totalSlots;
      const proc = readProcessInfo(args.pid);
      const rootNow = chromeRootProc ? readProcessInfo(chromeRootProc.pid) : null;

      let vm = null;
      if (proc) {
        try {
          vm = captureVmmap(
            args.pid,
            isFirst ? path.join(args.out, "vmmap-start.txt") : isLast ? path.join(args.out, "vmmap-end.txt") : null,
          );
        } catch {}
      }
      const aux = proc ? readAuxProcesses(proc.ppid) : { gpuMiB: null, networkMiB: null };
      const sample = {
        ts: new Date(now).toISOString(),
        elapsedSec,
        rendererPid: proc?.pid ?? null,
        rendererStartTime: proc?.startTime ?? null,
        rendererCommand: proc?.command ?? null,
        chromeRootPid: rootNow?.pid ?? chromeRootProc?.pid ?? null,
        chromeRootStartTime: rootNow?.startTime ?? chromeRootProc?.startTime ?? null,
        chromeRootCommand: rootNow?.command ?? null,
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
    }

    const endTs = Date.now();
    const pmsetSleep = await checkMacOsSleepBetween(startTs, endTs);
    const sleepDetected = monoWallDriftSleep || pmsetSleep.sleepEvents.length > 0;

    const sanitizedFlags = launchFlags.map((f) =>
      f.startsWith("--user-data-dir=") ? "--user-data-dir=<disposable>" : f,
    );
    const evaluation = evaluateSoakRun({
      diagnosticOnly,
      chromeRootPid: chromeRootProc?.pid ?? null,
      chromeRootStartTime: chromeRootProc?.startTime ?? null,
      chromeRootCommand: chromeRootProc?.command ?? null,
      chromeSettingsVerified,
      launchFlags: sanitizedFlags,
      cdpDetected,
      sleepCheckPresent: true,
      sleepDetected,
      samples,
      expectedMinutes: args.minutes,
      intervalSec: args.intervalSec,
      overnight: args.overnight,
      startTs,
      endTs,
      forwarderEntries: forwarder.entries,
      visibilityEvents: forwarder.validityEvents,
      expectedHash,
      expectedDevice: args.overview ? undefined : args.device,
      expectedRangeBuckets: args.overview ? undefined : args.buckets,
      isOverview: args.overview,
    });

    const report = {
      chromeVersion,
      diagnosticOnly,
      launchFlags: sanitizedFlags,
      chromeRootPid: chromeRootProc?.pid ?? null,
      chromeRootStartTime: chromeRootProc?.startTime ?? null,
      rendererPid: initialProc.pid,
      rendererStartTime: initialProc.startTime,
      sleepCheck: {
        checked: true,
        monoWallDriftSleep,
        pmsetChecked: pmsetSleep.checked,
        pmsetEvents: pmsetSleep.sleepEvents,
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

main().catch((err) => {
  console.error(err.message);
  process.exitCode = 1;
});
