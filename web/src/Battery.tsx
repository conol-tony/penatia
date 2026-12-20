import type { Endpoint } from "./api";
import { CAP, asNumber, findCapability } from "./model";

const labels: Record<string, string> = {
  charging: "Charging",
  discharging: "On battery",
  full: "Full",
  not_charging: "Not charging",
  not_present: "No battery",
  unknown: "Status unknown",
};

export function Battery({ sensor, live }: { sensor?: Endpoint; live: boolean }) {
  const percent = asNumber(findCapability(sensor, CAP.batteryPercent)?.value);
  const mv = asNumber(findCapability(sensor, CAP.batteryMv)?.value);
  const state = findCapability(sensor, CAP.chargeState)?.value;
  if (percent === null && typeof state !== "string") return null;

  const absent = state === "not_present";
  const charging = live && state === "charging";
  const low = live && !charging && percent !== null && percent <= 15;
  const label = typeof state === "string" ? labels[state] ?? labels.unknown : labels.unknown;
  const level = percent === null ? "—" : `${percent}%`;
  const detail = mv === null ? "" : ` · ${mv} mV`;
  return (
    <span
      className={`battery figures${low ? " battery-low" : ""}${live ? "" : " battery-stale"}`}
      title={`Remote battery · ${absent ? label : "Estimated " + level + " · " + label}${detail}`}
    >
      <svg width="28" height="16" viewBox="0 0 28 16" fill="currentColor" aria-hidden="true">
        <rect x="1" y="1.5" width="23" height="13" rx="3" stroke="currentColor" strokeWidth="1.5" fill="none" />
        <rect x="26" y="5" width="2" height="6" rx="1" />
        {percent !== null && !absent && <rect x="3.5" y="4" width={18 * percent / 100} height="8" rx="1" />}
      </svg>
      {charging && (
        <svg width="11" height="16" viewBox="0 0 11 16" fill="currentColor" aria-hidden="true">
          <path d="M7.2 0 0 9h4.1L3 16l8-10H6.7z" />
        </svg>
      )}
      {!absent && <span>{level}</span>}
      <span className="quiet">{live ? label : "Last reading"}</span>
    </span>
  );
}
