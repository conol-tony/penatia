import { Provisioning } from "./Provisioning";
import { useCallback, useEffect, useState } from "react";
import { Battery } from "./Battery";
import { AcPanel } from "./AcPanel";
import { Activity } from "./Activity";
import { ApiError, api, type Device, type Capability } from "./api";
import { Climate, RangeTabs, RANGES, type Range } from "./Climate";
import { Connect } from "./Connect";
import { ago } from "./format";
import { useNow, usePoll } from "./hooks";
import { CAP, capabilities, display, findCapability, hostSummary, label, numeric, presentation, warnings } from "./model";
import { EndpointPanel } from "./EndpointPanel";

const TOKEN_KEY = "penatia.token";
const RANGE_KEY = "penatia.range";

function readStored(key: string): string | null {
  try {
    return window.localStorage.getItem(key);
  } catch {
    return null;
  }
}

function store(key: string, value: string | null) {
  try {
    if (value === null) window.localStorage.removeItem(key);
    else window.localStorage.setItem(key, value);
  } catch {
    // Private mode: the token lasts for this page only.
  }
}

const unauthorized = (error: unknown) => error instanceof ApiError && error.status === 401;

export function App() {
  const [token, setToken] = useState<string | null>(() => readStored(TOKEN_KEY));
  const [reason, setReason] = useState<string | null>(null);

  const connect = (next: string) => {
    store(TOKEN_KEY, next);
    setReason(null);
    setToken(next);
  };
  const forget = useCallback((why: string | null) => {
    store(TOKEN_KEY, null);
    setReason(why);
    setToken(null);
  }, []);

  if (!token) return <Connect reason={reason} onConnected={connect} />;
  return (
    <Dashboard
      key={token}
      token={token}
      onForget={() => forget(null)}
      onUnauthorized={() => forget("The stored token is no longer accepted. Paste the current one.")}
    />
  );
}

function Dashboard(props: { token: string; onForget: () => void; onUnauthorized: () => void }) {
  const { token, onUnauthorized } = props;
  const now = useNow();
  const registry = usePoll("devices", 4000, (signal) => api.devices(token, signal));
  const [hash, setHash] = useState(location.hash);
  useEffect(() => {
    const navigate = () => {
      setHash(location.hash);
      window.scrollTo(0, 0);
    };
    window.addEventListener("hashchange", navigate);
    return () => window.removeEventListener("hashchange", navigate);
  }, []);
  useEffect(() => {
    if (unauthorized(registry.error)) onUnauthorized();
  }, [registry.error, onUnauthorized]);

  const devices = registry.data;
  const id = /^#\/devices\/(\d+)$/.exec(hash)?.[1];
  const selected = devices?.find((d) => String(d.id) === id);
  const failed = registry.error !== undefined;
  const link = failed ? "offline" : devices ? "live" : "connecting";
  useEffect(() => {
    document.title = `${selected?.name ?? "Overview"} · Penatia`;
  }, [selected?.name]);
  useEffect(() => {
    document.querySelector('nav [aria-current="page"]')?.scrollIntoView({ block: "nearest", inline: "nearest" });
  }, [id, selected?.id]);

  return (
    <div className="app">
      <header className="top">
        <a className="brand" href="#/">
          <img src="/favicon.svg" width="32" height="32" alt="" />
          <span className="brand-name">Penatia</span>
        </a>
        <div className="top-right">
          <span className={`link-state link-${link}`} role="status">
            <span className="link-dot" aria-hidden="true" />
            {failed ? "Gateway offline" : devices ? "Gateway online" : "Connecting"}
          </span>
          <button type="button" className="button button-quiet" onClick={props.onForget}>
            Forget token
          </button>
        </div>
      </header>
      <div className="workspace">
        <nav className="rail" aria-label="Devices">
          <a href="#/" aria-current={!id ? "page" : undefined}>
            <svg
              width="16"
              height="16"
              viewBox="0 0 16 16"
              fill="none"
              stroke="currentColor"
              strokeWidth="1.4"
              aria-hidden="true"
            >
              <path d="M1 1h5v5H1zM10 1h5v5h-5zM1 10h5v5H1zM10 10h5v5h-5z" />
            </svg>
            Overview
          </a>
          <div className="rail-label">
            Devices <span>{devices?.length}</span>
          </div>
          {devices?.map((device) => (
            <a key={device.id} href={`#/devices/${device.id}`} aria-current={device === selected ? "page" : undefined}>
              <span className={`link-dot ${device.availability}`} title={availability[device.availability]} />
              <span>{device.name}</span>
            </a>
          ))}
        </nav>
        <main>
          {failed && (
            <p className="notice notice-problem" role="alert">
              The gateway is unreachable. Retrying automatically.
              {registry.at && ` Showing results from ${ago(registry.at, now)}.`}
            </p>
          )}
          {!devices ? (
            !failed && <p className="quiet">Loading devices…</p>
          ) : !devices.length ? (
            <section className="empty panel">
              <h1>No devices yet</h1>
              <p className="quiet">Devices appear here when a plugin registers them and your token has access.</p>
            </section>
          ) : !id ? (
            <Overview devices={devices} now={now} connected={!failed} />
          ) : selected ? (
            <DevicePage
              key={selected.id}
              device={selected}
              token={token}
              now={now}
              connected={!failed}
              reload={registry.reload}
              onUnauthorized={onUnauthorized}
            />
          ) : (
            <section className="empty panel">
              <h1>Device no longer visible</h1>
              <a href="#/">Return to overview</a>
            </section>
          )}
          {devices && (!id || selected) && (
            <Provisioning key={"provisioning-" + (id ?? "overview")} token={token} devices={devices} selected={selected} reload={registry.reload} />
          )}
        </main>
      </div>
    </div>
  );
}

const availability = { available: "Online", unavailable: "Offline", unknown: "Unknown" };

function Status({ device, now }: { device: Device; now: number }) {
  const latest = capabilities(device).reduce((last, c) => Math.max(last, c.reported_at ?? 0), 0);
  return (
    <div className="status figures">
      <span className={`link-dot ${device.availability}`} />
      {availability[device.availability]}
      <span className="quiet" title={latest ? new Date(latest).toLocaleString() : undefined}>
        {latest ? `Last seen ${ago(latest, now)}` : "Never reported"}
      </span>
    </div>
  );
}

function Alerts({ device }: { device: Device }) {
  const alerts = warnings(device);
  return alerts.length ? <p className="alert-text">{alerts.join(" · ")}</p> : null;
}

function Overview({ devices, now, connected }: { devices: Device[]; now: number; connected: boolean }) {
  const online = devices.filter((d) => d.availability === "available").length;
  const attention = devices.filter((d) => d.availability !== "available" || warnings(d).length).length;
  return (
    <>
      <header className="page-title">
        <div>
          <h1>Overview</h1>
          <p className="quiet">
            {online} of {devices.length} online
            {attention > 0 && ` · ${attention} ${attention === 1 ? "needs" : "need"} attention`}
          </p>
        </div>
      </header>
      <div className="tiles">
        {devices.map((device) => {
          const { sensor, battery, ac } = presentation(device);
          const all = capabilities(device);
          const host = hostSummary.map((id) => all.find((c) => c.id === id)).filter((c): c is Capability => !!c);
          const priority = [
            findCapability(sensor, CAP.temperature),
            findCapability(sensor, CAP.humidity),
            findCapability(ac, CAP.power),
            ...all.filter((c) => numeric(c) && !c.writable),
            ...all,
          ];
          const readings = host.length ? host : [...new Set(priority.filter((c): c is Capability => !!c && c.value !== null))].slice(0, 3);
          return (
            <a className="panel tile" key={device.id} href={`#/devices/${device.id}`}>
              <header>
                <div>
                  <h2>{device.name}</h2>
                  <Status device={device} now={now} />
                </div>
                <svg
                  width="20"
                  height="20"
                  viewBox="0 0 20 20"
                  fill="none"
                  stroke="currentColor"
                  strokeWidth="1.7"
                  aria-hidden="true"
                >
                  <path d="M3 10h14m-6-6 6 6-6 6" />
                </svg>
              </header>
              <Alerts device={device} />
              {readings.length ? (
                <dl className={host.length ? "host-summary" : undefined}>
                  {readings.map((c, i) => (
                    <div key={i} data-cap={c.id}>
                      <dt>
                        {all.some((other) => other !== c && other.id === c.id)
                          ? device.endpoints.find((e) => e.capabilities.includes(c))?.label + " · "
                          : ""}
                        {label(c)}
                      </dt>
                      <dd>{display(c)}</dd>
                    </div>
                  ))}
                </dl>
              ) : (
                <p className="quiet">No readings yet</p>
              )}
              <footer>
                <span>{device.model || device.vendor || device.plugin}</span>
                <Battery sensor={battery} live={connected && device.availability === "available"} />
              </footer>
            </a>
          );
        })}
      </div>
    </>
  );
}

function initialRange(): Range {
  const stored = readStored(RANGE_KEY);
  return RANGES.find((range) => range.key === stored) ?? RANGES[1];
}

function DevicePage(props: {
  device: Device;
  token: string;
  now: number;
  connected: boolean;
  reload: () => void;
  onUnauthorized: () => void;
}) {
  const { device, token, now } = props;
  const { sensor, battery, ac, other } = presentation(device);
  const live = props.connected && device.availability === "available";
  const disabled = !live || device.lifecycle !== "ready";
  const [range, setRange] = useState<Range>(initialRange);
  const series = other
    .flatMap((e) => e.capabilities)
    .filter(numeric)
    .map((c) => c.id);
  if (sensor) series.push(CAP.temperature, CAP.humidity, CAP.pressure);
  const ids = [...new Set(series)];
  const telemetry = usePoll(`telemetry:${device.id}:${range.key}:${ids.join(",")}`, 10_000, async (signal) => {
    if (!ids.length) return undefined;
    const to = Date.now();
    return api.telemetry(token, device.id, ids, to - range.ms, to, range.buckets, signal);
  });
  const audit = usePoll(`audit:${device.id}`, 10_000, (signal) => api.audit(token, device.id, signal));
  const pickRange = (next: Range) => {
    store(RANGE_KEY, next.key);
    setRange(next);
  };
  const actions = {
    device,
    token,
    disabled,
    onUnauthorized: props.onUnauthorized,
    onSent: () => {
      props.reload();
      audit.reload();
    },
  };
  const history = telemetry.data;

  return (
    <>
      <header className="page-title">
        <div>
          <h1>{device.name}</h1>
          <Status device={device} now={now} />
          <p className="quiet small">
            {device.model || device.vendor || device.plugin} · Device {device.id}
          </p>
          <Alerts device={device} />
        </div>
        <Battery sensor={battery} live={live} />
        {!sensor && ids.length > 0 && <RangeTabs range={range} onRange={pickRange} />}
      </header>
      {device.availability !== "available" && (
        <p role="status" className="notice">
          {device.availability === "unavailable"
            ? "Device offline. Showing last known values."
            : "Waiting for the device to report."}{" "}
          Controls are disabled.
        </p>
      )}
      {!capabilities(device).length && <p className="notice">No visible capabilities.</p>}
      <div className={ac && sensor ? "layout" : "stack"}>
        {sensor && (
          <Climate
            sensor={sensor}
            telemetry={history && { ...history, series: history.series.filter((s) => s.endpoint === sensor.number) }}
            telemetryFailed={telemetry.error !== undefined}
            range={range}
            onRange={pickRange}
            now={now}
            live={live}
          />
        )}
        {ac && (
          <div className="slot-ac">
            <AcPanel {...actions} ac={ac} />
          </div>
        )}
        {other.map((endpoint) => (
          <EndpointPanel
            key={endpoint.number}
            {...actions}
            endpoint={endpoint}
            history={history}
            failed={telemetry.error !== undefined}
            now={now}
          />
        ))}
        <Activity device={device} records={audit.data} failed={audit.error !== undefined} now={now} />
      </div>
    </>
  );
}
