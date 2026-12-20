import { useCallback, useEffect, useState } from "react";
import { Battery } from "./Battery";
import { AcPanel, AcSkeleton } from "./AcPanel";
import { Activity } from "./Activity";
import { ApiError, api } from "./api";
import { Climate, RANGES, type Range } from "./Climate";
import { Connect } from "./Connect";
import { ago } from "./format";
import { useNow, usePoll } from "./hooks";
import { CAP, type Home, findCapability, findHome } from "./model";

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

type Link = "connecting" | "live" | "stale" | "silent" | "offline";

const LINK_LABEL: Record<Link, string> = {
  connecting: "Connecting",
  live: "Live",
  stale: "Waiting for a reading",
  silent: "Remote not answering",
  offline: "Gateway unreachable",
};

function Dashboard(props: { token: string; onForget: () => void; onUnauthorized: () => void }) {
  const { token, onUnauthorized } = props;
  const now = useNow();
  const devices = usePoll("devices", 4000, (signal) => api.devices(token, signal));
  const home = devices.data ? findHome(devices.data) : undefined;

  useEffect(() => {
    if (unauthorized(devices.error)) onUnauthorized();
  }, [devices.error, onUnauthorized]);

  const readAt = findCapability(home?.sensor, CAP.temperature)?.reported_at ?? null;
  const link: Link =
    devices.error !== undefined
      ? "offline"
      : !devices.data
        ? "connecting"
        : home && home.device.availability !== "available"
          ? "silent"
          : readAt !== null && now - readAt < 35_000
            ? "live"
            : "stale";

  return (
    <div className="app">
      <header className="top">
        <div className="brand">
          <span className="brand-name">Penatia</span>
          {home && (
            <span className="brand-device">
              {home.device.name}
              {home.device.model && <span className="quiet"> {home.device.model}</span>}
            </span>
          )}
        </div>
        <div className="top-right">
          <Battery sensor={home?.sensor} live={link === "live"} />
          <span className={`link-state link-${link}`} role="status">
            <span className="link-dot" aria-hidden="true" />
            {LINK_LABEL[link]}
            {link === "live" && devices.at && <span className="quiet figures"> updated {ago(devices.at, now)}</span>}
          </span>
          <button type="button" className="button button-quiet" onClick={props.onForget}>
            Forget token
          </button>
        </div>
      </header>

      {link === "offline" && (
        <p className="notice notice-problem banner" role="alert">
          The gateway is not answering. Trying again every few seconds.
          {devices.data && devices.at ? ` Showing what it said ${ago(devices.at, now)}.` : ""}
        </p>
      )}
      {link === "silent" && (
        <p className="notice banner" role="status">
          The remote is not answering the gateway. Check the board’s power and WiFi connection. Values below are the last ones known.
        </p>
      )}

      {devices.data && !home ? (
        <main className="empty">
          <h1>No devices yet</h1>
          <p className="quiet">The gateway is running, but no plugin has declared a device with a room sensor.</p>
        </main>
      ) : (
        <Rooms token={token} home={home} now={now} live={link === "live"} reloadDevices={devices.reload} onUnauthorized={onUnauthorized} />
      )}
    </div>
  );
}

function initialRange(): Range {
  const stored = readStored(RANGE_KEY);
  return RANGES.find((range) => range.key === stored) ?? RANGES[1];
}

function Rooms(props: {
  token: string;
  home: Home | undefined;
  now: number;
  live: boolean;
  reloadDevices: () => void;
  onUnauthorized: () => void;
}) {
  const { token, home } = props;
  const [range, setRange] = useState<Range>(initialRange);
  const deviceId = home?.device.id;

  const telemetry = usePoll(`telemetry:${deviceId ?? "none"}:${range.key}`, 10_000, async (signal) => {
    if (deviceId === undefined) return undefined;
    const to = Date.now();
    return api.telemetry(token, deviceId, [CAP.temperature, CAP.humidity, CAP.pressure], to - range.ms, to, range.buckets, signal);
  });
  const audit = usePoll(`audit:${deviceId ?? "none"}`, 10_000, async (signal) =>
    deviceId === undefined ? undefined : api.audit(token, signal),
  );

  const pickRange = (next: Range) => {
    store(RANGE_KEY, next.key);
    setRange(next);
  };
  const afterCommand = () => {
    props.reloadDevices();
    audit.reload();
  };

  return (
    <main className="layout">
      <Climate
        sensor={home?.sensor}
        telemetry={telemetry.data}
        telemetryFailed={telemetry.error !== undefined}
        range={range}
        onRange={pickRange}
        now={props.now}
        live={props.live}
      />
      <div className="slot-ac">
        {home?.ac ? (
          <AcPanel device={home.device} ac={home.ac} token={token} onSent={afterCommand} onUnauthorized={props.onUnauthorized} />
        ) : home ? null : (
          <AcSkeleton />
        )}
      </div>
      <Activity records={audit.data} failed={audit.error !== undefined} now={props.now} />
    </main>
  );
}
