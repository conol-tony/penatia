import { useEffect, useRef, useState } from "react";
import { ApiError, type Device, type Endpoint, type Scalar, api } from "./api";
import { fixed } from "./format";
import { CAP, SWING, asNumber, featureIds, findCapability, label } from "./model";

interface Props {
  device: Device;
  ac: Endpoint;
  token: string;
  disabled: boolean;
  /** A command finished, one way or the other: read state and audit again. */
  onSent: () => void;
  onUnauthorized: () => void;
}

interface Option<T> {
  value: T;
  label: string;
  /** For screen readers when the label alone is too short ("3"). */
  name?: string;
}

function Segmented<T extends Scalar>(props: {
  label: string;
  options: readonly Option<T>[];
  value: Scalar | undefined;
  disabled: boolean;
  sending: Scalar | undefined;
  onPick: (value: T) => void;
}) {
  return (
    <div className="segmented" role="group" aria-label={props.label}>
      {props.options.map((option) => (
        <button
          key={String(option.value)}
          type="button"
          className="segment"
          aria-pressed={props.value === option.value}
          aria-label={option.name}
          data-sending={props.sending === option.value || undefined}
          disabled={props.disabled}
          onClick={() => props.value !== option.value && props.onPick(option.value)}
        >
          {option.label}
        </button>
      ))}
    </div>
  );
}

const FAN_OPTIONS: Option<number | null>[] = [
  { value: null, label: "Auto", name: "Fan auto" },
  ...[1, 2, 3, 4, 5].map((speed) => ({ value: speed, label: String(speed), name: `Fan speed ${speed}` })),
];

export function AcPanel({ device, ac, token, disabled, onSent, onUnauthorized }: Props) {
  // One command at a time: the remote takes them one by one anyway.
  const [sending, setSending] = useState<{ capability: string; value: Scalar } | null>(null);
  const [problem, setProblem] = useState<string | null>(null);
  const [draft, setDraft] = useState<number | null>(null);
  const settle = useRef<number | undefined>(undefined);

  const value = (id: string) => findCapability(ac, id)?.value;
  const power = value(CAP.power);
  const setpointCapability = findCapability(ac, CAP.setpoint);
  const setpoint = asNumber(setpointCapability?.value);
  const mode = value(CAP.mode);
  const fan = value(CAP.fanSpeed);
  const fanQuiet = value(CAP.fanQuiet) === true;
  const swing = asNumber(value(CAP.swing));
  const features = ac.capabilities.filter((c) => featureIds.includes(c.id) && c.type === "bool" && c.can_set);
  const busy = disabled || sending !== null || ac.capabilities.some((c) => c.pending);

  const send = async (capability: string, next: Scalar) => {
    if (busy) return;
    setSending({ capability, value: next });
    setProblem(null);
    try {
      const result = await api.set(token, device.id, ac.number, capability, next);
      if (result.status === "failed") {
        setProblem(`The remote did not confirm the command: ${result.failure ?? "no reason given"}.`);
      } else if (result.status === "pending") {
        setProblem("The remote has not answered yet. The activity list will show how it ends.");
      }
    } catch (error) {
      if (error instanceof ApiError && error.status === 401) return onUnauthorized();
      setProblem(
        error instanceof ApiError
          ? error.status === 403
            ? "This token is not allowed to control the device."
            : error.status === 0
              ? "The gateway cannot be reached. Nothing was sent."
              : `The gateway refused the command: ${error.message}.`
          : "The command could not be sent.",
      );
    } finally {
      setSending(null);
      onSent();
    }
  };

  // Tapping + three times sends one infrared frame, not three.
  const nudge = (delta: number) => {
    const base = draft ?? setpoint;
    if (base === null) return;
    const lo = setpointCapability?.min ?? 18;
    const hi = setpointCapability?.max ?? 32;
    const next = Math.min(hi, Math.max(lo, Math.round((base + delta) * 2) / 2));
    setDraft(next);
    window.clearTimeout(settle.current);
    settle.current = window.setTimeout(() => {
      if (next !== setpoint) void send(CAP.setpoint, next);
      else setDraft(null);
    }, 700);
  };
  useEffect(() => {
    if (busy) setDraft(null);
    return () => window.clearTimeout(settle.current);
  }, [busy]);
  // Let go of the draft once the gateway shows it, or once sending it failed.
  useEffect(() => {
    if (draft !== null && !busy && (draft === setpoint || problem !== null)) setDraft(null);
  }, [draft, busy, setpoint, problem]);

  const shownSetpoint = draft ?? setpoint;
  const sendingOf = (capability: string) => (sending?.capability === capability ? sending.value : undefined);
  const lo = setpointCapability?.min ?? 18;
  const hi = setpointCapability?.max ?? 32;

  return (
    <section className="panel ac" aria-labelledby="ac-title" aria-busy={busy}>
      <header className="panel-head">
        <div>
          <h2 id="ac-title">Air conditioner</h2>
          <p className="quiet">
            <span className="tag tag-assumed">Assumed</span>
            What the remote last sent. Infrared goes one way, so the unit cannot confirm it.
          </p>
        </div>
      </header>

      <div className="control control-power">
        <div>
          <div className="control-label">Power</div>
          <div className="control-state">{power === true ? "On" : power === false ? "Off" : "Unknown"}</div>
        </div>
        <button
          type="button"
          className={`button ${power === true ? "" : "button-primary"}`}
          disabled={busy || typeof power !== "boolean"}
          data-sending={sendingOf(CAP.power) !== undefined || undefined}
          onClick={() => void send(CAP.power, !power)}
        >
          {power === true ? "Turn off" : "Turn on"}
        </button>
      </div>

      <div className="control control-setpoint">
        <div className="control-label" id="setpoint-label">
          Cooling setpoint
        </div>
        <div className="stepper" role="group" aria-labelledby="setpoint-label">
          <button
            type="button"
            className="step"
            aria-label="Lower setpoint by 0.5 degrees"
            disabled={busy || shownSetpoint === null || shownSetpoint <= lo}
            onClick={() => nudge(-0.5)}
          >
            <svg viewBox="0 0 16 16" aria-hidden="true">
              <path d="M3.5 8h9" />
            </svg>
          </button>
          <output className="setpoint" data-draft={draft !== null || undefined} aria-live="polite">
            <span className="figures">{fixed(shownSetpoint)}</span>
            <span className="setpoint-unit">°C</span>
          </output>
          <button
            type="button"
            className="step"
            aria-label="Raise setpoint by 0.5 degrees"
            disabled={busy || shownSetpoint === null || shownSetpoint >= hi}
            onClick={() => nudge(0.5)}
          >
            <svg viewBox="0 0 16 16" aria-hidden="true">
              <path d="M3.5 8h9M8 3.5v9" />
            </svg>
          </button>
        </div>
        <div className="control-hint figures">
          {draft !== null && !busy
            ? "Sending when you stop"
            : busy && sending?.capability === CAP.setpoint
              ? "Sending"
              : `${lo} to ${hi} °C`}
        </div>
      </div>

      <div className="control">
        <div className="control-label">Mode</div>
        <Segmented
          label="Mode"
          options={findCapability(ac, CAP.mode)!.choices}
          value={mode}
          disabled={busy}
          sending={sendingOf(CAP.mode)}
          onPick={(next) => void send(CAP.mode, next)}
        />
      </div>

      <div className="control">
        <div className="control-label">
          Fan
          {fanQuiet && <span className="quiet"> Quiet is on</span>}
        </div>
        <Segmented
          label="Fan speed"
          options={FAN_OPTIONS}
          value={fanQuiet ? undefined : fan}
          disabled={busy}
          sending={sendingOf(CAP.fanSpeed)}
          onPick={(next) => void send(CAP.fanSpeed, next)}
        />
      </div>

      <div className="control">
        <div className="control-label">Swing</div>
        <div className="chips">
          {(
            [
              ["Up and down", SWING.upDown],
              ["Left and right", SWING.leftRight],
            ] as const
          ).map(([label, bit]) => (
            <button
              key={bit}
              type="button"
              className="chip"
              aria-pressed={swing !== null && (swing & bit) !== 0}
              disabled={busy || swing === null}
              onClick={() => void send(CAP.swing, (swing ?? 0) ^ bit)}
            >
              {label}
            </button>
          ))}
        </div>
      </div>

      {features.length > 0 && (
        <details className="control extras">
          <summary className="control-label">
            Extras
            <span className="quiet">
              {" · "}
              {features.filter((f) => f.value === true).map((f) => label(f)).join(", ") || "none on"}
            </span>
          </summary>
          <div className="chips">
            {features.map((feature) => (
              <button
                key={feature.id}
                type="button"
                className="chip"
                aria-pressed={feature.value === true}
                disabled={busy || typeof feature.value !== "boolean"}
                onClick={() => void send(feature.id, !feature.value)}
              >
                {label(feature)}
              </button>
            ))}
          </div>
        </details>
      )}

      {problem && (
        <p className="notice notice-problem" role="alert">
          {problem}
          <button type="button" className="link" onClick={() => setProblem(null)}>
            Dismiss
          </button>
        </p>
      )}
    </section>
  );
}
