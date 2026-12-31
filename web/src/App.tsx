import { DeviceLocation, LocationBanners, LocationProvider, LocationsPage, useLocations } from "./LocationsPage";
import { groupDevices } from "./locations";
import {
  clearLegacyOverviewPrefs,
  DEFAULT_VIEW_QUERY,
  deviceHash,
  locationsIndexHash,
  overviewHash,
  parseHashRoute,
  placeHash,
  readOverviewResume,
  resolveOverviewScope,
  writeOverviewResume,
  type AppRoute,
  type PlaceViewQuery,
} from "./places/routes";
import { allCatalogPlaces, resolvePlace } from "./places/placeModel";
import { PlaceIcon, plural, summarizeDevicePlaceStatus } from "./places/ui";
import { DeviceSettings, Provisioning, discoveryActive, useProvisioning } from "./Provisioning";
import { UpdatesPage } from "./Updates";
import { describeAgentUpdate } from "./agentUpdates";
import { type ReactNode, useCallback, useEffect, useRef, useState } from "react";
import { Battery } from "./Battery";
import { AcPanel } from "./AcPanel";
import { Activity } from "./Activity";
import { ApiError, api, type Device, type Capability } from "./api";
import { nearest } from "./chart";
import { ClimateHistory, ClimateNow } from "./Climate";
import type { ClimatePointSet } from "./ClimateChart";
import { Connect } from "./Connect";
import { CONOL, CONOL_SERIES, summarize } from "./conol";
import { Lead } from "./ConolPanel";
import { DriveHealthSection } from "./DriveHealth";
import { driveCoverageNote, readDrives } from "./driveHealth";
import { ago, bytes, fixed, percent, time, timeWithSeconds } from "./format";
import { gpuSummary } from "./gpu";
import { GpuSection } from "./GpuSection";
import { useNow, usePoll } from "./hooks";
import { CAP, capabilities, display, findCapability, label, numeric, presentation, warnings } from "./model";
import { EndpointPanel } from "./EndpointPanel";
import {
  AGENT_PREFIX,
  CPU_BUCKET_MS,
  HOST,
  type HostHealth,
  LEVEL_WORD,
  agentKindLabel,
  agentKinds,
  cpuCoverageLabel,
  hostVolumes,
  evaluateCpuWindow,
  evaluateHostHealth,
  hostCapabilities,
  identity,
  isHost,
  loadRatio,
  offenders,
  reading,
  signal,
  swapPercent,
  worst,
} from "./host";
import { useHostHealth } from "./hostHealth";
import { AllReadings, HostView, Mark, Verdict, points, windowOf } from "./HostView";
import { type Cursor, MiniTrend, formatBucketSpan } from "./TimeChart";
import { RANGES, type Range, Toolbar } from "./Toolbar";
import { useTelemetryWindow } from "./useTelemetryWindow";
import { focusMain, ModuleSlot, useShellModule } from "./shell";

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

function fallbackHealth(device: Device, now: number): HostHealth {
  const cpu = evaluateCpuWindow(undefined, 0, 0, CPU_BUCKET_MS, null, now);
  return evaluateHostHealth(hostCapabilities(device), cpu, undefined, now).health;
}

function Dashboard(props: { token: string; onForget: () => void; onUnauthorized: () => void }) {
  const { token, onUnauthorized } = props;
  const now = useNow();
  const registry = usePoll("devices", 4000, (signal) => api.devices(token, signal));
  const provisioning = useProvisioning(token);
  const [hash, setHash] = useState(location.hash);
  const focusBefore = useRef<Element | null>(null);
  const shell = useShellModule(token, onUnauthorized);
  const moduleRoute = shell.claims(hash);

  // An address without a hash asks for no page. Where a module has a first page, it leads there.
  const bareStart = hash === "" || hash === "#";
  useEffect(() => { if (shell.start && bareStart) location.replace(shell.start); }, [shell.start, bareStart]);

  useEffect(() => {
    clearLegacyOverviewPrefs(window.sessionStorage);
  }, []);

  useEffect(() => {
    const navigate = () => {
      focusBefore.current = document.activeElement;
      setHash(location.hash);
      window.scrollTo(0, 0);
    };
    window.addEventListener("hashchange", navigate);
    return () => window.removeEventListener("hashchange", navigate);
  }, []);
  // A link inside a page goes away with it. The keyboard focus then goes on in the page that replaced it.
  useEffect(() => {
    const before = focusBefore.current;
    focusBefore.current = null;
    if (before && before !== document.body && !before.isConnected) focusMain();
  }, [hash]);
  useEffect(() => {
    if (unauthorized(registry.error)) onUnauthorized();
  }, [registry.error, onUnauthorized]);

  const replaceHash = useCallback((nextHash: string) => {
    if (window.location.hash !== nextHash) {
      window.history.replaceState(window.history.state, "", nextHash);
      setHash(nextHash);
    }
  }, []);

  const navigateHash = useCallback((nextHash: string) => {
    if (window.location.hash !== nextHash) {
      window.location.hash = nextHash;
    }
  }, []);

  const route = parseHashRoute(hash);

  useEffect(() => {
    if (route.needsReplace) {
      replaceHash(route.canonical);
    }
  }, [route.needsReplace, route.canonical, replaceHash]);

  const devices = registry.data;
  const isUpdatesRoute = route.kind === "updates";
  const [updatesDenied, setUpdatesDenied] = useState(false);
  const canShowUpdates = provisioning.data?.agent_updates === true && !updatesDenied;
  const id = route.kind === "device" ? String(route.deviceId) : undefined;
  const locationsPage =
    route.kind === "locations_index" ||
    route.kind === "locations_manage" ||
    route.kind === "locations_audit" ||
    route.kind === "place" ||
    route.kind === "place_unknown";
  const [lastLocationsView, setLastLocationsView] = useState<PlaceViewQuery>(DEFAULT_VIEW_QUERY);
  const activeView: PlaceViewQuery =
    route.kind === "locations_index" || route.kind === "place" || route.kind === "device"
      ? route.view
      : lastLocationsView;
  useEffect(() => {
    if (route.kind === "locations_index" || route.kind === "place") {
      setLastLocationsView((prev) =>
        prev.hours === route.view.hours && prev.metric === route.view.metric && prev.climate === route.view.climate
          ? prev
          : route.view,
      );
    }
  }, [route]);
  const handleOverviewScopeChange = useCallback(
    (nextAt: string | null) => {
      writeOverviewResume(window.sessionStorage, nextAt);
      replaceHash(overviewHash(nextAt));
    },
    [replaceHash],
  );
  const selected = devices?.find((d) => String(d.id) === id);
  const failed = registry.error !== undefined;
  const link = failed ? "offline" : devices ? "live" : "connecting";
  const hostHealth = useHostHealth(token, devices, !failed, now);
  const healthOf = (d: Device): HostHealth | undefined =>
    isHost(d) ? (hostHealth[d.id] ?? fallbackHealth(d, now)) : undefined;

  const [placeTitle, setPlaceTitle] = useState<string | null>(null);
  const [railDevicesOpen, setRailDevicesOpen] = useState(true);
  const [placesRailDevicesOpen, setPlacesRailDevicesOpen] = useState(false);
  const devicesExpanded = locationsPage ? placesRailDevicesOpen : railDevicesOpen;
  const overviewResumeAt = readOverviewResume(window.sessionStorage);
  const overviewResumeHref = overviewHash(overviewResumeAt);

  useEffect(() => {
    if (moduleRoute) return;
    document.title = `${
      isUpdatesRoute
        ? "Updates"
        : locationsPage
          ? placeTitle
            ? `${placeTitle} · Locations`
            : route.kind === "locations_manage"
              ? "Manage · Locations"
              : route.kind === "locations_audit"
                ? "Audit · Locations"
                : "Locations"
          : selected?.name ?? "Overview"
    } · Penatia`;
  }, [isUpdatesRoute, locationsPage, placeTitle, route.kind, selected?.name, moduleRoute]);
  useEffect(() => {
    document.querySelector('nav [aria-current="page"]')?.scrollIntoView({ block: "nearest", inline: "nearest" });
  }, [id, isUpdatesRoute, locationsPage, selected?.id, hash]);

  const [menu, setMenu] = useState(false);
  const [switcher, setSwitcher] = useState(false);
  const [placeSwitcher, setPlaceSwitcher] = useState(false);
  const menuRef = useRef<HTMLDetailsElement>(null);
  const switcherRef = useRef<HTMLDetailsElement>(null);
  const placeSwitcherRef = useRef<HTMLDetailsElement>(null);
  useEffect(() => {
    setSwitcher(false);
    setPlaceSwitcher(false);
  }, [hash]);

  useEffect(() => {
    if (!menu && !switcher && !placeSwitcher) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        setMenu(false);
        setSwitcher(false);
        setPlaceSwitcher(false);
      }
    };
    const onPointer = (e: PointerEvent) => {
      const target = e.target as Node;
      if (menu && menuRef.current && !menuRef.current.contains(target)) setMenu(false);
      if (switcher && switcherRef.current && !switcherRef.current.contains(target)) setSwitcher(false);
      if (placeSwitcher && placeSwitcherRef.current && !placeSwitcherRef.current.contains(target)) setPlaceSwitcher(false);
    };
    document.addEventListener("keydown", onKey);
    document.addEventListener("pointerdown", onPointer);
    return () => {
      document.removeEventListener("keydown", onKey);
      document.removeEventListener("pointerdown", onPointer);
    };
  }, [menu, switcher, placeSwitcher]);

  return (
    <div className="app">
      <LocationProvider token={token} devices={devices} onUnauthorized={onUnauthorized}>
      <PlaceTitleTracker route={route} onTitle={setPlaceTitle} />
      <header className="top">
        <a className="brand" href={shell.home ?? "#/"}>
          <img src="/favicon.svg" width="32" height="32" alt="" />
          <span className="brand-name">Penatia</span>
        </a>
        <div className="top-right">
          <ModuleSlot shell={shell} name="topBar" token={token} devices={devices} healthOf={healthOf} connected={!failed} now={now} />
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
        <nav className="rail" aria-label="Monitoring">
          <div className="rail-label">Monitoring</div>
          <a href={overviewResumeHref} aria-current={!id && !locationsPage && !isUpdatesRoute && !moduleRoute ? "page" : undefined}>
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
          <a
            href={locationsIndexHash(activeView)}
            aria-current={
              locationsPage && route.kind !== "place" ? "page" : undefined
            }
          >
            <svg width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" aria-hidden="true">
              <path d="M13.3 6.4C13.3 10 8 15 8 15S2.7 10 2.7 6.4a5.3 5.3 0 1 1 10.6 0Z" />
              <circle cx="8" cy="6.4" r="1.8" />
            </svg>
            Locations
          </a>
          {locationsPage && (
            <RailPlaceTree
              devices={devices}
              activePath={route.kind === "place" ? route.place.path : null}
              view={activeView}
            />
          )}
          <button
            type="button"
            className="plc-rail-disclosure"
            aria-expanded={devicesExpanded}
            onClick={() => {
              if (locationsPage) setPlacesRailDevicesOpen((v) => !v);
              else setRailDevicesOpen((v) => !v);
            }}
          >
            <PlaceIcon name="devices" size={16} />
            <span>{devices ? `Devices · ${devices.length}` : "Devices"}</span>
            <PlaceIcon name="down" size={14} className="plc-chev" />
          </button>
          {devicesExpanded && (
            <div className="plc-rail-devices">
              {devices?.map((device) => {
                const h = healthOf(device);
                const desc = statusDescription(device, !failed, h);
                return (
                  <a
                    key={device.id}
                    href={deviceHash(device.id, activeView, locationsPage)}
                    aria-current={device === selected ? "page" : undefined}
                  >
                    <span
                      className={`link-dot rail-${failed ? "none" : railLevel(device, h)}`}
                      role="img"
                      aria-label={desc}
                      title={desc}
                    />
                    <span className="plc-rail-device-name">{device.name}</span>
                  </a>
                );
              })}
            </div>
          )}
          {canShowUpdates && (
            <a href="#/updates" aria-current={isUpdatesRoute ? "page" : undefined}>
              <svg
                width="16"
                height="16"
                viewBox="0 0 16 16"
                fill="none"
                stroke="currentColor"
                strokeWidth="1.4"
                aria-hidden="true"
              >
                <path d="M8 2v8m0-8-3 3m3-3 3 3M2 12v2h12v-2" />
              </svg>
              Updates
            </a>
          )}
          <ModuleSlot shell={shell} name="rail" hash={hash} />
        </nav>
        <div className="switcher-row plc-switcher-row">
          <a href={overviewResumeHref} className="switcher-home" aria-current={!id && !locationsPage && !isUpdatesRoute && !moduleRoute ? "page" : undefined}>
            Overview
          </a>
          <a
            href={locationsIndexHash(activeView)}
            className="switcher-home"
            aria-current={locationsPage ? "page" : undefined}
          >
            Locations
          </a>
          {locationsPage && (
            <MobilePlaceTree
              devices={devices}
              activePath={route.kind === "place" ? route.place.path : null}
              view={activeView}
              open={placeSwitcher}
              onToggle={setPlaceSwitcher}
              detailsRef={placeSwitcherRef}
            />
          )}
          {canShowUpdates && (
            <a href="#/updates" className="switcher-home" aria-current={isUpdatesRoute ? "page" : undefined}>
              Updates
            </a>
          )}
          {devices && devices.length > 0 && (
            <details className="switcher" ref={switcherRef} open={switcher} onToggle={(e) => setSwitcher(e.currentTarget.open)}>
              <summary aria-label="Choose a device">
                {selected ? (
                  <>
                    <span className={`link-dot ${dotOf(selected, !failed, healthOf(selected))}`} aria-hidden="true" />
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
                {devices.map((device) => {
                  const h = healthOf(device);
                  return (
                    <a
                      key={device.id}
                      href={deviceHash(device.id, activeView, locationsPage)}
                      aria-current={device === selected ? "page" : undefined}
                    >
                      <span className={`link-dot ${dotOf(device, !failed, h)}`} aria-hidden="true" />
                      <span className="switcher-item-text">
                        <span className="switcher-item-name">{device.name}</span>
                        <span className="switcher-item-status quiet small">{statusDescription(device, !failed, h)}</span>
                      </span>
                    </a>
                  );
                })}
              </div>
            </details>
          )}
        </div>
        <main>
            <LocationBanners />
            {failed && (
              <p className="notice notice-problem" role="alert">
                The gateway is unreachable. Retrying automatically.
                {registry.at && ` Showing results from ${ago(registry.at, now)}.`}
              </p>
            )}
            {moduleRoute ? (<ModuleSlot shell={shell} name="page" token={token} hash={hash} devices={devices} healthOf={healthOf} connected={!failed} now={now} onUnauthorized={onUnauthorized} />) : isUpdatesRoute ? (
              <UpdatesPage
                token={token}
                now={now}
                onUnauthorized={onUnauthorized}
                onUnavailable={() => setUpdatesDenied(true)}
              />
            ) : !devices ? (
              !failed && <p className="quiet">Loading devices…</p>
            ) : locationsPage ? (
              <LocationsPage
                token={token}
                devices={devices}
                route={route}
                now={now}
                connected={!failed}
                healthOf={healthOf}
                onUnauthorized={onUnauthorized}
                onNavigateHash={navigateHash}
                onReplaceHash={replaceHash}
              />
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
                healthOf={healthOf}
                scopeAt={route.kind === "overview" ? route.at : null}
                keepResume={bareStart}
                onScopeChange={handleOverviewScopeChange}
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
                devices={devices}
                token={token}
                now={now}
                connected={!failed}
                health={healthOf(selected)}
                routeHash={hash}
                routeView={route.kind === "device" ? route.view : DEFAULT_VIEW_QUERY}
                hasExplicitHours={route.kind === "device" ? route.hasExplicitHours : false}
                hasPlaceQuery={route.kind === "device" ? route.hasPlaceQuery : false}
                overviewHref={overviewResumeHref}
                onReplaceHash={replaceHash}
                reload={registry.reload}
                onUnauthorized={onUnauthorized}
                settings={<DeviceSettings state={provisioning} device={selected} token={token} reload={registry.reload} />}
              />
            ) : (
              <section className="empty panel">
                <h1>Device no longer visible</h1>
                <a href={overviewResumeHref}>Return to overview</a>
              </section>
            )}
            {!moduleRoute && devices && !id && !locationsPage && !isUpdatesRoute && (devices.length === 0 || !discoveryActive(provisioning, devices, !failed)) && (
              <Provisioning
                state={provisioning}
                token={token}
                devices={devices}
                reload={registry.reload}
                connected={!failed}
              />
            )}
        </main>
        <ModuleSlot shell={shell} name="tabs" hash={hash} devices={devices} healthOf={healthOf} connected={!failed} updates={canShowUpdates} />
      </div>
      </LocationProvider>
    </div>
  );
}

function PlaceTitleTracker({ route, onTitle }: { route: AppRoute; onTitle: (t: string | null) => void }) {
  const { catalog } = useLocations();
  const placePath = route.kind === "place" ? route.place.path : null;
  useEffect(() => {
    if (placePath && catalog) {
      const resolved = resolvePlace(catalog, placePath);
      onTitle(resolved?.label ?? null);
    } else {
      onTitle(null);
    }
  }, [placePath, catalog, onTitle]);
  return null;
}

function RailPlaceTree({
  devices,
  activePath,
  view,
}: {
  devices: Device[] | undefined;
  activePath: string | null;
  view: PlaceViewQuery;
}) {
  const { catalog } = useLocations();
  if (!catalog) return null;
  const visibleIds = devices ? new Set(devices.map((d) => d.id)) : undefined;
  const places = allCatalogPlaces(catalog, visibleIds).filter(
    (p) => !p.direct || p.deviceIds.length > 0 || p.path === activePath,
  );
  return (
    <div className="plc-rail-tree" aria-label="Places">
      {places.map((p) => (
        <a
          key={p.path}
          href={placeHash(p.path, view)}
          aria-current={activePath === p.path ? "page" : undefined}
          className={p.room || p.direct ? "plc-leaf" : "plc-branch"}
          aria-label={`${p.label} · ${plural(p.deviceIds.length, "device")}`}
        >
          {p.site && !p.room && !p.direct && <PlaceIcon name="home" size={14} />}
          {p.unassigned && <PlaceIcon name="pending" size={14} />}
          <span>{p.name}</span>
          <span className="plc-count">{p.deviceIds.length}</span>
        </a>
      ))}
    </div>
  );
}

function MobilePlaceTree({
  devices,
  activePath,
  view,
  open,
  onToggle,
  detailsRef,
}: {
  devices: Device[] | undefined;
  activePath: string | null;
  view: PlaceViewQuery;
  open: boolean;
  onToggle: (open: boolean) => void;
  detailsRef: React.RefObject<HTMLDetailsElement | null>;
}) {
  const { catalog } = useLocations();
  if (!catalog) return null;
  const visibleIds = devices ? new Set(devices.map((d) => d.id)) : undefined;
  const places = allCatalogPlaces(catalog, visibleIds).filter(
    (p) => !p.direct || p.deviceIds.length > 0 || p.path === activePath,
  );
  const active = activePath ? places.find((p) => p.path === activePath) : null;
  return (
    <details
      className="switcher"
      ref={detailsRef}
      open={open}
      onToggle={(e) => onToggle(e.currentTarget.open)}
    >
      <summary aria-label="Choose a place">
        <span className="switcher-name">{active ? active.name : "Places"}</span>
        <svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.5" aria-hidden="true">
          <path d="m3 4.5 3 3 3-3" />
        </svg>
      </summary>
      <div className="switcher-list">
        {places.map((p) => (
          <a
            key={p.path}
            href={placeHash(p.path, view)}
            aria-current={activePath === p.path ? "page" : undefined}
          >
            <span className="switcher-item-text">
              <span className="switcher-item-name">{p.label}</span>
              <span className="switcher-item-status quiet small">{plural(p.deviceIds.length, "device")}</span>
            </span>
          </a>
        ))}
      </div>
    </details>
  );
}

function dotOf(device: Device, connected: boolean, health?: HostHealth) {
  if (!connected) return "unknown";
  if (device.availability !== "available") return device.availability;
  if (isHost(device)) {
    const bad = offenders(health?.signals ?? []);
    if (bad.length) return bad[0]!.level;
    return health?.canClaimHealthy ? "available" : "pending";
  }
  return warnings(device).length ? "warn" : "available";
}

/** The device list in the rail: a host's worst level while it is online. Everything without a verdict is "none". */
function railLevel(device: Device, health?: HostHealth): "ok" | "warn" | "crit" | "none" {
  return isHost(device) && device.availability === "available" && health ? worst(health.signals) : "none";
}

/** Connectivity plus severity in words so status never relies on dot colour alone. */
function statusDescription(device: Device, connected: boolean, health?: HostHealth): string {
  if (!connected) return "Unknown";
  if (device.availability !== "available") return availability[device.availability];
  if (isHost(device)) {
    const bad = offenders(health?.signals ?? []);
    if (bad.length) return `Online · ${LEVEL_WORD[bad[0]!.level]}`;
    if (health?.canClaimHealthy) return "Online · Healthy";
    return health?.cpu.status === "unavailable" ? "Online · CPU history unavailable" : "Online · Checking CPU";
  }
  return warnings(device).length ? "Online · Attention" : "Online";
}

function severityRank(device: Device, connected: boolean, health?: HostHealth): number {
  if (!connected) return 3;
  if (device.availability === "unavailable") return 0;
  if (isHost(device)) {
    const w = worst(health?.signals ?? []);
    return w === "crit" ? 1 : w === "warn" ? 2 : 4;
  }
  return warnings(device).length ? 2 : device.availability === "unknown" ? 3 : 4;
}

function latestReport(device: Device) {
  // Clearing the Conol counts, drive or GPU values stamps them too, and that is not a report.
  return capabilities(device)
    .filter((c) => !c.id.startsWith("x.conol.") && !c.id.startsWith("x.host.drive-") && !c.id.startsWith("x.host.gpu-"))
    .reduce((last, c) => Math.max(last, c.reported_at ?? 0), 0);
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
  healthOf: (d: Device) => HostHealth | undefined;
  scopeAt: string | null;
  /** Nobody chose this scope: the saved one stays. */
  keepResume: boolean;
  onScopeChange: (nextAt: string | null) => void;
  discovery: ReactNode;
}) {
  const { now, connected, healthOf, scopeAt, keepResume, onScopeChange } = props;
  const { catalog, index, error: catalogError, reload: reloadCatalog } = useLocations();

  // Validate URL scope against loaded catalog; drop unknown/stale places.
  const validAt = resolveOverviewScope(scopeAt, catalog);
  useEffect(() => {
    if (catalog && scopeAt !== null && validAt === null) {
      onScopeChange(null);
    } else if (catalog && !keepResume) {
      writeOverviewResume(window.sessionStorage, validAt);
    }
  }, [catalog, scopeAt, validAt, keepResume, onScopeChange]);

  // Never substitute fleet devices when an Overview scope is requested and the catalogue has not loaded (A3).
  if (scopeAt !== null && !catalog) {
    return (
      <section className="panel empty">
        <h1>Overview</h1>
        {catalogError ? (
          <>
            <p className="plc-err" role="alert">
              Locations could not be loaded for this scope.
            </p>
            <div className="plc-actions plc-mt-sm">
              <button type="button" className="button" onClick={reloadCatalog}>
                Retry
              </button>
              <a className="plc-link" href="#/devices">
                All devices <PlaceIcon name="arrow" size={14} />
              </a>
            </div>
          </>
        ) : (
          <p className="quiet" role="status">
            Loading location scope…
          </p>
        )}
      </section>
    );
  }

  const visibleIds = new Set(props.devices.map((d) => d.id));
  const activePlace = catalog && validAt ? resolvePlace(catalog, validAt, visibleIds) : null;
  const activeDeviceSet = activePlace ? new Set(activePlace.deviceIds) : null;

  const devices = activeDeviceSet
    ? props.devices.filter((d) => activeDeviceSet.has(d.id))
    : props.devices;

  const sorted = [...devices].sort(
    (a, b) =>
      severityRank(a, connected, healthOf(a)) - severityRank(b, connected, healthOf(b)) ||
      a.name.localeCompare(b.name),
  );
  const reasons = sorted
    .map((d) => {
      const h = healthOf(d);
      const st = summarizeDevicePlaceStatus(d, connected, h, now);
      const baseWhy =
        d.availability === "unavailable"
          ? [`Offline since ${latestReport(d) ? time(latestReport(d)) : "first start"}`, ...warnings(d, h)]
          : d.availability === "unknown"
            ? ["Waiting for the first report"]
            : warnings(d, h);
      const why = [...baseWhy];
      if (st.noData && !why.length) why.push("No data · connected, telemetry unavailable");
      if (st.staleClimate && !why.some((w) => /stale/i.test(w))) why.push(st.label);
      if (st.missingClimate && !why.includes(st.missingClimate)) why.push(st.missingClimate);
      const sev: "crit" | "warn" =
        d.availability === "unavailable" ||
        st.noData ||
        (isHost(d) && worst(h?.signals ?? []) === "crit")
          ? "crit"
          : "warn";
      return { d, why, sev };
    })
    .filter((r) => r.why.length);
  const allHealthy =
    connected &&
    reasons.length === 0 &&
    devices.length > 0 &&
    devices.every((d) => {
      const st = summarizeDevicePlaceStatus(d, connected, healthOf(d), now);
      if (st.hasIssue || st.unknown) return false;
      return !isHost(d) || healthOf(d)?.canClaimHealthy;
    });

  const hasCatalog = Boolean(catalog && catalog.sites.length > 0);
  const scopePlaces = hasCatalog
    ? allCatalogPlaces(catalog!, visibleIds).filter(
        (p) => !p.direct || p.deviceIds.length > 0 || p.path === activePlace?.path,
      )
    : [];

  // Map each group key to a place path when grouped by location.
  const placePathForGroupKey = (groupKey: string): string | null => {
    if (!catalog) return null;
    if (groupKey === "unassigned") return "unassigned";
    if (groupKey.startsWith("room-")) {
      const roomId = Number(groupKey.slice(5));
      const room = catalog.rooms.find((r) => r.id === roomId);
      return room ? `${room.site_id}/${room.id}` : null;
    }
    if (groupKey.startsWith("site-")) {
      const siteId = Number(groupKey.slice(5));
      return `${siteId}/direct`;
    }
    return null;
  };

  return (
    <>
      <header className="page-title">
        <div>
          <h1>Overview</h1>
          <p className="quiet">
            {activePlace
              ? `${devices.length} of ${props.devices.length} devices · ${activePlace.label}`
              : `${devices.length} ${devices.length === 1 ? "device" : "devices"}`}
            {connected &&
              (reasons.length
                ? ` · ${reasons.length} ${reasons.length === 1 ? "needs" : "need"} attention`
                : allHealthy
                  ? " · all healthy"
                  : "")}
          </p>
        </div>
        {hasCatalog && (
          <div className="location-actions">
            <select
              className="location-filter"
              value={activePlace?.path ?? ""}
              aria-label="Location scope"
              onChange={(e) => onScopeChange(e.target.value || null)}
            >
              <option value="">All locations</option>
              {scopePlaces.map((p) => (
                <option key={p.path} value={p.path}>
                  {p.label}
                </option>
              ))}
            </select>
            {activePlace ? (
              <a className="plc-link" href={placeHash(activePlace.path)}>
                Open place <PlaceIcon name="arrow" size={14} />
              </a>
            ) : (
              <a className="plc-link" href={locationsIndexHash()}>
                Locations <PlaceIcon name="arrow" size={14} />
              </a>
            )}
          </div>
        )}
      </header>
      {!devices.length && (
        <p className="notice">
          No devices in this location.{" "}
          <button type="button" className="button button-quiet" onClick={() => onScopeChange(null)}>
            All locations
          </button>
        </p>
      )}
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
      {groupDevices(sorted, index, hasCatalog).map((group) => {
        const groupPath = placePathForGroupKey(group.key);
        return (
          <div key={group.key} className="location-group">
            {group.label && (
              <div className="plc-fleet-group-head">
                {groupPath ? (
                  <a href={placeHash(groupPath)}>
                    {group.label} <PlaceIcon name="next" size={14} />
                  </a>
                ) : (
                  <h2>{group.label}</h2>
                )}
                <span className="quiet small">{group.devices.length}</span>
              </div>
            )}
            <div className="tiles">
              {group.devices.map((device) =>
                isHost(device) ? (
                  <HostTile
                    key={device.id}
                    device={device}
                    now={now}
                    connected={connected}
                    token={props.token}
                    health={healthOf(device)!}
                  />
                ) : (
                  <DeviceTile key={device.id} device={device} now={now} connected={connected} token={props.token} />
                ),
              )}
            </div>
          </div>
        );
      })}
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
          <DeviceLocation device={device} compact />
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

function rangeByKey(key: string): Range {
  return RANGES.find((r) => r.key === key) ?? RANGES[0]!;
}

const HOUR = rangeByKey("1h");
const DAY = rangeByKey("24h");

function HostTile({
  device,
  now,
  connected,
  token,
  health,
}: {
  device: Device;
  now: number;
  connected: boolean;
  token: string;
  health: HostHealth;
}) {
  const caps = hostCapabilities(device);
  const ids = [HOST.cpu, HOST.memory, HOST.agents, CONOL.working].filter((id) => caps.has(id));
  const idSet = new Set<string>(ids);
  const miniMembershipKey = device.endpoints
    .flatMap((e) => e.capabilities.filter((c) => idSet.has(c.id)).map((c) => `${e.number}:${c.id}`))
    .join(",");
  const history = useTelemetryWindow({
    token,
    deviceId: device.id,
    stream: "mini",
    rangeKey: HOUR.key,
    membershipKey: miniMembershipKey,
    capabilities: ids,
    buckets: 60,
    bucketMs: 60_000,
    everyMs: 30_000,
    enabled: ids.length > 0,
    hideOnFailure: true,
  }).data;
  const live = connected && device.availability === "available";
  const list = health.signals;
  const level = (key: Parameters<typeof signal>[1]) => (live ? signal(list, key)?.level : undefined);
  const w = history && windowOf(history);
  const cpu = reading(caps, HOST.cpu);
  const ratio = loadRatio(caps);
  const cpuNote = live ? cpuCoverageLabel(health.cpu) : null;
  const memory = reading(caps, HOST.memory);
  const volumes = hostVolumes(caps);
  const swap = swapPercent(caps);
  const agents = caps.get(HOST.agents);
  const conol = live ? summarize(caps) : null;
  const driveSummary = live ? readDrives(caps, now) : null;
  const driveNote = driveSummary ? driveCoverageNote(driveSummary.scan, driveSummary.drives) : null;
  const gpuLine = gpuSummary(caps);
  const kinds = agentKinds(caps)
    .filter((c) => typeof c.value === "number" && c.value > 0)
    .sort((a, b) => (b.value as number) - (a.value as number) || agentKindLabel(a).localeCompare(agentKindLabel(b)));
  const hasCells = cpu !== null || memory !== null || volumes.length > 0 || Boolean(conol) || Boolean(agents);
  const strCap = (id: string) => {
    const v = caps.get(id)?.value;
    return typeof v === "string" && v.length > 0 ? v : null;
  };
  const agentUpdate = describeAgentUpdate({
    version: strCap(HOST.agentVersion),
    mode: strCap(HOST.agentUpdateMode),
    state: strCap(HOST.agentUpdate),
    subject: strCap(HOST.agentUpdateVersion),
    code: strCap(HOST.agentUpdateCode),
  });
  const showUpdateNote =
    !agentUpdate.isUnknown &&
    strCap(HOST.agentUpdate) !== "idle" &&
    strCap(HOST.agentUpdate) !== "applied";
  return (
    <TileFrame device={device} now={now} connected={connected} stale={!live} footer={<span>{identity(caps)}</span>}>
      {live ? (
        offenders(list).length > 0 ? (
          <Verdict list={list} compact />
        ) : (
          driveNote && <p className="quiet tile-note">{driveNote}</p>
        )
      ) : (
        <p className="quiet tile-note">
          {device.availability === "unavailable" ? "Offline. Last known values below." : "Values may be out of date."}
        </p>
      )}
      {showUpdateNote && (
        <p className={agentUpdate.isWarning ? "alert-text tile-note" : "quiet tile-note"}>
          {agentUpdate.headline}
          {agentUpdate.detail ? ` (${agentUpdate.detail})` : ""}
        </p>
      )}
      {hasCells ? (
        <dl className={`host-cells${conol ? " host-cells-conol" : ""}`}>
        {cpu !== null && (
          <div>
            <dt>
              <span>CPU</span>
            </dt>
            <dd>{percent(cpu)}</dd>
            {cpuNote ? (
              <span className="cell-line cell-line-wrap">{cpuNote}</span>
            ) : (
              live &&
              health.cpu.status === "ready" &&
              health.cpu.mean !== null && (
                <span className="cell-line">
                  5m avg {percent(health.cpu.mean)} <Mark level={level("cpu")} />
                </span>
              )
            )}
            {ratio !== null && (
              <span className="cell-line">
                5m load {ratio.toFixed(1)}× <Mark level={level("load")} />
              </span>
            )}
            {w && <MiniTrend points={points(history, HOST.cpu)} window={w} max={100} tone="s1" caption="1 h" />}
          </div>
        )}
        {memory !== null && (
          <div>
            <dt>
              <span>RAM</span> <Mark level={level("memory")} />
            </dt>
            <dd>{percent(memory)}</dd>
            {swap !== null && (
              <span className="cell-line">
                Swap {percent(swap)} <Mark level={level("swap")} />
              </span>
            )}
            {w && <MiniTrend points={points(history, HOST.memory)} window={w} max={100} tone="s3" caption="1 h" />}
          </div>
        )}
        {volumes.map(({ key, label, used, total, percentUsed }) => (
          <div key={key} className="cell-disk">
            <dt>
              <span>{label}</span> <Mark level={level(key)} />
            </dt>
            <dd>
              {percent(percentUsed)} <span className="cell-unit">used</span>
            </dd>
            <span className="cell-line cell-line-wrap">{bytes(used)} / {bytes(total)}</span>
            <span className={`capacity-bar capacity-mini level-${level(key) ?? "ok"}`} aria-hidden="true">
              <span style={{ width: `${percentUsed}%` }} />
            </span>
          </div>
        ))}
        {conol && (
          <div className="cell-wide">
            <dt>Coding agents</dt>
            <dd>
              <Lead lines={conol.lead} />
            </dd>
            {conol.notes.length > 0 && <span className="cell-line cell-line-wrap">{conol.notes.join(" · ")}</span>}
            {conol.agents && <span className="cell-line cell-line-wrap">{conol.agents}</span>}
            {w && (
              <MiniTrend
                points={points(history, CONOL.working)}
                window={w}
                max={Math.max(2, ...points(history, CONOL.working).map((p) => p.max))}
                tone="other"
                form="step"
                caption="1 h"
              />
            )}
          </div>
        )}
        {agents && !conol && (
          <div>
            <dt>{label(agents)}</dt>
            <dd>{display(agents)}</dd>
            <span
              className="cell-line cell-line-wrap"
              title={kinds.map((c) => `${agentKindLabel(c)} ${c.value}`).join(" · ") || undefined}
            >
              {kinds
                .slice(0, 2)
                .map((c) => `${agentKindLabel(c)} ${c.value}`)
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
                caption="1 h"
              />
            )}
          </div>
        )}
      </dl>
      ) : (
        <p className="quiet tile-note">No readings yet</p>
      )}
      {gpuLine && <p className="quiet small tile-gpu figures">{gpuLine}</p>}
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
  const sensorTileIds = sensor
    ? [CAP.temperature, CAP.humidity].filter((id) => !!findCapability(sensor, id))
    : [];
  const history = useTelemetryWindow({
    token,
    deviceId: device.id,
    stream: "mini",
    rangeKey: HOUR.key,
    membershipKey: sensor ? `${sensor.number}:${sensorTileIds.join(",")}` : "",
    capabilities: sensorTileIds,
    buckets: 60,
    bucketMs: 60_000,
    everyMs: 30_000,
    enabled: !!sensor && sensorTileIds.length > 0,
    hideOnFailure: true,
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
                <ClimateTrend
                  points={points(history, c.id)}
                  window={w}
                  tone={c.id === CAP.temperature ? "temperature" : "humidity"}
                />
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
  return <MiniTrend points={shifted} window={w} max={Math.max(2, hi - floor + Math.max(1, hi - lo))} tone={tone} caption="1 h" />;
}

function initialRange(device: number): Range {
  const stored = readStored(`${RANGE_KEY}.${device}`) ?? readStored(RANGE_KEY);
  return RANGES.find((range) => range.key === stored) ?? HOUR;
}

function DevicePage(props: {
  device: Device;
  devices: readonly Device[];
  token: string;
  now: number;
  connected: boolean;
  health?: HostHealth;
  routeHash: string;
  routeView: PlaceViewQuery;
  hasExplicitHours: boolean;
  hasPlaceQuery: boolean;
  overviewHref: string;
  onReplaceHash: (hash: string) => void;
  reload: () => void;
  onUnauthorized: () => void;
  settings: ReactNode;
}) {
  const { device, devices, token, now, health, routeHash, routeView, hasExplicitHours, hasPlaceQuery, overviewHref, onReplaceHash } = props;
  const { sensor, battery, ac, host, other } = presentation(device);
  const live = props.connected && device.availability === "available";
  const disabled = !live || device.lifecycle !== "ready";
  const [range, setRange] = useState<Range>(() => {
    if (hasExplicitHours) return HOUR;
    if (hasPlaceQuery) return DAY;
    return initialRange(device.id);
  });
  const toolbarHashRef = useRef<string | null>(null);
  useEffect(() => {
    if (toolbarHashRef.current !== null && toolbarHashRef.current === routeHash) {
      toolbarHashRef.current = null;
      return;
    }
    toolbarHashRef.current = null;
    if (hasExplicitHours) {
      setRange((cur) => (cur.key === "1h" ? cur : HOUR));
    } else if (hasPlaceQuery) {
      setRange((cur) => (cur.key === "24h" ? cur : DAY));
    } else {
      const stored = initialRange(device.id);
      setRange((cur) => (cur.key === stored.key ? cur : stored));
    }
  }, [routeHash, hasExplicitHours, hasPlaceQuery, device.id]);
  const [climateCursorState, setClimateCursorState] = useState<{ key: string; cursor: Cursor } | null>(null);
  const [climateLockedState, setClimateLockedState] = useState<{
    key: string;
    locked: {
      t: number;
      bucketMs: number;
      partialThrough: number | null;
      set: ClimatePointSet;
    };
  } | null>(null);
  const caps = hostCapabilities(device);
  const series = other
    .flatMap((e) => e.capabilities)
    .filter(numeric)
    .map((c) => c.id);
  if (sensor) series.push(CAP.temperature, CAP.humidity, CAP.pressure);
  if (host) {
    // HOST.memory (%) stays in 1h mini-trends; main history uses memoryUsed/swapUsed.
    series.push(
      ...[HOST.cpu, HOST.load1, HOST.load5, HOST.load15, HOST.memoryUsed, HOST.swapUsed, HOST.rx, HOST.tx, HOST.read, HOST.write, HOST.diskFree, HOST.agents],
      ...[...caps.keys()].filter((id) => id.startsWith(AGENT_PREFIX)),
      ...CONOL_SERIES.filter((id) => caps.has(id)),
    );
  }
  const ids = [...new Set(series)].filter((id) => !host || caps.has(id) || !id.startsWith("x.host."));
  const idSet = new Set<string>(ids);
  const membershipKey = device.endpoints
    .flatMap((e) => e.capabilities.filter((c) => idSet.has(c.id)).map((c) => `${e.number}:${c.id}`))
    .join(",");
  const bucketMs = range.ms / range.buckets;
  const onAccessLoss = useCallback(
    (status: number) => {
      if (status === 401) props.onUnauthorized();
      else props.reload();
    },
    [props.onUnauthorized, props.reload],
  );
  const telemetry = useTelemetryWindow({
    token,
    deviceId: device.id,
    stream: "main",
    rangeKey: range.key,
    membershipKey,
    capabilities: ids,
    buckets: range.buckets,
    bucketMs,
    everyMs: 10_000,
    enabled: ids.length > 0,
    allowThreeBucketTail: range.key === "15m",
    hideOnFailure: false,
    onAccessLoss,
  });

  // Dedicated 1-hour mini-trend fetch for host summary tiles, independent of chart range tabs.
  const tileIds = host ? [HOST.cpu, HOST.memory, HOST.agents, CONOL.working].filter((id) => caps.has(id)) : [];
  const tileIdSet = new Set<string>(tileIds);
  const tileMembershipKey = device.endpoints
    .flatMap((e) => e.capabilities.filter((c) => tileIdSet.has(c.id)).map((c) => `${e.number}:${c.id}`))
    .join(",");
  const hostTileHistory = useTelemetryWindow({
    token,
    deviceId: device.id,
    stream: "mini",
    rangeKey: HOUR.key,
    membershipKey: tileMembershipKey,
    capabilities: tileIds,
    buckets: 60,
    bucketMs: 60_000,
    everyMs: 30_000,
    enabled: host && tileIds.length > 0,
    hideOnFailure: true,
    onAccessLoss,
  }).data;

  // Synchronously invalidate climate inspection state on key/schema change before displaying replacement data.
  const climateInspectKey = `${device.id}\0${range.key}\0${membershipKey}\0${telemetry.resetCount}`;
  const climateCursor =
    climateCursorState && climateCursorState.key === climateInspectKey ? climateCursorState.cursor : null;
  const climateLocked =
    climateLockedState && climateLockedState.key === climateInspectKey ? climateLockedState.locked : null;

  useEffect(() => {
    setClimateCursorState(null);
    setClimateLockedState(null);
  }, [climateInspectKey]);

  useEffect(() => {
    const h = telemetry.data;
    if (!h) return;
    setClimateCursorState((cur) =>
      cur && cur.key === climateInspectKey && !cur.cursor.pinned && (cur.cursor.t < h.from || cur.cursor.t > h.to)
        ? null
        : cur,
    );
  }, [telemetry.data, climateInspectKey]);

  const commands = writable(device);
  const audit = usePoll(`audit:${device.id}`, 10_000, async (signal) => (commands ? api.audit(token, device.id, signal) : []));
  const pickRange = (next: Range) => {
    store(`${RANGE_KEY}.${device.id}`, next.key);
    setRange(next);
    if (next.key === "1h") {
      const nextHash = deviceHash(device.id, { ...routeView, hours: 1 });
      toolbarHashRef.current = nextHash;
      onReplaceHash(nextHash);
    } else if (next.key === "24h") {
      const nextHash = deviceHash(device.id, { ...routeView, hours: 24 }, hasPlaceQuery);
      toolbarHashRef.current = nextHash;
      onReplaceHash(nextHash);
    } else if (hasExplicitHours || hasPlaceQuery) {
      // Strip stale place query params (hours/metric/climate) when picking 15m or 6h so range persists across reload (A12).
      const nextHash = `#/devices/${device.id}`;
      toolbarHashRef.current = nextHash;
      onReplaceHash(nextHash);
    }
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
  const failed = telemetry.failed;
  const ident = host ? identity(caps) : [device.vendor, device.model].filter(Boolean).join(" ") || device.plugin.split("@")[0];

  const sensorHistory =
    sensor && history ? { ...history, series: history.series.filter((s) => s.endpoint === sensor.number) } : undefined;
  const partialCutoff = telemetry.dispatchAt ?? telemetry.loadedAt;

  const handleClimateCursor = useCallback(
    (next: Cursor | null) => {
      setClimateCursorState(next ? { key: climateInspectKey, cursor: next } : null);
      if (!next || !next.pinned || next.empty || !sensorHistory) {
        setClimateLockedState(null);
        return;
      }
      const reach = sensorHistory.bucket_ms * 0.75;
      const set: ClimatePointSet = {
        t: nearest(points(sensorHistory, CAP.temperature), next.t, reach),
        h: nearest(points(sensorHistory, CAP.humidity), next.t, reach),
        p: nearest(points(sensorHistory, CAP.pressure), next.t, reach),
      };
      const effBucket = next.bucketMs ?? sensorHistory.bucket_ms;
      const partialThrough = partialCutoff && next.t + effBucket / 2 > partialCutoff + 1000 ? partialCutoff : null;
      setClimateLockedState({
        key: climateInspectKey,
        locked: { t: next.t, bucketMs: effBucket, partialThrough, set },
      });
    },
    [climateInspectKey, sensorHistory, partialCutoff],
  );

  const climateInspectData =
    sensor && climateCursor && sensorHistory
      ? (() => {
          const effBucket = climateCursor.pinned && climateLocked ? climateLocked.bucketMs : (climateCursor.bucketMs ?? sensorHistory.bucket_ms);
          const fmt = effBucket < 60_000 ? timeWithSeconds : time;
          const outsideWindow = !!climateCursor.pinned && (climateCursor.t < sensorHistory.from || climateCursor.t > sensorHistory.to);
          if (climateCursor.empty) return { empty: true as const, timeLabel: fmt(climateCursor.t), outsideWindow };
          const reach = sensorHistory.bucket_ms * 0.75;
          const set: ClimatePointSet =
            climateCursor.pinned && climateLocked
              ? climateLocked.set
              : {
                  t: nearest(points(sensorHistory, CAP.temperature), climateCursor.t, reach),
                  h: nearest(points(sensorHistory, CAP.humidity), climateCursor.t, reach),
                  p: nearest(points(sensorHistory, CAP.pressure), climateCursor.t, reach),
                };
          const shown = climateCursor.source === "humidity" ? (set.h ?? set.t) : (set.t ?? set.h);
          if (!shown) return { empty: true as const, timeLabel: fmt(climateCursor.t), outsideWindow };
          const partialRef = climateCursor.pinned && climateLocked ? climateLocked.partialThrough : partialCutoff;
          const interval = formatBucketSpan(shown.t, effBucket, partialRef);
          return {
            empty: false as const,
            source: climateCursor.source,
            spanLabel: interval.span,
            partialLabel: interval.partial,
            outsideWindow,
            samples: shown.n,
            set,
          };
        })()
      : null;

  const climateInspect = climateInspectData
    ? climateInspectData.empty
      ? (
          <span className="inspect figures">
            <span className="inspect-time">
              No readings at {climateInspectData.timeLabel}
              {climateInspectData.outsideWindow && <span className="inspect-partial"> · Outside current window</span>}
            </span>
          </span>
        )
      : (
          <span className="inspect figures">
            <span className="inspect-time">
              Avg {climateInspectData.spanLabel}
              {climateInspectData.partialLabel && <span className="inspect-partial"> · {climateInspectData.partialLabel}</span>}
              {climateInspectData.outsideWindow && <span className="inspect-partial"> · Outside current window</span>}
            </span>
            <span>Temperature <b>{climateInspectData.set.t ? `${fixed(climateInspectData.set.t.v)}\u00a0°C` : "–"}</b></span>
            <span>Humidity <b>{climateInspectData.set.h ? `${fixed(climateInspectData.set.h.v)}%` : "–"}</b></span>
            {climateInspectData.set.p && (
              <span>Pressure <b>{`${fixed(climateInspectData.set.p.v)}\u00a0hPa`}</b></span>
            )}
          </span>
        )
    : undefined;

  const climateInspectPanel = climateInspectData
    ? climateInspectData.empty
      ? (
          <span className="figures">
            No readings at {climateInspectData.timeLabel}.
            {climateInspectData.outsideWindow && " Outside current window."}
          </span>
        )
      : (
          <div className="inspect-grid figures">
            <div className="inspect-grid-head">
              <span className="inspect-time">
                Avg {climateInspectData.spanLabel}
                {climateInspectData.partialLabel && <span className="inspect-partial"> · {climateInspectData.partialLabel}</span>}
                {climateInspectData.outsideWindow && <span className="inspect-partial"> · Outside current window</span>}
              </span>
              <span className="quiet small">
                Average of {climateInspectData.samples} {climateInspectData.samples === 1 ? "reading" : "readings"}
              </span>
            </div>
            <dl className="inspect-primary">
              <div>
                <dt>Temperature</dt>
                <dd>
                  {climateInspectData.set.t ? `${fixed(climateInspectData.set.t.v)}\u00a0°C` : "–"}
                  {climateInspectData.set.t && climateInspectData.set.t.n > 1 && climateInspectData.set.t.max > climateInspectData.set.t.min && (
                    <span className="quiet small"> ({fixed(climateInspectData.set.t.min)}–{fixed(climateInspectData.set.t.max)} °C)</span>
                  )}
                </dd>
              </div>
              <div>
                <dt>Humidity</dt>
                <dd>
                  {climateInspectData.set.h ? `${fixed(climateInspectData.set.h.v)}%` : "–"}
                  {climateInspectData.set.h && climateInspectData.set.h.n > 1 && climateInspectData.set.h.max > climateInspectData.set.h.min && (
                    <span className="quiet small"> ({fixed(climateInspectData.set.h.min)}–{fixed(climateInspectData.set.h.max)}%)</span>
                  )}
                </dd>
              </div>
              {climateInspectData.set.p && (
                <div>
                  <dt>Pressure</dt>
                  <dd>{`${fixed(climateInspectData.set.p.v)}\u00a0hPa`}</dd>
                </div>
              )}
            </dl>
          </div>
        )
    : undefined;

  const headerCpuNote = host && live && health && offenders(health.signals).length === 0 && !health.canClaimHealthy
    ? cpuCoverageLabel(health.cpu)
    : null;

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
                {host && live && health?.canClaimHealthy && <span className="healthy">✓ Healthy</span>}
                {headerCpuNote && <span className="quiet">{headerCpuNote}</span>}
                {battery && <Battery sensor={battery} live={live} />}
              </>
            }
          />
          <DeviceLocation
            device={device}
            token={token}
            devices={devices}
            view={routeView}
            onUnauthorized={props.onUnauthorized}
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
      {host && health ? (
        <>
          <HostView
            device={device}
            history={history}
            hasHistory={ids.length > 0}
            tileHistory={hostTileHistory}
            historyFailed={failed}
            historyAt={telemetry.loadedAt}
            historyDispatchAt={telemetry.dispatchAt}
            historyResetCount={telemetry.resetCount}
            membershipKey={membershipKey}
            range={range}
            onRange={pickRange}
            live={live}
            health={health}
          />
          <DriveHealthSection device={device} token={token} now={now} live={live} signals={health.signals} />
          <GpuSection
            device={device}
            token={token}
            range={range}
            now={now}
            live={live}
            health={health}
            onAccessLoss={onAccessLoss}
          />
        </>
      ) : (
        ids.length > 0 && (
          <Toolbar
            range={range}
            onRange={pickRange}
            history={history}
            primary={history?.series.find((s) => s.capability === (sensor ? CAP.temperature : ids[0]))?.points ?? []}
            failed={failed}
            loadedAt={telemetry.loadedAt}
            inspect={climateInspect}
            inspectPanel={climateInspectPanel}
            pinned={!!climateCursor?.pinned}
            pinnedAt={climateCursor?.pinnedAt}
            inspectSource={climateCursor?.source}
            onLive={() => handleClimateCursor(null)}
          />
        )
      )}
      <div className={`${ac && sensor ? "layout" : "stack"}${!host && climateInspectPanel ? " has-inspect-dock" : ""}`}>
        {sensor && <ClimateNow sensor={sensor} telemetry={history} range={range} now={now} live={live} />}
        {ac && (
          <div className="slot-ac">
            <AcPanel {...actions} ac={ac} />
          </div>
        )}
        {sensor && (
          <ClimateHistory
            sensor={sensor}
            telemetry={sensorHistory}
            telemetryFailed={failed}
            range={range}
            live={live}
            cursor={climateCursor}
            onCursor={handleClimateCursor}
            lockedAt={climateCursor?.pinned ? climateLocked?.set : undefined}
            fetchedAt={partialCutoff}
            lockedPartialThrough={climateCursor?.pinned ? climateLocked?.partialThrough ?? null : undefined}
          />
        )}
        {other.map((endpoint) => (
          <EndpointPanel key={endpoint.number} {...actions} endpoint={endpoint} history={history} failed={failed} now={now} />
        ))}
        {commands && (
          <Activity device={device} records={audit.data} failed={audit.error !== undefined} loadedAt={audit.at} now={now} />
        )}
      </div>
      {host && <AllReadings device={device} now={now} live={live} />}
      {props.settings}
      <div className="plc-place-foot" style={{ marginTop: 18 }}>
        <a className="plc-link" href={overviewHref}>
          Overview <PlaceIcon name="arrow" size={14} />
        </a>
      </div>
    </>
  );
}
