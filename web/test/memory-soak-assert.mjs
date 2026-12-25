// Pure evaluator and unit-testable acceptance assertion for CDP-free macOS memory soaks (Penatia #4).

const FORBIDDEN_FLAGS = [
  "--remote-debugging-port",
  "--remote-debugging-pipe",
  "--auto-open-devtools-for-tabs",
  "--enable-tracing",
  "--inspect",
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

/**
 * Derive reload, route/range correctness, and missing visible-minute traffic
 * strictly from the loopback forwarder log (never from injected bundle code).
 */
export function analyzeForwarderLog(entries, { startTs, endTs, expectedDevice, expectedRangeBuckets, isOverview = false }) {
  const failures = [];
  const reloads = entries.filter((e) => e.ts > startTs + 15_000 && (e.pathname === "/" || e.pathname === "/index.html"));
  if (reloads.length > 0) failures.push(`reload detected (${reloads.length} document fetches after startup)`);

  const telEntries = entries.filter((e) => e.status === 200 && e.pathname.endsWith("/telemetry"));
  if (!isOverview && expectedDevice !== undefined && expectedRangeBuckets !== undefined) {
    const sawExpectedFull = telEntries.some(
      (e) => e.device === expectedDevice && e.buckets === expectedRangeBuckets,
    );
    if (!sawExpectedFull) {
      failures.push(
        `wrong range: no successful full telemetry fetch for device ${expectedDevice} with buckets=${expectedRangeBuckets}`,
      );
    }
  }

  // Every complete visible minute [m, m+60s) must contain at least one expected successful history fetch.
  const totalCompleteMinutes = Math.floor((endTs - startTs) / 60_000);
  const emptyMinutes = [];
  for (let m = 0; m < totalCompleteMinutes; m++) {
    const winStart = startTs + m * 60_000;
    const winEnd = winStart + 60_000;
    const ok = telEntries.some((e) => {
      if (e.ts < winStart || e.ts >= winEnd) return false;
      if (isOverview) return true;
      return expectedDevice === undefined || e.device === expectedDevice;
    });
    if (!ok) emptyMinutes.push(m);
  }
  if (emptyMinutes.length > 0) {
    failures.push(`missing expected telemetry traffic in complete visible minute(s): ${emptyMinutes.slice(0, 5).join(",")}`);
  }

  const totalTelemetryBytes = telEntries.reduce((sum, e) => sum + (e.decodedBytes || 0), 0);
  return {
    failures,
    telemetryCount: telEntries.length,
    totalTelemetryBytes,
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

  const flags = run.launchFlags || [];
  for (const flag of flags) {
    if (FORBIDDEN_FLAGS.some((bad) => flag === bad || flag.startsWith(`${bad}=`))) {
      failures.push(`instrumented launch flag detected: ${flag}`);
    }
  }
  if (run.cdpDetected) failures.push("CDP / remote debugging connection detected");
  if (run.visibilityLost) failures.push("tab lost visibility during run");
  if (run.sleepDetected) failures.push("system sleep detected during run");
  if (run.reloadDetected) failures.push("page reload detected during run");
  if (run.wrongRange) failures.push("wrong range or route detected");

  const samples = run.samples || [];
  const expectedMin = run.expectedMinutes ?? 60;
  const maxGapSec = run.maxGapSec ?? 90;

  if (samples.length < 4) {
    failures.push(`too few samples (${samples.length})`);
    return { pass: false, failures, warnings, metrics: null };
  }

  // PID and process start time identity must never change.
  const initialPid = samples[0].rendererPid;
  const initialStart = samples[0].rendererStartTime;
  for (const s of samples) {
    if (s.rendererPid !== initialPid) {
      failures.push(`renderer PID changed (${initialPid} -> ${s.rendererPid})`);
      break;
    }
    if (initialStart && s.rendererStartTime && s.rendererStartTime !== initialStart) {
      failures.push(`renderer process start time changed (${initialStart} -> ${s.rendererStartTime})`);
      break;
    }
  }

  // Sampling gaps (> 90 s) and short runs.
  let maxObservedGapSec = 0;
  for (let i = 1; i < samples.length; i++) {
    const gap = samples[i].elapsedSec - samples[i - 1].elapsedSec;
    if (gap > maxObservedGapSec) maxObservedGapSec = gap;
  }
  if (maxObservedGapSec > maxGapSec) {
    failures.push(`sampling gap ${maxObservedGapSec.toFixed(1)}s exceeds ${maxGapSec}s`);
  }

  const durationSec = samples[samples.length - 1].elapsedSec - samples[0].elapsedSec;
  const durationMin = durationSec / 60;
  if (durationMin < expectedMin * 0.95) {
    failures.push(`short run (${durationMin.toFixed(2)} min < ${(expectedMin * 0.95).toFixed(2)} min)`);
  }

  // >= 90% valid samples.
  const validSamples = samples.filter(
    (s) => Number.isFinite(s.elapsedSec) && Number.isFinite(s.physFootprintMiB),
  );
  const validRatio = validSamples.length / samples.length;
  if (validRatio < 0.9) {
    failures.push(`valid sample ratio ${(validRatio * 100).toFixed(1)}% < 90%`);
  }

  // Optional forwarder log verification.
  let forwarder = null;
  if (run.forwarderEntries) {
    const startTs = run.startTs ?? Date.parse(samples[0].ts);
    const endTs = run.endTs ?? Date.parse(samples[samples.length - 1].ts);
    forwarder = analyzeForwarderLog(run.forwarderEntries, {
      startTs,
      endTs,
      expectedDevice: run.expectedDevice,
      expectedRangeBuckets: run.expectedRangeBuckets,
      isOverview: !!run.isOverview,
    });
    for (const f of forwarder.failures) failures.push(f);
  }

  // OLS slope over the LAST TWO-THIRDS of the run.
  const t0 = samples[0].elapsedSec;
  const cutoffSec = t0 + durationSec / 3;
  const lastTwoThirds = validSamples.filter((s) => s.elapsedSec >= cutoffSec);
  const fpSlope = olsSlope(lastTwoThirds.map((s) => [s.elapsedSec / 60, s.physFootprintMiB]));
  if (!Number.isFinite(fpSlope)) {
    failures.push("non-finite physical footprint slope");
  } else if (fpSlope > 0.5) {
    failures.push(`physical footprint slope ${fpSlope.toFixed(4)} MiB/min > 0.5 MiB/min`);
  }

  // First 5-min and last 5-min medians (overnight median gate <= 250 MiB).
  const first5 = validSamples.filter((s) => s.elapsedSec - t0 <= 300);
  const last5 = validSamples.filter((s) => samples[samples.length - 1].elapsedSec - s.elapsedSec <= 300);
  const first5MedianMiB = median(first5.map((s) => s.physFootprintMiB));
  const last5MedianMiB = median(last5.map((s) => s.physFootprintMiB));
  const medianDeltaMiB = last5MedianMiB - first5MedianMiB;
  const isOvernight = run.overnight ?? expectedMin >= 180;
  if (isOvernight && (!Number.isFinite(medianDeltaMiB) || medianDeltaMiB > 250)) {
    failures.push(`overnight median footprint delta ${medianDeltaMiB.toFixed(1)} MiB > 250 MiB`);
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
      validCount: validSamples.length,
      validRatio: Number(validRatio.toFixed(4)),
      durationMin: Number(durationMin.toFixed(2)),
      maxGapSec: Number(maxObservedGapSec.toFixed(1)),
      fpSlopeLastTwoThirdsMiBPerMin: Number.isFinite(fpSlope) ? Number(fpSlope.toFixed(4)) : null,
      first5MedianMiB: Number.isFinite(first5MedianMiB) ? Number(first5MedianMiB.toFixed(2)) : null,
      last5MedianMiB: Number.isFinite(last5MedianMiB) ? Number(last5MedianMiB.toFixed(2)) : null,
      medianDeltaMiB: Number.isFinite(medianDeltaMiB) ? Number(medianDeltaMiB.toFixed(2)) : null,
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
    },
  };
}
