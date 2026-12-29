// Metric vocabulary and formatting for place pages. Pure erasable TypeScript.

export type HostMetricKey = "CPU" | "RAM" | "Disk";
export type ClimateMetricKey = "temperature" | "humidity";
export type PlaceHours = 1 | 24;

export interface MetricSpec {
  key: string;
  label: string;
  shortLabel: string;
  kind: "capability" | "ratio";
  capability: string;
  defaultUnit: string;
  scale: number;
  decimals: number;
  color?: string;
}

export const HOST_METRICS: readonly HostMetricKey[] = ["CPU", "RAM", "Disk"] as const;

export const HOST_METRIC_SPECS: Record<HostMetricKey, MetricSpec> = {
  CPU: {
    key: "CPU",
    label: "CPU",
    shortLabel: "CPU",
    kind: "capability",
    capability: "x.host.cpu-percent",
    defaultUnit: "%",
    scale: 1,
    decimals: 1,
  },
  RAM: {
    key: "RAM",
    label: "RAM",
    shortLabel: "RAM",
    kind: "capability",
    capability: "x.host.memory-percent",
    defaultUnit: "%",
    scale: 1,
    decimals: 1,
  },
  Disk: {
    key: "Disk",
    label: "Disk",
    shortLabel: "Disk",
    kind: "ratio",
    capability: "x.host.disk-used:x.host.disk-total",
    defaultUnit: "%",
    scale: 100,
    decimals: 1,
  },
};

export const CLIMATE_METRICS: readonly ClimateMetricKey[] = ["temperature", "humidity"] as const;

export const CLIMATE_METRIC_SPECS: Record<ClimateMetricKey, MetricSpec> = {
  temperature: {
    key: "temperature",
    label: "Temperature",
    shortLabel: "Temp",
    kind: "capability",
    capability: "0x0402/0x0000",
    defaultUnit: "°C",
    scale: 1,
    decimals: 1,
    color: "var(--temperature)",
  },
  humidity: {
    key: "humidity",
    label: "Humidity",
    shortLabel: "Humidity",
    kind: "capability",
    capability: "0x0405/0x0000",
    defaultUnit: "%",
    scale: 1,
    decimals: 1,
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

/** Default freshness window for moment comparisons (15 minutes, matching the gateway default). */
export const DEFAULT_MAX_AGE_MS = 900_000;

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

export function displayUnitOf(kind: "capability" | "ratio", unit: string | null | undefined, fallback = ""): string {
  if (kind === "ratio") return "%";
  return unit ?? fallback;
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

export function formatWholePercent(value: number, kind: "capability" | "ratio" = "capability"): string {
  const scaled = scaleMetricValue(value, kind);
  return `${Math.round(scaled)}%`;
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

export function metricSpecForHost(metric: HostMetricKey): MetricSpec {
  return HOST_METRIC_SPECS[metric];
}

export function metricSpecForClimate(climate: ClimateMetricKey): MetricSpec {
  return CLIMATE_METRIC_SPECS[climate];
}
