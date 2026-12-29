// Phone bottom tab bar and Monitoring drawer (CONTRACT.md §5.2).

import { useState } from "react";
import type { Device } from "../api";
import type { HostHealth } from "../host";
import { evaluateDeviceIssue } from "./issues";
import { deviceHref, LOCATIONS_HREF, readOverviewResumeHref } from "./placeLinks";
import { INSIGHTS_BASE, parseInsightsRoute } from "./routes";
import { insightsStore, useInsightsStore } from "./store";
import { Dialog, Icon, StatusPill } from "./ui";

function isMonitoringRoute(hash: string): boolean {
  const path = (hash.split("?")[0] ?? "").replace(/\/+$/, "");
  return (
    path === "" ||
    path === "#" ||
    path === "#/" ||
    path === "#/devices" ||
    path.startsWith("#/devices/") ||
    path === "#/locations" ||
    path.startsWith("#/locations/") ||
    path === "#/updates"
  );
}

export function PhoneTabs({
  hash,
  devices,
  healthOf,
  connected,
  updates,
}: {
  hash: string;
  devices: Device[] | undefined;
  healthOf: (device: Device) => HostHealth | undefined;
  connected: boolean;
  updates: boolean;
}) {
  const store = useInsightsStore();
  const [drawerOpen, setDrawerOpen] = useState(false);

  const parsed = hash.startsWith(INSIGHTS_BASE)
    ? parseInsightsRoute(hash, { defaultSegment: store.spendingSegment }).route.view
    : null;

  const spendingHref =
    store.spendingSegment === "personal"
      ? insightsStore.getRememberedRoute(`${INSIGHTS_BASE}/spending/personal`)
      : insightsStore.getRememberedRoute(`${INSIGHTS_BASE}/spending/work`);

  const overviewHref = readOverviewResumeHref();
  const monitoringActive = isMonitoringRoute(hash);

  const navigateAndClose = (href: string) => {
    setDrawerOpen(false);
    if (window.location.hash !== href) {
      window.location.hash = href;
    }
  };

  return (
    <>
      <nav className="ins-tabs" aria-label="Quick navigation">
        <a
          href={insightsStore.getRememberedRoute(INSIGHTS_BASE)}
          aria-current={parsed === "today" ? "page" : undefined}
        >
          <Icon name="today" size={19} />
          <span>Today</span>
        </a>
        <a
          href={insightsStore.getRememberedRoute(`${INSIGHTS_BASE}/activity`)}
          aria-current={parsed === "activity" ? "page" : undefined}
        >
          <Icon name="activity" size={19} />
          <span>Activity</span>
        </a>
        <a
          href={spendingHref}
          aria-current={parsed === "work" || parsed === "personal" ? "page" : undefined}
        >
          <Icon name="spending" size={19} />
          <span>Spending</span>
        </a>
        <a
          href={insightsStore.getRememberedRoute(`${INSIGHTS_BASE}/wealth`)}
          aria-current={parsed === "wealth" ? "page" : undefined}
        >
          <Icon name="wealth" size={19} />
          <span>Wealth</span>
        </a>
        <button
          type="button"
          aria-haspopup="dialog"
          aria-expanded={drawerOpen}
          aria-current={monitoringActive ? "page" : undefined}
          onClick={() => setDrawerOpen(true)}
        >
          <Icon name="menu" size={19} />
          <span>Monitoring</span>
        </button>
      </nav>

      <Dialog open={drawerOpen} title="Monitoring" drawer onClose={() => setDrawerOpen(false)}>
        <nav className="ins-drawer-nav" aria-label="Monitoring navigation">
          <a
            href={overviewHref}
            aria-current={hash === "#/" || hash === "#/devices" || hash.startsWith("#/devices?") ? "page" : undefined}
            onClick={(e) => {
              e.preventDefault();
              navigateAndClose(overviewHref);
            }}
          >
            <Icon name="overview" size={18} />
            <span>Overview</span>
          </a>
          <a
            href={LOCATIONS_HREF}
            aria-current={hash === "#/locations" || hash.startsWith("#/locations/") ? "page" : undefined}
            onClick={(e) => {
              e.preventDefault();
              navigateAndClose(LOCATIONS_HREF);
            }}
          >
            <Icon name="locations" size={18} />
            <span>Locations</span>
          </a>
          {updates ? (
            <a
              href="#/updates"
              aria-current={hash === "#/updates" ? "page" : undefined}
              onClick={(e) => {
                e.preventDefault();
                navigateAndClose("#/updates");
              }}
            >
              <Icon name="updates" size={18} />
              <span>Updates</span>
            </a>
          ) : null}

          <div className="ins-drawer-label">
            Devices {devices ? `· ${devices.length}` : ""}
          </div>
          {!devices ? (
            <p className="quiet small">Loading devices…</p>
          ) : devices.length === 0 ? (
            <p className="quiet small">No devices registered.</p>
          ) : (
            <div className="ins-drawer-list">
              {devices.map((d) => {
                const href = deviceHref(d.id);
                const iss = connected
                  ? evaluateDeviceIssue(d, {
                      healthOf,
                      catalog: undefined,
                      catalogError: undefined,
                      now: Date.now(),
                    })
                  : null;
                const tone = !connected
                  ? "info"
                  : d.availability === "unavailable"
                    ? "crit"
                    : iss
                      ? iss.level
                      : d.availability === "unknown"
                        ? "info"
                        : "ok";
                const word = !connected
                  ? "Unknown"
                  : d.availability === "unavailable"
                    ? "Offline"
                    : iss
                      ? iss.level === "crit"
                        ? "Critical"
                        : "Attention"
                      : d.availability === "unknown"
                        ? "Unknown"
                        : "Online";
                return (
                  <a
                    key={d.id}
                    href={href}
                    aria-current={hash === href ? "page" : undefined}
                    onClick={(e) => {
                      e.preventDefault();
                      navigateAndClose(href);
                    }}
                  >
                    <span>{d.name}</span>
                    <StatusPill tone={tone}>{word}</StatusPill>
                  </a>
                );
              })}
            </div>
          )}
        </nav>
      </Dialog>
    </>
  );
}
