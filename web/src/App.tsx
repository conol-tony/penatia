import { DeviceSettings, Provisioning, discoveryActive, useProvisioning } from "./Provisioning";
import { type ReactNode, useCallback, useEffect, useRef, useState } from "react";
import { Battery } from "./Battery";
import { AcPanel } from "./AcPanel";
import { Activity } from "./Activity";
import { ApiError, api, type Device, type Capability } from "./api";
import { nearest } from "./chart";
import { ClimateHistory, ClimateNow } from "./Climate";
import { Connect } from "./Connect";
import { ago, bytes, fixed, percent, time, timeWithSeconds } from "./format";
import { useNow, usePoll } from "./hooks";
import { CAP, capabilities, display, findCapability, label, numeric, presentation, warnings } from "./model";
import { EndpointPanel } from "./EndpointPanel";
import {
  AGENT_PREFIX,
  HOST,
  agentKinds,
  deviceSignals,
  diskUsedPercent,
  hostCapabilities,
  identity,
  isHost,
  offenders,
  reading,
  recentMean,
  signal,
  swapPercent,
  worst,
} from "./host";
import { AllReadings, HostView, Mark, Verdict, points, windowOf } from "./HostView";
import { type Cursor, MiniTrend } from "./TimeChart";
import { RANGES, type Range, Toolbar } from "./Toolbar";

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

const availability = { available: "Online", unavailable: "Offline", unknown: "Unknown" };

function writable(device: Device) {
  return capabilities(device).some((c) => c.writable);
}

function Dashboard(props: { token: string; onForget: () => void; onUnauthorized: () => void }) {
  const { token, onUnauthorized } = props;
  const now = useNow();
  const registry = usePoll("devices", 4000, (signal) => api.devices(token, signal));
  const provisioning = useProvisioning(token);
  const [hash, setHash] = useState(location.hash);
  const [cpuMeans, setCpuMeans] = useState<Record<number, number | null>>({});

  const reportCpuMean = useCallback((deviceId: number, mean: number | null) => {
    setCpuMeans((prev) => {
      const prevVal = prev[deviceId] ?? null;
      if (prevVal === mean) return prev;
      if (prevVal !== null && mean !== null && Math.abs(prevVal - mean) < 0.05) return prev;
      return { ...prev, [deviceId]: mean };
    });
  }, []);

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

  const [menu, setMenu] = useState(false);
  const [switcher, setSwitcher] = useState(false);
  const menuRef = useRef<HTMLDetailsElement>(null);
  const switcherRef = useRef<HTMLDetailsElement>(null);
  useEffect(() => setSwitcher(false), [hash]);

  useEffect(() => {
    if (!menu && !switcher) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        setMenu(false);
        setSwitcher(false);
      }
    };
    const onPointer = (e: PointerEvent) => {
      const target = e.target as Node;
      if (menu && menuRef.current && !menuRef.current.contains(target)) setMenu(false);
      if (switcher && switcherRef.current && !switcherRef.current.contains(target)) setSwitcher(false);
    };
    document.addEventListener("keydown", onKey);
    document.addEventListener("pointerdown", onPointer);
    return () => {
      document.removeEventListener("keydown", onKey);
      document.removeEventListener("pointerdown", onPointer);
    };
  }, [menu, switcher]);

  return (
    <div className="app">
      <header className="top">
        <a className="brand" href="#/">
          <img src="/favicon.svg" width="32" height="32" alt="" />
          <span className="brand-name">Penatia</span>
        </a>
        <div className="top-right">
          <span className={`link-state link-${link}`} role="status" title={failed ? undefined : "Gateway online"}>
            <span className="link-dot" aria-hidden="true" />
            <span className={link === "live" ? "visually-hidden" : undefined}>
              {failed ? "Gateway offline" : devices ? "Gateway online" : "Connecting"}
            </span>
          </span>
          <details className="menu" ref={menuRef} open={menu} onToggle={(e) => setMenu(e.currentTarget.open)}>
            <summary className="button button-quiet" aria-label="Gateway menu">
              Gateway
              <svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.5" aria-hidden="true">
                <path d="m3 4.5 3 3 3-3" />
              </svg>
            </summary>
            <div className="menu-list">
              <button type="button" className="button button-quiet" onClick={props.onForget}>
                Sign out
              </button>
            </div>
          </details>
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
              <span
                className={`link-dot ${dotOf(device, !failed, cpuMeans[device.id] ?? null)}`}
                title={availability[device.availability]}
              />
              <span>{device.name}</span>
            </a>
          ))}
        </nav>
        <div className="switcher-row">
          <a href="#/" className="switcher-home" aria-current={!id ? "page" : undefined}>
            Overview
          </a>
          {devices && devices.length > 0 && (
            <details className="switcher" ref={switcherRef} open={switcher} onToggle={(e) => setSwitcher(e.currentTarget.open)}>
              <summary aria-label="Choose a device">
                {selected ? (
                  <>
                    <span className={`link-dot ${dotOf(selected, !failed, cpuMeans[selected.id] ?? null)}`} aria-hidden="true" />
                    <span className="switcher-name">{selected.name}</span>
                  </>
                ) : (
                  <span className="switcher-name">Devices · {devices.length}</span>
                )}
                <svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.5" aria-hidden="true">
                  <path d="m3 4.5 3 3 3-3" />
                </svg>
              </summary>
              <div className="switcher-list">
                {devices.map((device) => (
                  <a key={device.id} href={`#/devices/${device.id}`} aria-current={device === selected ? "page" : undefined}>
                    <span className={`link-dot ${dotOf(device, !failed, cpuMeans[device.id] ?? null)}`} aria-hidden="true" />
                    <span>{device.name}</span>
                    <span className="quiet small">{failed ? "Unknown" : availability[device.availability]}</span>
                  </a>
                ))}
              </div>
            </details>
          )}
        </div>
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
            <Overview
              devices={devices}
              now={now}
              connected={!failed}
              token={token}
              cpuMeans={cpuMeans}
              onCpuMean={reportCpuMean}
              discovery={
                discoveryActive(provisioning, devices, !failed) && (
                  <Provisioning
                    state={provisioning}
                    token={token}
                    devices={devices}
                    reload={registry.reload}
                    connected={!failed}
                  />
                )
              }
            />
          ) : selected ? (
            <DevicePage
              key={selected.id}
              device={selected}
              token={token}
              now={now}
              connected={!failed}
              reload={registry.reload}
              onUnauthorized={onUnauthorized}
              onCpuMean={reportCpuMean}
              settings={<DeviceSettings state={provisioning} device={selected} token={token} reload={registry.reload} />}
            />
          ) : (
            <section className="empty panel">
              <h1>Device no longer visible</h1>
              <a href="#/">Return to overview</a>
            </section>
          )}
          {devices && !id && (devices.length === 0 || !discoveryActive(provisioning, devices, !failed)) && (
            <Provisioning
              state={provisioning}
              token={token}
              devices={devices}
              reload={registry.reload}
              connected={!failed}
            />
          )}
        </main>
      </div>
    </div>
  );
}

function dotOf(device: Device, connected: boolean, cpuMean: number | null = null) {
  if (!connected) return "unknown";
  if (device.availability !== "available") return device.availability;
  return isHost(device) ? hostLevel(device, cpuMean) : warnings(device).length ? "warn" : "available";
}

function hostLevel(device: Device, cpuMean: number | null = null) {
  const bad = offenders(deviceSignals(device.id, hostCapabilities(device), cpuMean));
  return bad[0]?.level ?? "available";
}

function latestReport(device: Device) {
  return capabilities(device).reduce((last, c) => Math.max(last, c.reported_at ?? 0), 0);
}

/** Connectivity and freshness, once per device. */
function Status({ device, now, connected, extra }: { device: Device; now: number; connected: boolean; extra?: ReactNode }) {
  const latest = latestReport(device);
  const when = latest ? `${time(latest)} (${ago(latest, now)})` : "";
  const title = latest ? new Date(latest).toLocaleString() : undefined;
  if (!connected) {
    return (
      <div className="status figures">
        <span className="link-dot unknown" />
        Unknown — gateway unreachable
        {latest > 0 && (
          <span className="quiet" title={title}>
            Last update {when}
          </span>
        )}
      </div>
    );
  }
  return (
    <div className="status figures">
      <span className={`link-dot ${device.availability}`} />
      {availability[device.availability]}
      <span className="quiet" title={title}>
        {!latest
          ? "Never reported"
          : device.availability === "available"
            ? `updated ${ago(latest, now)}`
            : `last update ${when}`}
      </span>
      {extra}
    </div>
  );
}

function Alerts({ device }: { device: Device }) {
  const alerts = warnings(device);
  return alerts.length ? (
    <p className="alert-text">
      <Mark level="warn" /> {alerts.join(" · ")}
    </p>
  ) : null;
}

function Overview(props: {
  devices: Device[];
  now: number;
  connected: boolean;
  token: string;
  cpuMeans: Record<number, number | null>;
  onCpuMean: (deviceId: number, mean: number | null) => void;
  discovery: ReactNode;
}) {
  const { devices, now, connected, cpuMeans } = props;
  const reasons = devices
    .map((d) => {
      const cpuMean = cpuMeans[d.id] ?? null;
      const why =
        d.availability === "unavailable"
          ? [`Offline since ${latestReport(d) ? time(latestReport(d)) : "first start"}`, ...warnings(d, cpuMean)]
          : d.availability === "unknown"
            ? ["Waiting for the first report"]
            : warnings(d, cpuMean);
      const sev: "crit" | "warn" =
        d.availability === "unavailable" ||
        (isHost(d) && worst(deviceSignals(d.id, hostCapabilities(d), cpuMean)) === "crit")
          ? "crit"
          : "warn";
      return { d, why, sev };
    })
    .filter((r) => r.why.length);
  return (
    <>
      <header className="page-title">
        <div>
          <h1>Overview</h1>
          <p className="quiet">
            {devices.length} {devices.length === 1 ? "device" : "devices"}
            {connected &&
              (reasons.length
                ? ` · ${reasons.length} ${reasons.length === 1 ? "needs" : "need"} attention`
                : " · all healthy")}
          </p>
        </div>
      </header>
      {connected && reasons.length > 0 && (
        <ul className="attention">
          {reasons.map(({ d, why, sev }) => (
            <li key={d.id} className={`attention-${sev}`}>
              <a href={`#/devices/${d.id}`}>{d.name}</a> <span className="quiet">—</span> {why.join(" · ")}
            </li>
          ))}
        </ul>
      )}
      {props.discovery}
      <div className="tiles">
        {devices.map((device) =>
          isHost(device) ? (
            <HostTile
              key={device.id}
              device={device}
              now={now}
              connected={connected}
              token={props.token}
              onCpuMean={props.onCpuMean}
            />
          ) : (
            <DeviceTile key={device.id} device={device} now={now} connected={connected} token={props.token} />
          ),
        )}
      </div>
    </>
  );
}

function TileFrame(props: { device: Device; now: number; connected: boolean; children: ReactNode; footer?: ReactNode; stale: boolean }) {
  const { device } = props;
  return (
    <a className={`panel tile${props.stale ? " stale" : ""}`} href={`#/devices/${device.id}`}>
      <header>
        <div>
          <h2>{device.name}</h2>
          <Status device={device} now={props.now} connected={props.connected} />
        </div>
        <svg width="20" height="20" viewBox="0 0 20 20" fill="none" stroke="currentColor" strokeWidth="1.7" aria-hidden="true">
          <path d="M3 10h14m-6-6 6 6-6 6" />
        </svg>
      </header>
      {props.children}
      {props.footer && <footer>{props.footer}</footer>}
    </a>
  );
}

const HOUR = RANGES[1];

function HostTile({
  device,
  now,
  connected,
  token,
  onCpuMean,
}: {
  device: Device;
  now: number;
  connected: boolean;
  token: string;
  onCpuMean: (deviceId: number, mean: number | null) => void;
}) {
  const caps = hostCapabilities(device);
  const ids = [HOST.cpu, HOST.memory, HOST.agents].filter((id) => caps.has(id));
  const history = usePoll(`tile:${device.id}`, 30_000, (signal) => {
    const to = Date.now();
    return api.telemetry(token, device.id, ids, to - HOUR.ms, to, 60, signal);
  }).data;
  const live = connected && device.availability === "available";
  const cpuMean = history && Date.now() - history.to < 120_000 ? recentMean(points(history, HOST.cpu), 5 * 60_000) : null;
  useEffect(() => {
    onCpuMean(device.id, cpuMean);
  }, [device.id, cpuMean, onCpuMean]);
  const list = deviceSignals(device.id, caps, cpuMean);
  const level = (key: Parameters<typeof signal>[1]) => (live ? signal(list, key)?.level : undefined);
  const w = history && windowOf(history);
  const cpu = reading(caps, HOST.cpu);
  const memory = reading(caps, HOST.memory);
  const used = diskUsedPercent(caps);
  const free = reading(caps, HOST.diskFree);
  const swap = swapPercent(caps);
  const agents = caps.get(HOST.agents);
  const kinds = agentKinds(caps)
    .filter((c) => typeof c.value === "number" && c.value > 0)
    .sort((a, b) => (b.value as number) - (a.value as number));
  const worse = (a?: string, b?: string) => (a === "crit" || b === "crit" ? "crit" : a === "warn" || b === "warn" ? "warn" : undefined);
  return (
    <TileFrame device={device} now={now} connected={connected} stale={!live} footer={<span>{identity(caps)}</span>}>
      {live ? (
        <Verdict list={list} compact />
      ) : (
        <p className="quiet tile-note">
          {device.availability === "unavailable" ? "Offline. Last known values below." : "Values may be out of date."}
        </p>
      )}
      <dl className="host-cells">
        {cpu !== null && (
          <div>
            <dt>
              <span>CPU</span> <Mark level={level("cpu")} />
            </dt>
            <dd>{percent(cpu)}</dd>
            {w && <MiniTrend points={points(history, HOST.cpu)} window={w} max={100} tone="s1" />}
          </div>
        )}
        {memory !== null && (
          <div>
            <dt>
              <span>Memory</span> <Mark level={worse(level("memory"), level("swap")) as never} />
            </dt>
            <dd>{percent(memory)}</dd>
            {swap !== null && <span className="cell-line">Swap {percent(swap)} in use</span>}
            {w && <MiniTrend points={points(history, HOST.memory)} window={w} max={100} tone="s3" />}
          </div>
        )}
        {used !== null && (
          <div>
            <dt>
              <span>Disk /</span> <Mark level={level("disk")} />
            </dt>
            <dd>
              {percent(used)} <span className="cell-unit">used</span>
            </dd>
            {free !== null && <span className="cell-line">{bytes(free)} free</span>}
            <span className={`capacity-bar capacity-mini level-${level("disk") ?? "ok"}`} aria-hidden="true">
              <span style={{ width: `${used}%` }} />
            </span>
          </div>
        )}
        {agents && (
          <div>
            <dt>{label(agents)}</dt>
            <dd>{display(agents)}</dd>
            <span
              className="cell-line"
              title={kinds.map((c) => `${label(c)} ${c.value}`).join(" · ") || undefined}
            >
              {kinds
                .slice(0, 2)
                .map((c) => `${label(c)} ${c.value}`)
                .join(" · ")}
              {kinds.length > 2 && ` · +${kinds.length - 2}`}
            </span>
            {w && (
              <MiniTrend
                points={points(history, HOST.agents)}
                window={w}
                max={Math.max(2, ...points(history, HOST.agents).map((p) => p.max))}
                tone="s2"
                form="step"
              />
            )}
          </div>
        )}
      </dl>
    </TileFrame>
  );
}

/** Describe an assumed state's provenance without misrepresenting periodic heartbeats as IR send times. */
function assumedNote(c: Capability, latest: number, now: number): string {
  if (c.fidelity !== "assumed") return "Reported by the unit";
  if (c.reported_at && latest > 0 && latest - c.reported_at > 60_000) {
    return `Last sent ${ago(c.reported_at, now)}`;
  }
  return "As last sent";
}

function DeviceTile({ device, now, connected, token }: { device: Device; now: number; connected: boolean; token: string }) {
  const { sensor, battery, ac } = presentation(device);
  const live = connected && device.availability === "available";
  const all = capabilities(device);
  const latest = latestReport(device);
  const history = usePoll(`tile:${device.id}`, 30_000, async (signal) => {
    if (!sensor) return undefined;
    const to = Date.now();
    return api.telemetry(token, device.id, [CAP.temperature, CAP.humidity], to - HOUR.ms, to, 60, signal);
  }).data;
  const w = history && windowOf(history);
  const power = findCapability(ac, CAP.power);
  const priority = [
    findCapability(sensor, CAP.temperature),
    findCapability(sensor, CAP.humidity),
    ...all.filter((c) => numeric(c) && !c.writable),
    ...all,
  ];
  const readings = sensor
    ? [findCapability(sensor, CAP.temperature), findCapability(sensor, CAP.humidity)].filter((c): c is Capability => !!c)
    : [...new Set(priority.filter((c): c is Capability => !!c && c.value !== null))].slice(0, 3);
  return (
    <TileFrame
      device={device}
      now={now}
      connected={connected}
      stale={!live}
      footer={battery ? <Battery sensor={battery} live={live} /> : undefined}
    >
      <Alerts device={device} />
      {readings.length || power ? (
        <dl className="host-cells">
          {readings.map((c, i) => (
            <div key={i} data-cap={c.id}>
              <dt>
                {all.some((other) => other !== c && other.id === c.id)
                  ? device.endpoints.find((e) => e.capabilities.includes(c))?.label + " · "
                  : ""}
                {label(c)}
                {c.fidelity === "assumed" ? " · assumed" : ""}
              </dt>
              <dd>{display(c)}</dd>
              {c.fidelity === "assumed" && <span className="cell-line">{assumedNote(c, latest, now)}</span>}
              {w && sensor && (c.id === CAP.temperature || c.id === CAP.humidity) && (
                <ClimateTrend points={points(history, c.id)} window={w} tone={c.id === CAP.temperature ? "temperature" : "humidity"} />
              )}
            </div>
          ))}
          {power && (
            <div data-cap={power.id}>
              <dt>AC{power.fidelity === "assumed" ? " · assumed" : ""}</dt>
              <dd>{power.value === true ? "On" : power.value === false ? "Off" : "Unknown"}</dd>
              <span
                className="cell-line"
                title={power.reported_at ? new Date(power.reported_at).toLocaleString() : undefined}
              >
                {assumedNote(power, latest, now)}
              </span>
            </div>
          )}
        </dl>
      ) : (
        <p className="quiet tile-note">No readings yet</p>
      )}
    </TileFrame>
  );
}

/** A trend on its own band, so a quiet room draws a quiet line. */
function ClimateTrend({ points: list, window: w, tone }: { points: ReturnType<typeof points>; window: ReturnType<typeof windowOf>; tone: string }) {
  const lo = Math.min(...list.map((p) => p.min));
  const hi = Math.max(...list.map((p) => p.max));
  const floor = list.length ? Math.floor(lo - Math.max(1, hi - lo)) : 0;
  const shifted = list.map((p) => ({ ...p, v: p.v - floor, min: p.min - floor, max: p.max - floor }));
  return <MiniTrend points={shifted} window={w} max={Math.max(2, hi - floor + Math.max(1, hi - lo))} tone={tone} />;
}

function initialRange(device: number): Range {
  const stored = readStored(`${RANGE_KEY}.${device}`) ?? readStored(RANGE_KEY);
  return RANGES.find((range) => range.key === stored) ?? RANGES[1];
}

function DevicePage(props: {
  device: Device;
  token: string;
  now: number;
  connected: boolean;
  reload: () => void;
  onUnauthorized: () => void;
  onCpuMean: (deviceId: number, mean: number | null) => void;
  settings: ReactNode;
}) {
  const { device, token, now, onCpuMean } = props;
  const { sensor, battery, ac, host, other } = presentation(device);
  const live = props.connected && device.availability === "available";
  const disabled = !live || device.lifecycle !== "ready";
  const [range, setRange] = useState<Range>(() => initialRange(device.id));
  const [climateCursor, setClimateCursor] = useState<Cursor | null>(null);
  useEffect(() => setClimateCursor(null), [range.key]);

  const caps = hostCapabilities(device);
  const series = other
    .flatMap((e) => e.capabilities)
    .filter(numeric)
    .map((c) => c.id);
  if (sensor) series.push(CAP.temperature, CAP.humidity, CAP.pressure);
  if (host) {
    series.push(
      ...[HOST.cpu, HOST.load1, HOST.load5, HOST.load15, HOST.memory, HOST.memoryUsed, HOST.swapUsed, HOST.rx, HOST.tx, HOST.read, HOST.write, HOST.diskFree, HOST.agents],
      ...[...caps.keys()].filter((id) => id.startsWith(AGENT_PREFIX)),
    );
  }
  const ids = [...new Set(series)].filter((id) => !host || caps.has(id) || !id.startsWith("x.host."));
  const telemetry = usePoll(`telemetry:${device.id}:${range.key}:${ids.join(",")}`, 10_000, async (signal) => {
    if (!ids.length) return undefined;
    const to = Date.now();
    return api.telemetry(token, device.id, ids, to - range.ms, to, range.buckets, signal);
  });
  const commands = writable(device);
  const audit = usePoll(`audit:${device.id}`, 10_000, async (signal) => (commands ? api.audit(token, device.id, signal) : []));
  const pickRange = (next: Range) => {
    store(`${RANGE_KEY}.${device.id}`, next.key);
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
  const failed = telemetry.error !== undefined;
  const ident = host ? identity(caps) : [device.vendor, device.model].filter(Boolean).join(" ") || device.plugin.split("@")[0];

  const hostCpuMean =
    host && history && Date.now() - history.to < 120_000 ? recentMean(points(history, HOST.cpu), 5 * 60_000) : null;
  useEffect(() => {
    if (host) onCpuMean(device.id, hostCpuMean);
  }, [host, device.id, hostCpuMean, onCpuMean]);
  const hostSignalList = host ? deviceSignals(device.id, caps, hostCpuMean) : [];

  const sensorHistory =
    sensor && history ? { ...history, series: history.series.filter((s) => s.endpoint === sensor.number) } : undefined;
  const climateInspect =
    sensor && climateCursor && sensorHistory
      ? (() => {
          const reach = sensorHistory.bucket_ms * 0.75;
          const pt = (cap: string) => nearest(points(sensorHistory, cap), climateCursor.t, reach);
          const tp = pt(CAP.temperature);
          const hp = pt(CAP.humidity);
          const pp = pt(CAP.pressure);
          const shown = tp ?? hp;
          if (!shown) return undefined;
          const half = sensorHistory.bucket_ms / 2;
          const fmt = sensorHistory.bucket_ms < 60_000 ? timeWithSeconds : time;
          return (
            <span className="inspect figures">
              <span className="inspect-time">
                {fmt(shown.t - half)}–{fmt(shown.t + half)}
              </span>
              <span>
                Temperature <b>{tp ? `${fixed(tp.v)}\u00a0°C` : "–"}</b>
              </span>
              <span>
                Humidity <b>{hp ? `${fixed(hp.v)}%` : "–"}</b>
              </span>
              {pp && (
                <span>
                  Pressure <b>{`${fixed(pp.v)}\u00a0hPa`}</b>
                </span>
              )}
            </span>
          );
        })()
      : undefined;

  return (
    <>
      <header className="page-title">
        <div>
          <h1>{device.name}</h1>
          <Status
            device={device}
            now={now}
            connected={props.connected}
            extra={
              <>
                {host && live && offenders(hostSignalList).length === 0 && <span className="healthy">✓ Healthy</span>}
                {battery && <Battery sensor={battery} live={live} />}
              </>
            }
          />
          {ident && <p className="quiet small">{ident}</p>}
          {!host && live && <Alerts device={device} />}
        </div>
      </header>
      {props.connected && device.availability !== "available" && (
        <p role="status" className="notice">
          {device.availability === "unavailable"
            ? "Device offline. Showing last known values."
            : "Waiting for the device to report."}
          {commands && " Controls are disabled."}
        </p>
      )}
      {!capabilities(device).length && <p className="notice">No visible capabilities.</p>}
      {host ? (
        <HostView
          device={device}
          history={history}
          historyFailed={failed}
          historyAt={telemetry.at}
          range={range}
          onRange={pickRange}
          live={live}
          signalList={hostSignalList}
        />
      ) : (
        ids.length > 0 && (
          <Toolbar
            range={range}
            onRange={pickRange}
            history={history}
            primary={history?.series.find((s) => s.capability === (sensor ? CAP.temperature : ids[0]))?.points ?? []}
            failed={failed}
            loadedAt={telemetry.at}
            inspect={climateInspect}
            pinned={!!climateCursor?.pinned}
            onLive={() => setClimateCursor(null)}
          />
        )
      )}
      <div className={ac && sensor ? "layout" : "stack"}>
        {sensor && <ClimateNow sensor={sensor} telemetry={history} range={range} now={now} live={live} />}
        {ac && (
          <div className="slot-ac">
            <AcPanel {...actions} ac={ac} />
          </div>
        )}
        {sensor && (
          <ClimateHistory
            telemetry={sensorHistory}
            telemetryFailed={failed}
            range={range}
            live={live}
            cursor={climateCursor}
            onCursor={setClimateCursor}
          />
        )}
        {other.map((endpoint) => (
          <EndpointPanel key={endpoint.number} {...actions} endpoint={endpoint} history={history} failed={failed} now={now} />
        ))}
        {commands && (
          <Activity device={device} records={audit.data} failed={audit.error !== undefined} loadedAt={audit.at} now={now} />
        )}
      </div>
      {host && <AllReadings device={device} now={now} />}
      {props.settings}
    </>
  );
}
