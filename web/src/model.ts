// What the UI knows about the capabilities it draws. Ids are Matter
// cluster/attribute pairs, or `x.daikin.*` extensions.

import type { Capability, Device, Endpoint, Scalar } from "./api";

export const CAP = {
  power: "0x0006/0x0000",
  setpoint: "0x0201/0x0011",
  mode: "0x0201/0x001c",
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

export const MODES = [
  { value: 3, label: "Cool" },
  { value: 8, label: "Dry" },
  { value: 7, label: "Fan" },
] as const;

export const SWING = { leftRight: 1, upDown: 2 } as const;

const FEATURE_NAMES: Record<string, string> = {
  "x.daikin.powerful": "Powerful",
  "x.daikin.econo": "Econo",
  "x.daikin.outdoor-quiet": "Quiet outdoor unit",
  "x.daikin.intelligent-eye": "Intelligent Eye",
  "x.daikin.comfort-airflow": "Comfort airflow",
};

export function featureName(id: string): string | undefined {
  return FEATURE_NAMES[id];
}

export function findCapability(endpoint: Endpoint | undefined, id: string): Capability | undefined {
  return endpoint?.capabilities.find((capability) => capability.id === id);
}

export interface Home {
  device: Device;
  sensor: Endpoint | undefined;
  ac: Endpoint | undefined;
}

/** The first device with a room sensor or an air conditioner on it. */
export function findHome(devices: Device[]): Home | undefined {
  for (const device of devices) {
    const sensor = device.endpoints.find((e) => findCapability(e, CAP.temperature));
    const ac = device.endpoints.find((e) => findCapability(e, CAP.setpoint));
    if (sensor || ac) return { device, sensor, ac };
  }
  return undefined;
}

export function asNumber(value: Scalar | undefined): number | null {
  return typeof value === "number" ? value : null;
}

/** What a command did, in words: "Set cooling setpoint to 25.5 °C". */
export function describeCommand(capability: string, detail: string): string {
  const match = /^set (\w+)(?:\((.*)\))?$/.exec(detail);
  const kind = match?.[1];
  const raw = match?.[2] ?? "";
  const number = kind === "Int" || kind === "Float" ? Number(raw) : null;
  const on = kind === "Bool" ? raw === "true" : null;

  switch (capability) {
    case CAP.power:
      return on === null ? "Switch power" : on ? "Turn on" : "Turn off";
    case CAP.setpoint:
      return number === null ? "Set cooling setpoint" : `Set cooling setpoint to ${number.toFixed(1)} °C`;
    case CAP.mode: {
      const mode = MODES.find((m) => m.value === number);
      return `Set mode to ${mode ? mode.label.toLowerCase() : raw}`;
    }
    case CAP.fanSpeed:
      return number === null ? "Set fan to auto" : `Set fan to speed ${number}`;
    case CAP.swing: {
      if (number === null) return "Set swing";
      const parts = [
        number & SWING.upDown ? "up and down" : null,
        number & SWING.leftRight ? "left and right" : null,
      ].filter(Boolean);
      return parts.length ? `Swing ${parts.join(", ")}` : "Stop swing";
    }
    default: {
      const name = featureName(capability) ?? capability;
      return on === null ? `Set ${name}` : `Turn ${name} ${on ? "on" : "off"}`;
    }
  }
}
