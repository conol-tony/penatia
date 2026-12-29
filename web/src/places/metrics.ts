// Metric vocabulary and formatting for place pages. Pure erasable TypeScript.

export type HostMetricKey = "CPU" | "RAM" | "Disk";
export type ClimateMetricKey = "temperature" | "humidity";
export type PlaceHours = 1 | 24;

export interface MetricSpec {
  label: string;
  kind: "capability" | "ratio";
  capability: string;
  defaultUnit: string;
  color?: string;
}

export const HOST_METRICS: readonly HostMetricKey[] = ["CPU", "RAM", "Disk"] as const;

export const HOST_METRIC_SPECS: Record<HostMetricKey, MetricSpec> = {
  CPU: {
    label: "CPU",
    kind: "capability",
    capability: "x.host.cpu-percent",
    defaultUnit: "%",
  },
  RAM: {
    label: "RAM",
    kind: "capability",
    capability: "x.host.memory-percent",
    defaultUnit: "%",
  },
  Disk: {
    label: "Disk",
    kind: "ratio",
    capability: "x.host.disk-used:x.host.disk-total",
    defaultUnit: "%",
  },
};

export const CLIMATE_METRIC_SPECS: Record<ClimateMetricKey, MetricSpec> = {
  temperature: {
    label: "Temperature",
    kind: "capability",
    capability: "0x0402/0x0000",
    defaultUnit: "°C",
    color: "var(--temperature)",
  },
  humidity: {
    label: "Humidity",
    kind: "capability",
    capability: "0x0405/0x0000",
    defaultUnit: "%",
    color: "var(--humidity)",
  },
};

export const ALL_HOST_CAPABILITIES = [
  HOST_METRIC_SPECS.CPU.capability,
  HOST_METRIC_SPECS.RAM.capability,
] as const;

export const ALL_HOST_RATIOS = [HOST_METRIC_SPECS.Disk.capability] as const;

export const ALL_CLIMATE_CAPABILITIES = [
  CLIMATE_METRIC_SPECS.temperature.capability,
  CLIMATE_METRIC_SPECS.humidity.capability,
] as const;

/** Default freshness window for moment comparisons and climate sensors (15 minutes, matching gateway default). */
export const DEFAULT_MAX_AGE_MS = 900_000;

/** Live host reading freshness lifetime (90 seconds, matching CPU_SAMPLE_TTL_MS in web/src/host.ts). */
export const HOST_LIVE_MAX_AGE_MS = 90_000;

export const SERIES_PALETTE = [
  "var(--s1)",
  "var(--s2)",
  "var(--s3)",
  "var(--s4)",
  "var(--s5)",
  "var(--s6)",
] as const;

export function seriesColorForDevice(deviceId: number, fallbackIndex = 0): string {
  const idx = deviceId > 0 ? (deviceId - 1) % SERIES_PALETTE.length : fallbackIndex % SERIES_PALETTE.length;
  return SERIES_PALETTE[idx] ?? "var(--s1)";
}

export function seriesColorForIndex(index: number): string {
  const idx = ((index % SERIES_PALETTE.length) + SERIES_PALETTE.length) % SERIES_PALETTE.length;
  return SERIES_PALETTE[idx] ?? "var(--s1)";
}

export function displayUnitOf(kind: "capability" | "ratio", unit: string | null | undefined): string | null {
  if (kind === "ratio") return "%";
  return unit ?? null;
}

export function scaleMetricValue(value: number, kind: "capability" | "ratio"): number {
  return kind === "ratio" ? value * 100 : value;
}

export function formatMetricNumber(value: number, unit: string | null | undefined, kind: "capability" | "ratio" = "capability"): string {
  const scaled = scaleMetricValue(value, kind);
  const rounded = Math.round(scaled * 10) / 10;
  const text = Number.isInteger(rounded) ? String(rounded) : rounded.toFixed(1);
  const u = displayUnitOf(kind, unit);
  if (!u) return text;
  return u === "%" ? `${text}%` : `${text}\u00a0${u}`;
}

export function formatAgeDuration(ageMs: number): string {
  const clamped = Math.max(0, Math.round(ageMs));
  if (clamped < 1000) return "0 min";
  const totalSec = Math.round(clamped / 1000);
  if (totalSec < 60) return `${totalSec} s`;
  const totalMin = Math.round(clamped / 60_000);
  if (totalMin < 60) return `${totalMin} min`;
  const hours = Math.floor(totalMin / 60);
  const mins = totalMin % 60;
  return mins === 0 ? `${hours} h` : `${hours} h ${mins} min`;
}
