import { useState } from "react";
import { ApiError, api, type Capability, type Device, type Endpoint, type Point, type Scalar, type Telemetry } from "./api";
import { Sparkline } from "./ClimateChart";
import { extent } from "./chart";
import { ago, time, timeWithSeconds } from "./format";
import { display, label, numeric } from "./model";

interface Props {
  device: Device;
  endpoint: Endpoint;
  token: string;
  disabled: boolean;
  history?: Telemetry;
  failed: boolean;
  now: number;
  onSent: () => void;
  onUnauthorized: () => void;
}

function Trend({ c, endpoint, history, failed }: Pick<Props, "endpoint" | "history" | "failed"> & { c: Capability }) {
  const [cursor, setCursor] = useState<Point | null>(null);
  const points = history?.series.find((s) => s.endpoint === endpoint.number && s.capability === c.id)?.points ?? [];
  const range = extent(points);
  if (!history || !range) {
    return (
      <p className="quiet small">
        {failed ? "History unavailable" : history ? "No readings in this range" : "Loading history…"}
      </p>
    );
  }
  return (
    <div className="trend">
      <Sparkline points={points} from={history.from} to={history.to} bucketMs={history.bucket_ms} inspect={setCursor} />
      <div className="quiet small figures">
        {cursor ? (
          <>
            <span>{timeWithSeconds(cursor.t)}</span>
            <span>Avg {display(c, cursor.v)}</span>
          </>
        ) : (
          <>
            <span>{time(history.from)}</span>
            <span>{display(c, range[0])} – {display(c, range[1])}</span>
            <span>{time(history.to)}</span>
          </>
        )}
      </div>
    </div>
  );
}

function Control({ c, send, disabled }: { c: Capability; send: (value: Scalar) => void; disabled: boolean }) {
  const options = c.choices.length
    ? c.choices
    : c.type === "bool"
      ? [
          { value: true, label: "On" },
          { value: false, label: "Off" },
        ]
      : [];
  return (
    <fieldset className="generic-controls" aria-label={label(c)} disabled={disabled}>
      {options.length ? (
        options.map((choice) => (
          <button
            className="chip"
            key={String(choice.value)}
            aria-pressed={choice.value === c.value}
            onClick={() => send(choice.value)}
          >
            {choice.label}
          </button>
        ))
      ) : (
        <form
          onSubmit={(event) => {
            event.preventDefault();
            const input = event.currentTarget.elements.namedItem("value") as HTMLInputElement;
            send(numeric(c) ? input.valueAsNumber : input.value);
          }}
        >
          <input
            name="value"
            type={numeric(c) ? "number" : "text"}
            required
            aria-label={`New ${label(c)}`}
            placeholder={c.value === null ? "" : String(c.value)}
            min={c.min ?? undefined}
            max={c.max ?? undefined}
            step={c.type === "int" ? 1 : "any"}
          />
          <button className="button" type="submit">
            Set
          </button>
        </form>
      )}
      {c.nullable && (
        <button className="chip" onClick={() => send(null)}>
          Clear
        </button>
      )}
    </fieldset>
  );
}

export function EndpointPanel(props: Props) {
  const { endpoint, device, token, now } = props;
  const [sending, setSending] = useState<string>();
  const [message, setMessage] = useState("");
  const disabled = props.disabled || !!sending || endpoint.capabilities.some((c) => c.pending);

  const send = async (c: Capability, next: Scalar) => {
    if (disabled || !c.can_set) return;
    setSending(c.id);
    setMessage("");
    try {
      const result = await api.set(token, device.id, endpoint.number, c.id, next);
      setMessage(
        result.status === "failed"
          ? result.failure || "Command failed."
          : result.status === "pending"
            ? "Waiting for confirmation…"
            : `${label(c)} command sent.`,
      );
    } catch (error) {
      if (error instanceof ApiError && error.status === 401) props.onUnauthorized();
      else setMessage(error instanceof ApiError ? error.message : "Command failed.");
    } finally {
      setSending(undefined);
      props.onSent();
    }
  };

  return (
    <section className="panel endpoint">
      <header className="panel-head">
        <div>
          <h2>{endpoint.label || `Endpoint ${endpoint.number}`}</h2>
          {endpoint.capabilities.some((c) => c.id === "x.host.agents") && (
            <p className="quiet">
              Top-level coding CLIs, including idle processes and Conol backends. Child workers and known helpers are excluded.
            </p>
          )}
        </div>
        <span className="quiet small">{endpoint.label && `Endpoint ${endpoint.number}`}</span>
      </header>
      <div className="metrics">
        {endpoint.capabilities.map((c) => (
          <div key={c.id} className="metric" aria-busy={sending === c.id || c.pending}>
            <div className="quiet" title={c.id}>
              {label(c)}
            </div>
            <strong className="figures">{display(c)}</strong>
            <p className="quiet small">
              {c.fidelity === "assumed" ? "Assumed" : "Reported"} ·{" "}
              {c.reported_at ? ago(c.reported_at, now) : "No reading"}
            </p>
            {numeric(c) && <Trend c={c} endpoint={endpoint} history={props.history} failed={props.failed} />}
            {c.can_set && <Control c={c} disabled={disabled} send={(value) => void send(c, value)} />}
          </div>
        ))}
      </div>
      {message && !props.disabled && (
        <p className="notice" role="status">
          {message}
        </p>
      )}
    </section>
  );
}
