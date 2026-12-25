// Pure evaluator and unit-testable acceptance assertion for CDP-free macOS memory soaks (Penatia #4).

export const ACCEPTANCE_INTERVAL_SEC = 30;

export const FORBIDDEN_FLAGS = [
  "--remote-debugging-port",
  "--remote-debugging-pipe",
  "--auto-open-devtools-for-tabs",
  "--enable-tracing",
  "--inspect",
  "--remote-allow-origins",
];

/** Convert a vmmap size string (e.g. "92.7M", "1.2G", "512K", "4096") to MiB. */
export function parseVmmapSizeMiB(raw) {
  if (typeof raw !== "string") return null;
  const m = /^\s*([\d.]+)\s*([KMGT]?)\s*$/i.exec(raw);
  if (!m) return null;
  const n = Number(m[1]);
  if (!Number.isFinite(n)) return null;
  const unit = m[2].toUpperCase();
  if (unit === "K") return n / 1024;
  if (unit === "M") return n;
  if (unit === "G") return n * 1024;
  if (unit === "T") return n * 1024 * 1024;
  return n / (1024 * 1024);
}

/** Parse `vmmap -summary <pid>` text into MiB metrics and region counts. */
export function parseVmmapSummary(text) {
  const fp = /Physical footprint:\s+([\d.]+[KMGT]?)/i.exec(text);
  const peak = /Physical footprint \(peak\):\s+([\d.]+[KMGT]?)/i.exec(text);
  const tag14 =
    /App-Specific Tag 14\s+[\d.]+[KMGT]?\s+([\d.]+[KMGT]?)\s+([\d.]+[KMGT]?)\s+([\d.]+[KMGT]?)\s+[\d.]+[KMGT]?\s+[\d.]+[KMGT]?\s+[\d.]+[KMGT]?\s+(\d+)/.exec(
      text,
    );
  const tag16 =
    /App-Specific Tag 16\s+[\d.]+[KMGT]?\s+([\d.]+[KMGT]?)\s+([\d.]+[KMGT]?)\s+([\d.]+[KMGT]?)\s+[\d.]+[KMGT]?\s+[\d.]+[KMGT]?\s+[\d.]+[KMGT]?\s+(\d+)/.exec(
      text,
    );
  return {
    physFootprintMiB: fp ? parseVmmapSizeMiB(fp[1]) : null,
    physPeakMiB: peak ? parseVmmapSizeMiB(peak[1]) : null,
    tag14MiB: tag14 ? parseVmmapSizeMiB(tag14[2]) + parseVmmapSizeMiB(tag14[3]) : null,
    tag14Regions: tag14 ? Number(tag14[4]) : null,
    tag16MiB: tag16 ? parseVmmapSizeMiB(tag16[2]) + parseVmmapSizeMiB(tag16[3]) : null,
    tag16Regions: tag16 ? Number(tag16[4]) : null,
  };
}

/** Ordinary least squares slope of y against x. Returns NaN when underdetermined. */
export function olsSlope(points) {
  let n = 0;
  let sx = 0;
  let sy = 0;
  let sxx = 0;
  let sxy = 0;
  for (const [x, y] of points) {
    if (!Number.isFinite(x) || !Number.isFinite(y)) return Number.NaN;
    n++;
    sx += x;
    sy += y;
    sxx += x * x;
    sxy += x * y;
  }
  const denom = n * sxx - sx * sx;
  if (n < 2 || denom === 0) return Number.NaN;
  return (n * sxy - sx * sy) / denom;
}

export function median(values) {
  const valid = values.filter((v) => Number.isFinite(v)).sort((a, b) => a - b);
  if (valid.length === 0) return Number.NaN;
  const mid = Math.floor(valid.length / 2);
  return valid.length % 2 === 1 ? valid[mid] : (valid[mid - 1] + valid[mid]) / 2;
}

export function expectedBucketMsFor(rangeBuckets) {
  if (rangeBuckets === 90) return 10_000;
  if (rangeBuckets === 120) return 30_000;
  if (rangeBuckets === 180) return 120_000;
  if (rangeBuckets === 240) return 360_000;
  return null;
}

function hasForbiddenFlagInText(text) {
  if (typeof text !== "string") return null;
  for (const bad of FORBIDDEN_FLAGS) {
    if (text.includes(bad)) return bad;
  }
  return null;
}

/** Validate that a sampled command line belongs to an eligible page tab renderer (not GPU/utility/extension/webui). */
export function isEligibleTabRendererCommand(cmd) {
  if (typeof cmd !== "string") return false;
  if (!cmd.includes("--type=renderer")) return false;
  if (
    cmd.includes("--type=gpu-process") ||
    cmd.includes("--type=utility") ||
    cmd.includes("--top-chrome-webui") ||
    cmd.includes("--extension-process") ||
    cmd.includes("--instant-process") ||
    cmd.includes("--utility-sub-type=")
  ) {
    return false;
  }
  return true;
}

function classifyTelemetryEntry(e) {
  const hasBounds =
    Number.isFinite(e.from) &&
    Number.isFinite(e.to) &&
    e.to > e.from &&
    Number.isInteger(e.buckets) &&
    e.buckets >= 1;
  const bucketMs = hasBounds ? (e.to - e.from) / e.buckets : null;
  const isCpu =
    e.isCpuStream === true ||
    (hasBounds && e.buckets === 30 && e.to - e.from === 300_000 && e.capCount === 1 && e.hasCpu === true);
  const isMini =
    !isCpu &&
    (e.isMiniStream === true ||
      (hasBounds &&
        Math.abs(bucketMs - 60_000) < 1 &&
        (e.buckets === 60 || e.buckets === 2) &&
        (e.capCount === undefined || e.capCount <= 4)));
  const isMain = !isCpu && !isMini;
  return { hasBounds, bucketMs, isCpu, isMini, isMain };
}

/**
 * Verify visibility, navigation, chart-in-viewport confirmation, and reload integrity
 * from the forwarder's test-only validity event log (never bundled in shipped app assets).
 */
export function analyzeValidityLog(events, { startTs, endTs, expectedHash, expectedScrollTarget = null }) {
  const failures = [];
  if (!Array.isArray(events) || events.length === 0) {
    failures.push("missing visibility/navigation validity log");
    return { failures, eventCount: 0, chartConfirmed: false };
  }

  // Must prove the page emitted an explicit `ready` confirmation (not merely `load`) on the
  // expected visible route before sampling began.
  const preReady = events.filter(
    (e) => Number.isFinite(e.ts) && e.ts <= startTs + 1000 && e.kind === "ready",
  );
  const lastReady = preReady.length > 0 ? preReady[preReady.length - 1] : null;
  let chartConfirmed = false;
  if (!lastReady) {
    failures.push("missing explicit ready confirmation on visible route before sampling start");
  } else {
    if (lastReady.hidden === true) {
      failures.push("tab was hidden at ready confirmation");
    }
    if (expectedHash && lastReady.hash !== expectedHash) {
      failures.push(`wrong initial route hash (${lastReady.hash} !== ${expectedHash})`);
    }
    if (expectedScrollTarget) {
      const okTarget =
        lastReady.chartId === expectedScrollTarget && lastReady.chartInViewport === true;
      if (!okTarget) {
        failures.push(
          `requested chart target ${expectedScrollTarget} was not confirmed in viewport (chartId=${String(lastReady.chartId)}, inViewport=${String(lastReady.chartInViewport)})`,
        );
      } else {
        chartConfirmed = true;
      }
    } else {
      chartConfirmed = lastReady.chartInViewport === true;
    }
  }

  // Also ensure the most recent pre-start event wasn't a hide or navigation away.
  const preAll = events.filter((e) => Number.isFinite(e.ts) && e.ts <= startTs + 1000);
  const lastPre = preAll.length > 0 ? preAll[preAll.length - 1] : null;
  if (lastPre && (lastPre.hidden === true || lastPre.kind === "hidden" || lastPre.kind === "ready_timeout")) {
    failures.push(`invalid state at sampling start (${lastPre.kind})`);
  }

  // During (startTs, endTs] — including the first 15 s — ANY hide, reload, unload, or route change fails!
  const inRun = events.filter((e) => Number.isFinite(e.ts) && e.ts > startTs && e.ts <= endTs);
  for (const ev of inRun) {
    if (ev.hidden === true || ev.kind === "hidden") {
      failures.push(`tab lost visibility at ${new Date(ev.ts).toISOString()}`);
      break;
    }
    if (ev.kind === "load" || ev.kind === "pagehide" || ev.kind === "beforeunload") {
      failures.push(`page reload/unload (${ev.kind}) detected at ${new Date(ev.ts).toISOString()}`);
      break;
    }
    if (ev.kind === "hashchange" || (expectedHash && ev.hash && ev.hash !== expectedHash)) {
      failures.push(`route navigation detected (${ev.hash}) at ${new Date(ev.ts).toISOString()}`);
      break;
    }
  }

  return { failures, eventCount: events.length, chartConfirmed };
}

/**
 * Derive reload, route/range correctness, decoded traffic volume, and per-minute workload
 * strictly from the loopback forwarder log (excluding setup entries before `startTs`).
 */
export function analyzeForwarderLog(
  entries,
  { startTs, endTs, expectedDevice, expectedRangeBuckets, expectedBucketMs, isOverview = false },
) {
  const failures = [];
  if (!Array.isArray(entries)) {
    failures.push("missing forwarder traffic log");
    return {
      failures,
      telemetryCount: 0,
      mainCount: 0,
      mainFullCount: 0,
      miniCount: 0,
      miniFullCount: 0,
      cpuCount: 0,
      totalTelemetryBytes: 0,
      mainTelemetryBytes: 0,
      reloadCount: 0,
      emptyMinutes: [],
    };
  }

  const inRun = entries.filter((e) => Number.isFinite(e.ts) && e.ts >= startTs && e.ts <= endTs);

  // ANY document fetch during [startTs, endTs] — including the first 15 s — is a reload!
  const reloads = inRun.filter((e) => e.pathname === "/" || e.pathname === "/index.html");
  if (reloads.length > 0) {
    failures.push(`reload detected (${reloads.length} document fetch(es) during measurement window)`);
  }

  const telEntries = inRun.filter(
    (e) => e.status === 200 && typeof e.pathname === "string" && e.pathname.endsWith("/telemetry"),
  );
  const devicePolls = inRun.filter((e) => e.status === 200 && e.pathname === "/api/v1/devices");

  const classified = [];
  let badTelemetryQuery = false;
  for (const e of telEntries) {
    const c = classifyTelemetryEntry(e);
    if (!c.hasBounds || !Number.isFinite(e.decodedBytes) || e.decodedBytes < 0) {
      badTelemetryQuery = true;
    }
    classified.push({ entry: e, ...c });
  }
  if (badTelemetryQuery) {
    failures.push("forwarder log missing required telemetry bounds/buckets/decodedBytes");
  }

  const mainEntries = classified.filter((x) => x.isMain);
  const miniEntries = classified.filter((x) => x.isMini);
  const cpuEntries = classified.filter((x) => x.isCpu);

  const totalCompleteMinutes = Math.floor((endTs - startTs) / 60_000);
  const expectedInRunFulls = Math.max(1, Math.floor((endTs - startTs) / 300_000) - 1);
  const emptyMinutes = [];
  let mainFullCount = 0;
  let miniFullCount = 0;

  if (!isOverview) {
    const targetBucketMs = expectedBucketMs ?? expectedBucketMsFor(expectedRangeBuckets);
    if (expectedDevice === undefined || expectedRangeBuckets === undefined || !targetBucketMs) {
      failures.push("detail acceptance run requires expectedDevice and expectedRangeBuckets");
    } else {
      const allowedBuckets = new Set([expectedRangeBuckets, 2]);
      if (expectedRangeBuckets === 90) allowedBuckets.add(3);

      const wrongMain = mainEntries.find(
        ({ entry, bucketMs }) =>
          entry.device !== expectedDevice ||
          bucketMs === null ||
          Math.abs(bucketMs - targetBucketMs) > 1 ||
          !allowedBuckets.has(entry.buckets),
      );
      if (wrongMain) {
        failures.push(
          `wrong route or bucket width on main telemetry: device=${wrongMain.entry.device} buckets=${wrongMain.entry.buckets} bucketMs=${wrongMain.bucketMs}`,
        );
      }

      mainFullCount = mainEntries.filter(
        ({ entry, bucketMs }) =>
          entry.device === expectedDevice &&
          bucketMs !== null &&
          Math.abs(bucketMs - targetBucketMs) <= 1 &&
          entry.buckets === expectedRangeBuckets,
      ).length;
      if (mainFullCount < expectedInRunFulls) {
        failures.push(
          `insufficient in-run full resyncs for device ${expectedDevice} buckets=${expectedRangeBuckets} (saw ${mainFullCount}, expected >= ${expectedInRunFulls})`,
        );
      }

      for (let m = 0; m < totalCompleteMinutes; m++) {
        const winStart = startTs + m * 60_000;
        const winEnd = winStart + 60_000;
        const ok = mainEntries.some(
          ({ entry, bucketMs }) =>
            entry.ts >= winStart &&
            entry.ts < winEnd &&
            entry.device === expectedDevice &&
            bucketMs !== null &&
            Math.abs(bucketMs - targetBucketMs) <= 1 &&
            allowedBuckets.has(entry.buckets),
        );
        if (!ok) emptyMinutes.push(m);
      }
      if (emptyMinutes.length > 0) {
        failures.push(
          `missing selected main telemetry in complete visible minute(s): ${emptyMinutes.slice(0, 5).join(",")}`,
        );
      }
    }
  } else {
    if (mainEntries.length > 0) {
      failures.push(`wrong route: ${mainEntries.length} detail main telemetry request(s) observed on Overview`);
    }
    miniFullCount = miniEntries.filter(({ entry }) => entry.buckets === 60).length;
    if (miniFullCount < expectedInRunFulls) {
      failures.push(
        `insufficient Overview tile full resyncs (saw ${miniFullCount}, expected >= ${expectedInRunFulls})`,
      );
    }
    for (let m = 0; m < totalCompleteMinutes; m++) {
      const winStart = startTs + m * 60_000;
      const winEnd = winStart + 60_000;
      const hasMini = miniEntries.some(({ entry }) => entry.ts >= winStart && entry.ts < winEnd);
      const hasDevices = devicePolls.some((e) => e.ts >= winStart && e.ts < winEnd);
      if (!hasMini || !hasDevices) emptyMinutes.push(m);
    }
    if (emptyMinutes.length > 0) {
      failures.push(
        `missing Overview tile/registry traffic in complete visible minute(s): ${emptyMinutes.slice(0, 5).join(",")}`,
      );
    }
  }

  const totalTelemetryBytes = telEntries.reduce((sum, e) => sum + (e.decodedBytes || 0), 0);
  const mainTelemetryBytes = mainEntries.reduce((sum, { entry }) => sum + (entry.decodedBytes || 0), 0);
  return {
    failures,
    telemetryCount: telEntries.length,
    mainCount: mainEntries.length,
    mainFullCount,
    miniCount: miniEntries.length,
    miniFullCount,
    cpuCount: cpuEntries.length,
    totalTelemetryBytes,
    mainTelemetryBytes,
    reloadCount: reloads.length,
    emptyMinutes,
  };
}

/**
 * Evaluate a completed CDP-free soak run against every Penatia #4 Section 4.6 gate.
 * Returns `{ pass, failures, warnings, metrics }`.
 */
export function evaluateSoakRun(run) {
  const failures = [];
  const warnings = [];

  if (run.diagnosticOnly) {
    failures.push("run is diagnostic only (acceptance requires launched clean headed Incognito root at 30s cadence)");
  }

  // Acceptance sampling cadence is fixed at 30 s; other intervals are diagnostic only.
  const declaredIntervalSec = run.intervalSec ?? ACCEPTANCE_INTERVAL_SEC;
  if (declaredIntervalSec !== ACCEPTANCE_INTERVAL_SEC) {
    failures.push(
      `acceptance cadence must be ${ACCEPTANCE_INTERVAL_SEC}s (got ${declaredIntervalSec}s; diagnostic only)`,
    );
  }

  // Require launched headed Incognito root identity and verified disposable profile cleanliness.
  if (!Number.isInteger(run.chromeRootPid) || run.chromeRootPid <= 0) {
    failures.push("missing valid launched Chrome root PID");
  }
  if (typeof run.chromeRootStartTime !== "string" || run.chromeRootStartTime.trim().length === 0) {
    failures.push("missing launched Chrome root start time");
  }
  if (typeof run.chromeRootCommand !== "string" || run.chromeRootCommand.trim().length === 0) {
    failures.push("missing launched Chrome root command line");
  }
  if (run.chromeSettingsVerified !== true) {
    failures.push("disposable Chrome profile/remote-debugging cleanliness check failed or missing");
  }

  // Renderer candidate disambiguation (Astra #1 + Fable note).
  const candidates = Array.isArray(run.rendererCandidates) ? run.rendererCandidates : null;
  if (!candidates || candidates.length === 0) {
    failures.push("missing eligible renderer candidate list");
  } else if (candidates.length > 1 && run.taskManagerConfirmed !== true) {
    failures.push(
      `ambiguous renderer candidates (${candidates.length} eligible renderers without Task Manager confirmation)`,
    );
    const sorted = [...candidates].sort((a, b) => (b.rssMiB ?? 0) - (a.rssMiB ?? 0));
    if (sorted[0].rssMiB > 0 && sorted[1].rssMiB * 2 >= sorted[0].rssMiB) {
      failures.push(
        `runner-up renderer RSS (${sorted[1].rssMiB} MiB) is within 2x of top candidate (${sorted[0].rssMiB} MiB)`,
      );
    }
  }

  const flags = Array.isArray(run.launchFlags) ? run.launchFlags : [];
  if (flags.length === 0 || !flags.includes("--incognito") || !flags.includes("--disable-extensions")) {
    failures.push("launchFlags must prove clean headed Incognito launch (--incognito, --disable-extensions)");
  }
  if (flags.some((f) => f === "--headless" || f.startsWith("--headless="))) {
    failures.push("headless launch flag detected (acceptance requires headed Chrome)");
  }
  for (const flag of flags) {
    const bad = hasForbiddenFlagInText(flag);
    if (bad) failures.push(`instrumented launch flag detected: ${flag}`);
  }
  const badRootFlag = hasForbiddenFlagInText(run.chromeRootCommand);
  if (badRootFlag) failures.push(`instrumented Chrome root command detected: ${badRootFlag}`);

  if (run.cdpDetected) failures.push("CDP / remote debugging connection detected");
  if (run.visibilityLost) failures.push("tab lost visibility during run");
  if (run.sleepCheckPresent !== true) failures.push("OS sleep check (pmset) unavailable or missing");
  if (run.sleepDetected) failures.push("system sleep detected during run");
  if (run.reloadDetected) failures.push("page reload detected during run");
  if (run.wrongRange) failures.push("wrong range or route detected");

  const samples = Array.isArray(run.samples) ? run.samples : [];
  const expectedMin = run.expectedMinutes ?? 60;
  const maxGapSec = run.maxGapSec ?? 90;

  if (samples.length < 4) {
    failures.push(`too few samples (${samples.length})`);
    return { pass: false, failures, warnings, metrics: null };
  }

  // Positive, stable renderer & root identity, eligible renderer type, monotone timestamps, and zero debugging throughout.
  const initialPid = samples[0].rendererPid;
  const initialStart = samples[0].rendererStartTime;
  if (!Number.isInteger(initialPid) || initialPid <= 0) {
    failures.push(`invalid initial renderer PID (${String(initialPid)})`);
  }
  if (typeof initialStart !== "string" || initialStart.trim().length === 0) {
    failures.push("missing initial renderer process start time");
  }

  let prevElapsed = -Infinity;
  let prevWallMs = -Infinity;
  for (let i = 0; i < samples.length; i++) {
    const s = samples[i];
    if (!Number.isFinite(s.elapsedSec) || s.elapsedSec <= prevElapsed) {
      failures.push(`non-monotone sample elapsedSec at index ${i} (${prevElapsed} -> ${s.elapsedSec})`);
      break;
    }
    const wallMs = Date.parse(s.ts);
    if (!Number.isFinite(wallMs) || wallMs <= prevWallMs) {
      failures.push(`non-monotone sample timestamp at index ${i}`);
      break;
    }
    prevElapsed = s.elapsedSec;
    prevWallMs = wallMs;

    if (!Number.isInteger(s.rendererPid) || s.rendererPid <= 0 || s.rendererPid !== initialPid) {
      failures.push(`renderer PID changed or invalid (${initialPid} -> ${s.rendererPid})`);
      break;
    }
    if (typeof s.rendererStartTime !== "string" || s.rendererStartTime !== initialStart) {
      failures.push(`renderer process start time changed or missing (${initialStart} -> ${s.rendererStartTime})`);
      break;
    }
    if (!isEligibleTabRendererCommand(s.rendererCommand)) {
      failures.push(`sampled process is not an eligible tab renderer at index ${i}`);
      break;
    }
    if (s.chromeRootPid !== run.chromeRootPid || s.chromeRootStartTime !== run.chromeRootStartTime) {
      failures.push(`Chrome root process missing or changed at index ${i}`);
      break;
    }
    if (typeof s.chromeRootCommand !== "string" || s.chromeRootCommand.trim().length === 0) {
      failures.push(`missing Chrome root command observation at index ${i}`);
      break;
    }
    if (s.devToolsPortFilePresent === true) {
      failures.push(`DevToolsActivePort file appeared in disposable profile at index ${i}`);
      break;
    }
    if (s.prefsClean !== true) {
      failures.push(`disposable Chrome preferences check missing or dirty at index ${i}`);
      break;
    }
    if (s.lsofChecked !== true) {
      failures.push(`per-sample debugging socket check (lsof) unavailable or missing at index ${i}`);
      break;
    }
    if (s.debuggingListenerDetected === true) {
      failures.push(`remote debugging listener detected at index ${i}`);
      break;
    }
    const badSampleCmd =
      hasForbiddenFlagInText(s.rendererCommand) || hasForbiddenFlagInText(s.chromeRootCommand);
    if (badSampleCmd) {
      failures.push(`debugging/tracing flag appeared mid-run (${badSampleCmd})`);
      break;
    }
  }

  // Full elapsed duration check (>= expectedMin * 60 seconds).
  const t0 = samples[0].elapsedSec;
  const tEnd = samples[samples.length - 1].elapsedSec;
  const durationSec = tEnd - t0;
  const durationMin = durationSec / 60;
  const expectedSec = expectedMin * 60;
  if (durationSec < expectedSec) {
    failures.push(`short run (${durationMin.toFixed(2)} min < ${expectedMin.toFixed(2)} min)`);
  }

  // Distinct 30-second scheduled slot coverage (>= 90% of distinct 30 s slots valid)
  // AND <= 90 s between valid measurements including leading and trailing edge gaps!
  const scheduledSlots = Math.floor(expectedSec / ACCEPTANCE_INTERVAL_SEC) + 1;
  const validSamples = samples.filter(
    (s) => Number.isFinite(s.elapsedSec) && Number.isFinite(s.physFootprintMiB),
  );
  const distinctSlots = new Set();
  for (const s of validSamples) {
    const rel = s.elapsedSec - t0;
    const slotIdx = Math.round(rel / ACCEPTANCE_INTERVAL_SEC);
    if (
      slotIdx >= 0 &&
      slotIdx < scheduledSlots &&
      Math.abs(rel - slotIdx * ACCEPTANCE_INTERVAL_SEC) <= ACCEPTANCE_INTERVAL_SEC / 2
    ) {
      distinctSlots.add(slotIdx);
    }
  }
  const distinctSlotRatio = distinctSlots.size / scheduledSlots;
  if (distinctSlotRatio < 0.9) {
    failures.push(
      `distinct 30s slot coverage ${(distinctSlotRatio * 100).toFixed(1)}% (${distinctSlots.size}/${scheduledSlots}) < 90%`,
    );
  }

  let maxValidGapSec = Infinity;
  if (validSamples.length === 0) {
    failures.push("no valid physical footprint measurements");
  } else {
    maxValidGapSec = validSamples[0].elapsedSec - t0;
    for (let i = 1; i < validSamples.length; i++) {
      const gap = validSamples[i].elapsedSec - validSamples[i - 1].elapsedSec;
      if (gap > maxValidGapSec) maxValidGapSec = gap;
    }
    const trailingEdgeGap = Math.max(tEnd, t0 + expectedSec) - validSamples[validSamples.length - 1].elapsedSec;
    if (trailingEdgeGap > maxValidGapSec) maxValidGapSec = trailingEdgeGap;
    if (maxValidGapSec > maxGapSec) {
      failures.push(`valid measurement gap ${maxValidGapSec.toFixed(1)}s exceeds ${maxGapSec}s`);
    }
  }

  // Mandatory forwarder traffic log verification.
  const startTs = run.startTs ?? Date.parse(samples[0].ts);
  const endTs = run.endTs ?? Date.parse(samples[samples.length - 1].ts);
  const forwarder = analyzeForwarderLog(run.forwarderEntries, {
    startTs,
    endTs,
    expectedDevice: run.expectedDevice,
    expectedRangeBuckets: run.expectedRangeBuckets,
    expectedBucketMs: run.expectedBucketMs,
    isOverview: !!run.isOverview,
  });
  for (const f of forwarder.failures) failures.push(f);

  // Mandatory visibility/navigation/chart-in-viewport/reload log verification.
  const expectedHash =
    run.expectedHash ??
    (run.isOverview ? "#/" : run.expectedDevice !== undefined ? `#/devices/${run.expectedDevice}` : undefined);
  const validity = analyzeValidityLog(run.visibilityEvents, {
    startTs,
    endTs,
    expectedHash,
    expectedScrollTarget: run.expectedScrollTarget ?? null,
  });
  for (const f of validity.failures) failures.push(f);

  // Signed OLS slope over the LAST TWO-THIRDS of the run.
  const cutoffSec = t0 + durationSec / 3;
  const lastTwoThirds = validSamples.filter((s) => s.elapsedSec >= cutoffSec);
  const fpSlope = olsSlope(lastTwoThirds.map((s) => [s.elapsedSec / 60, s.physFootprintMiB]));
  if (!Number.isFinite(fpSlope)) {
    failures.push("non-finite physical footprint slope");
  } else if (fpSlope > 0.5) {
    failures.push(`physical footprint slope ${fpSlope.toFixed(4)} MiB/min > 0.5 MiB/min`);
  }

  // First 5-min and last 5-min medians; overnight derived from duration OR flag, and overnight acceptance requires 480 min!
  const first5 = validSamples.filter((s) => s.elapsedSec - t0 <= 300);
  const last5 = validSamples.filter((s) => tEnd - s.elapsedSec <= 300);
  const first5MedianMiB = median(first5.map((s) => s.physFootprintMiB));
  const last5MedianMiB = median(last5.map((s) => s.physFootprintMiB));
  const medianDeltaMiB = last5MedianMiB - first5MedianMiB;
  const isOvernight = Boolean(run.overnight) || expectedMin >= 180 || durationMin >= 180;
  if (Boolean(run.overnight) && durationMin < 480) {
    failures.push(`overnight acceptance requires >= 480 min (got ${durationMin.toFixed(2)} min)`);
  }
  if (isOvernight && (!Number.isFinite(medianDeltaMiB) || medianDeltaMiB > 250)) {
    failures.push(`overnight median footprint delta ${medianDeltaMiB.toFixed(1)} MiB > 250 MiB`);
  }

  // Rising GC troughs detector (10-minute rolling window minima after 5-min warm-up).
  const troughWindows = [];
  const winSec = 600;
  for (let wStart = t0 + 300; wStart + winSec <= tEnd + 1; wStart += winSec) {
    const bucket = validSamples.filter((s) => s.elapsedSec >= wStart && s.elapsedSec < wStart + winSec);
    if (bucket.length > 0) {
      const minFp = Math.min(...bucket.map((s) => s.physFootprintMiB));
      troughWindows.push([(wStart + winSec / 2) / 60, minFp]);
    }
  }
  const troughSlopeMiBPerMin = troughWindows.length >= 3 ? olsSlope(troughWindows) : null;
  const troughDeltaMiB =
    troughWindows.length >= 3 ? troughWindows[troughWindows.length - 1][1] - troughWindows[0][1] : null;
  const risingTroughsFlag =
    troughSlopeMiBPerMin !== null &&
    Number.isFinite(troughSlopeMiBPerMin) &&
    troughSlopeMiBPerMin > 0.25 &&
    troughDeltaMiB !== null &&
    troughDeltaMiB > 15;
  if (risingTroughsFlag) {
    warnings.push(
      `rising GC troughs detected (10m-window min slope=${troughSlopeMiBPerMin.toFixed(3)} MiB/min, delta=+${troughDeltaMiB.toFixed(1)} MiB) — repeat or run overnight`,
    );
  }

  // Tag 14 telemetry & sustained increase flag (no universal 700-region cutoff).
  const tag14Points = lastTwoThirds
    .filter((s) => Number.isFinite(s.tag14MiB))
    .map((s) => [s.elapsedSec / 60, s.tag14MiB]);
  const tag14SlopeMiBPerMin = tag14Points.length >= 2 ? olsSlope(tag14Points) : null;
  const tag14First5MedianRegions = median(first5.map((s) => s.tag14Regions).filter(Number.isFinite));
  const tag14Last5MedianRegions = median(last5.map((s) => s.tag14Regions).filter(Number.isFinite));
  const tag14RegionDelta =
    Number.isFinite(tag14First5MedianRegions) && Number.isFinite(tag14Last5MedianRegions)
      ? tag14Last5MedianRegions - tag14First5MedianRegions
      : null;

  const tag14SustainedIncrease =
    (tag14SlopeMiBPerMin !== null && Number.isFinite(tag14SlopeMiBPerMin) && tag14SlopeMiBPerMin > 0.25) ||
    (tag14RegionDelta !== null && tag14RegionDelta > 200 && tag14SlopeMiBPerMin !== null && tag14SlopeMiBPerMin > 0.1);
  if (tag14SustainedIncrease) {
    warnings.push(
      `Tag 14 sustained increase flagged for review (slope=${tag14SlopeMiBPerMin?.toFixed(3)} MiB/min, region median ${tag14First5MedianRegions} -> ${tag14Last5MedianRegions})`,
    );
  }

  const tag16Values = validSamples.map((s) => s.tag16MiB).filter(Number.isFinite);
  return {
    pass: failures.length === 0,
    failures,
    warnings,
    metrics: {
      sampleCount: samples.length,
      scheduledSlots,
      validCount: validSamples.length,
      distinctValidSlots: distinctSlots.size,
      distinctSlotRatio: Number(distinctSlotRatio.toFixed(4)),
      durationMin: Number(durationMin.toFixed(2)),
      maxValidGapSec: Number.isFinite(maxValidGapSec) ? Number(maxValidGapSec.toFixed(1)) : null,
      fpSlopeLastTwoThirdsMiBPerMin: Number.isFinite(fpSlope) ? Number(fpSlope.toFixed(4)) : null,
      first5MedianMiB: Number.isFinite(first5MedianMiB) ? Number(first5MedianMiB.toFixed(2)) : null,
      last5MedianMiB: Number.isFinite(last5MedianMiB) ? Number(last5MedianMiB.toFixed(2)) : null,
      medianDeltaMiB: Number.isFinite(medianDeltaMiB) ? Number(medianDeltaMiB.toFixed(2)) : null,
      troughSlopeMiBPerMin:
        troughSlopeMiBPerMin !== null && Number.isFinite(troughSlopeMiBPerMin)
          ? Number(troughSlopeMiBPerMin.toFixed(4))
          : null,
      troughDeltaMiB: troughDeltaMiB !== null ? Number(troughDeltaMiB.toFixed(2)) : null,
      risingTroughsFlag,
      isOvernight,
      tag14SlopeMiBPerMin:
        tag14SlopeMiBPerMin !== null && Number.isFinite(tag14SlopeMiBPerMin)
          ? Number(tag14SlopeMiBPerMin.toFixed(4))
          : null,
      tag14First5MedianRegions: Number.isFinite(tag14First5MedianRegions) ? tag14First5MedianRegions : null,
      tag14Last5MedianRegions: Number.isFinite(tag14Last5MedianRegions) ? tag14Last5MedianRegions : null,
      tag14ReviewFlag: tag14SustainedIncrease,
      tag16PeakMiB: tag16Values.length ? Number(Math.max(...tag16Values).toFixed(2)) : null,
      tag16TroughMiB: tag16Values.length ? Number(Math.min(...tag16Values).toFixed(2)) : null,
      forwarder,
      validity,
    },
  };
}
