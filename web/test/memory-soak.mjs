#!/usr/bin/env node
// CDP-free macOS external memory soak sampler & GET-only loopback forwarder (Penatia #4).
//
// Zero Playwright, zero DevTools, zero CDP flags/connections, zero bundle instrumentation.
// Visibility, reload, and route/range checks are derived strictly from the GET-only forwarder log.
//
// Usage:
//   node web/test/memory-soak.mjs \
//     --upstream http://127.0.0.1:18080 \
//     --out /tmp/penatia-soak-24h \
//     --minutes 60 \
//     --device 5 \
//     --buckets 240 \
//     [--overnight] \
//     [--pid <renderer_pid>]   # optional; if omitted, launches clean headed Incognito Chrome and prompts for Task Manager PID

import { execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import readline from "node:readline/promises";
import { evaluateSoakRun, parseVmmapSummary } from "./memory-soak-assert.mjs";

function parseArgs(argv) {
  const args = {
    upstream: "http://127.0.0.1:18080",
    out: path.join(os.tmpdir(), `penatia-soak-${Date.now()}`),
    minutes: 60,
    intervalSec: 30,
    device: 5,
    buckets: 240,
    overview: false,
    overnight: false,
    pid: null,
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
    else if (k === "--overview") args.overview = true;
    else if (k === "--overnight") args.overnight = true;
    else if (k === "--pid") args.pid = Number(argv[++i]);
    else if (k === "--chrome") args.chrome = argv[++i];
    else throw new Error(`Unknown option: ${k}`);
  }
  return args;
}

function startGetOnlyForwarder(upstreamBase, logPath) {
  const upstream = new URL(upstreamBase);
  const entries = [];
  const server = http.createServer((req, res) => {
    if (req.method !== "GET" && req.method !== "HEAD") {
      res.writeHead(405, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ error: "GET-only soak forwarder" }));
      return;
    }
    const url = new URL(req.url || "/", `http://${upstream.host}`);
    const proxyHeaders = { ...req.headers, host: upstream.host };
    const proxyReq = http.request(
      {
        hostname: upstream.hostname,
        port: upstream.port || 80,
        path: url.pathname + url.search,
        method: req.method,
        headers: proxyHeaders,
      },
      (proxyRes) => {
        let decodedBytes = 0;
        res.writeHead(proxyRes.statusCode || 502, proxyRes.headers);
        proxyRes.on("data", (chunk) => {
          decodedBytes += chunk.length;
          res.write(chunk);
        });
        proxyRes.on("end", () => {
          res.end();
          const deviceMatch = /^\/api\/v1\/devices\/(\d+)\/telemetry$/.exec(url.pathname);
          const entry = {
            ts: Date.now(),
            status: proxyRes.statusCode || 0,
            decodedBytes,
            pathname: url.pathname,
            device: deviceMatch ? Number(deviceMatch[1]) : null,
            buckets: url.searchParams.has("buckets") ? Number(url.searchParams.get("buckets")) : null,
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
      resolve({ server, port: addr.port, entries });
    });
  });
}

function readProcessInfo(pid) {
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
}

function readAuxProcesses(chromeRootPid) {
  const out = execFileSync("ps", ["-axo", "pid=,ppid=,rss=,command="], {
    encoding: "utf8",
    maxBuffer: 8 * 1024 * 1024,
  });
  let gpuMiB = 0;
  let networkMiB = 0;
  for (const line of out.trim().split("\n")) {
    const m = /^\s*(\d+)\s+(\d+)\s+(\d+)\s+(.*)$/.exec(line);
    if (!m) continue;
    const ppid = Number(m[2]);
    if (ppid !== chromeRootPid) continue;
    const cmd = m[4];
    const mib = Number(m[3]) / 1024;
    if (cmd.includes("--type=gpu-process")) gpuMiB += mib;
    if (cmd.includes("--utility-sub-type=network.mojom.NetworkService")) networkMiB += mib;
  }
  return { gpuMiB: Number(gpuMiB.toFixed(2)), networkMiB: Number(networkMiB.toFixed(2)) };
}

function captureVmmap(pid, dumpFile = null) {
  const raw = execFileSync("vmmap", ["-summary", String(pid)], {
    encoding: "utf8",
    maxBuffer: 4 * 1024 * 1024,
  });
  if (dumpFile) fs.writeFileSync(dumpFile, raw);
  return parseVmmapSummary(raw);
}

async function main() {
  const args = parseArgs(process.argv);
  fs.mkdirSync(args.out, { recursive: true });
  const forwarderLog = path.join(args.out, "forwarder.jsonl");
  const sampleLog = path.join(args.out, "samples.jsonl");
  fs.writeFileSync(forwarderLog, "");
  fs.writeFileSync(sampleLog, "");

  const forwarder = await startGetOnlyForwarder(args.upstream, forwarderLog);
  const url = `http://127.0.0.1:${forwarder.port}/`;
  console.log(`GET-only forwarder listening on ${url} -> ${args.upstream}`);

  let chromeChild = null;
  let userDataDir = null;
  let launchFlags = [];
  let chromeVersion = "unknown";

  try {
    chromeVersion = execFileSync(args.chrome, ["--version"], { encoding: "utf8" }).trim();
  } catch {}

  if (!args.pid) {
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
    console.log(`Launched clean headed Incognito Chrome (root PID=${chromeChild.pid}, ${chromeVersion})`);
    console.log("1. Log in normally in the opened window (do NOT open DevTools).");
    console.log("2. Navigate to target route/range and scroll CPU chart into view for hosts.");
    console.log("3. Open Chrome Task Manager (Shift+Esc or Window -> Task Manager) and enter the tab PID:");
    const rl = readline.createInterface({ input: process.stdin, output: process.stdout });
    const answer = await rl.question("Renderer PID: ");
    rl.close();
    args.pid = Number(answer.trim());
  }

  if (!Number.isInteger(args.pid) || args.pid <= 0) {
    throw new Error(`Invalid renderer PID: ${args.pid}`);
  }

  const initialProc = readProcessInfo(args.pid);
  if (!initialProc) throw new Error(`Process ${args.pid} not found`);

  // Refuse instrumented Chrome processes unconditionally.
  const cdpDetected = /--remote-debugging-(port|pipe)|--auto-open-devtools-for-tabs|--enable-tracing/.test(
    initialProc.command,
  );
  if (cdpDetected) {
    throw new Error("Refusing instrumented Chrome process with debugging/tracing flags");
  }

  const samples = [];
  const startTs = Date.now();
  const totalSec = args.minutes * 60;
  console.log(
    `Sampling locked renderer PID=${initialProc.pid} (started ${initialProc.startTime}) for ${args.minutes} min every ${args.intervalSec}s`,
  );

  let first = true;
  while (true) {
    const now = Date.now();
    const elapsedSec = Math.round((now - startTs) / 1000);
    const isLast = elapsedSec >= totalSec;
    const proc = readProcessInfo(args.pid);
    let vm = null;
    if (proc) {
      try {
        vm = captureVmmap(
          args.pid,
          first ? path.join(args.out, "vmmap-start.txt") : isLast ? path.join(args.out, "vmmap-end.txt") : null,
        );
      } catch {}
    }
    first = false;
    const aux = proc ? readAuxProcesses(proc.ppid) : { gpuMiB: null, networkMiB: null };
    const sample = {
      ts: new Date(now).toISOString(),
      elapsedSec,
      rendererPid: proc?.pid ?? null,
      rendererStartTime: proc?.startTime ?? null,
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
      `t=${elapsedSec}s fp=${sample.physFootprintMiB}MiB t14=${sample.tag14MiB}MiB/${sample.tag14Regions}r t16=${sample.tag16MiB}MiB rss=${sample.rendererRssMiB}MiB gpu=${sample.gpuRssMiB}MiB net=${sample.networkRssMiB}MiB`,
    );
    if (isLast) break;
    await new Promise((r) => setTimeout(r, args.intervalSec * 1000));
  }

  const evaluation = evaluateSoakRun({
    launchFlags: launchFlags.map((f) => (f.startsWith("--user-data-dir=") ? "--user-data-dir=<disposable>" : f)),
    cdpDetected,
    samples,
    expectedMinutes: args.minutes,
    overnight: args.overnight,
    startTs,
    endTs: Date.now(),
    forwarderEntries: forwarder.entries,
    expectedDevice: args.overview ? undefined : args.device,
    expectedRangeBuckets: args.overview ? undefined : args.buckets,
    isOverview: args.overview,
  });

  const report = {
    chromeVersion,
    launchFlags: launchFlags.map((f) => (f.startsWith("--user-data-dir=") ? "--user-data-dir=<disposable>" : f)),
    rendererPid: initialProc.pid,
    rendererStartTime: initialProc.startTime,
    evaluation,
  };
  fs.writeFileSync(path.join(args.out, "summary.json"), JSON.stringify(report, null, 2) + "\n");
  console.log("SOAK RESULT:", JSON.stringify(evaluation, null, 2));

  forwarder.server.close();
  if (chromeChild) {
    try {
      chromeChild.kill("SIGTERM");
    } catch {}
  }
  if (userDataDir) {
    setTimeout(() => {
      try {
        fs.rmSync(userDataDir, { recursive: true, force: true });
      } catch {}
    }, 1000);
  }
  if (!evaluation.pass) process.exitCode = 1;
}

main().catch((err) => {
  console.error(err.message);
  process.exitCode = 1;
});
