// What the UI knows about the capabilities it draws. Ids are Matter
// cluster/attribute pairs, or namespaced extensions.

import type { Capability, Device, Endpoint, Scalar } from "./api";

export const CAP = {
  power: "0x0006/0x0000",
  setpoint: "0x0201/0x0011",
  mode: "0x0201/0x001c",
  fanMode: "0x0202/0x0000",
  fanSpeed: "0x0202/0x0006",
  swing: "0x0202/0x0008",
  fanQuiet: "x.daikin.fan-quiet",
  temperature: "0x0402/0x0000",
  pressure: "0x0403/0x0000",
  humidity: "0x0405/0x0000",
  batteryPercent: "x.daikin.battery-percent",
  batteryMv: "x.daikin.battery-mv",
  chargeState: "x.daikin.charge-state",
} as const;

export const hostSummary = ["x.host.cpu-percent", "x.host.memory-percent", "x.host.disk-free", "x.host.agents"];

export const featureIds = [
  CAP.fanQuiet,
  "x.daikin.powerful",
  "x.daikin.econo",
  "x.daikin.outdoor-quiet",
  "x.daikin.intelligent-eye",
  "x.daikin.comfort-airflow",
];

export const SWING = { leftRight: 1, upDown: 2 } as const;

export function findCapability(endpoint: Endpoint | undefined, id: string) {
  return endpoint?.capabilities.find((capability) => capability.id === id);
}

export function asNumber(value: Scalar | undefined) {
  return typeof value === "number" ? value : null;
}

export function label(c: Capability) {
  return c.label || c.id;
}

export function display(c: Capability, value = c.value): string {
  const choice = c.choices.find((option) => option.value === value);
  if (choice) return choice.label;
  if (value === null) return c.nullable && c.reported_at !== null ? "Unset" : "—";
  if (typeof value === "boolean") return value ? "On" : "Off";
  if (typeof value === "number") {
    if (c.unit === "B" || c.unit === "B/s") {
      const scale = value >= 1e12 ? 4 : value >= 1e9 ? 3 : value >= 1e6 ? 2 : value >= 1e3 ? 1 : 0;
      const amount = value / 1000 ** scale;
      const prefix = ["", "k", "M", "G", "T"][scale];
      return `${Number(amount.toFixed(amount < 10 ? 2 : 1))}\u00a0${prefix}${c.unit}`;
    }
    if (c.id.startsWith("x.host.")) {
      return `${Number(value.toFixed(c.unit === "%" ? 1 : 2))}${c.unit ?? ""}`;
    }
  }
  const text = typeof value === "number" ? String(Number(value.toPrecision(6))) : value;
  return c.unit ? `${text}\u00a0${c.unit}` : text;
}

export function numeric(c: Capability) {
  return !c.choices.length && (c.type === "float" || c.type === "int");
}

export function capabilities(device: Device) {
  return device.endpoints.flatMap((e) => e.capabilities);
}

// Match the whole control surface. Partial grants and unfamiliar variants
// keep the generic controls. Only the matched capabilities are consumed.
const controls: string[] = [CAP.power, CAP.setpoint, CAP.mode, CAP.fanSpeed, CAP.swing, CAP.fanQuiet];
const climate: string[] = [CAP.temperature, CAP.humidity, CAP.pressure];

export function presentation(device: Device) {
  const ac = device.endpoints.find(
    (e) =>
      e.device_type === 0x0072 &&
      controls.every((id) => findCapability(e, id)?.can_set) &&
      findCapability(e, CAP.mode)?.choices.length &&
      findCapability(e, CAP.fanSpeed)?.nullable,
  );
  const sensor = device.endpoints.find(
    (e) =>
      e.device_type === 0x0302 &&
      climate.every((id, i) => {
        const c = findCapability(e, id);
        return c && !c.writable && c.unit === ["°C", "%", "hPa"][i] && numeric(c);
      }),
  );
  const battery = device.endpoints.find((e) => findCapability(e, CAP.batteryPercent));
  const other = device.endpoints
    .map((e) => ({
      ...e,
      capabilities: e.capabilities.filter((c) => {
        if (
          e === ac &&
          (controls.includes(c.id) ||
            c.id === CAP.fanMode ||
            (featureIds.includes(c.id) && c.type === "bool" && c.can_set))
        )
          return false;
        if (e === sensor && climate.includes(c.id)) return false;
        if (e === battery && (c.id === CAP.batteryPercent || c.id === CAP.chargeState || c.id === CAP.batteryMv))
          return false;
        return true;
      }),
    }))
    .filter((e) => e.capabilities.length);
  return { ac, sensor, battery, other };
}

export function warnings(device: Device) {
  const alerts = new Set<string>();
  if (device.lifecycle !== "ready" && device.lifecycle !== "unavailable") alerts.add(device.lifecycle);
  for (const e of device.endpoints) {
    for (const c of e.capabilities) {
      if (c.pending) alerts.add("Command pending");
      if (typeof c.value === "number" && ((c.min !== null && c.value < c.min) || (c.max !== null && c.value > c.max))) {
        alerts.add(`${label(c)} out of range`);
      }
      if (
        c.id === CAP.batteryPercent &&
        typeof c.value === "number" &&
        c.value <= 15 &&
        findCapability(e, CAP.chargeState)?.value !== "not_present" &&
        findCapability(e, CAP.chargeState)?.value !== "charging"
      )
        alerts.add("Low battery");
      const warning = c.choices.find((choice) => choice.warning && choice.value === c.value);
      if (warning) alerts.add(`${label(c)} · ${warning.label}`);
    }
  }
  return [...alerts];
}

export function describeCommand(c: Capability | undefined, detail: string) {
  const match = /^set (\w+)(?:\((.*)\))?$/.exec(detail);
  if (!c || !match) return "Command";
  const [, kind, raw] = match;
  if (kind === "Null") return c.id === CAP.fanSpeed ? "Set fan to auto" : `Clear ${label(c)}`;
  const value = kind === "Bool" ? raw === "true" : kind === "Text" ? raw : Number(raw);
  return `Set ${label(c)} to ${display(c, value)}`;
}
