// Private Insights module entry point (CONTRACT.md §5.1).
// Importing this module starts zero effects; all timers and caches live in the mounted generation
// and are torn down completely on dispose().

import { useCallback, useEffect } from "react";
import type {
  PageSlotProps,
  RailSlotProps,
  ShellModule,
  TabsSlotProps,
  TopBarSlotProps,
} from "../shell/types";
import { Activity } from "./Activity";
import { PhoneTabs } from "./MonitoringDrawer";
import {
  claimsInsightsHash,
  INSIGHTS_BASE,
  parseInsightsRoute,
  serializeInsightsRoute,
} from "./routes";
import { TopBarControls } from "./Sources";
import { SpendingPersonal } from "./SpendingPersonal";
import { SpendingWork } from "./SpendingWork";
import { insightsStore, useInsightsStore } from "./store";
import { Today } from "./Today";
import { Icon } from "./ui";
import { Wealth } from "./Wealth";
import "./insights.css";

const VIEW_TITLE = {
  today: "Today",
  activity: "Activity",
  work: "Spending",
  personal: "Spending",
  wealth: "Wealth",
} as const;

let mountedOnce = false;
let lastOwnedTitle: string | null = null;

function TopBarSlot(props: TopBarSlotProps) {
  useEffect(() => {
    return insightsStore.retainSourcesPolling(props.token, props.onGone);
  }, [props.token, props.onGone]);

  return <TopBarControls {...props} />;
}

function RailSlot(props: RailSlotProps) {
  const store = useInsightsStore();
  const parsed = claimsInsightsHash(props.hash)
    ? parseInsightsRoute(props.hash, { defaultSegment: store.spendingSegment }).route.view
    : null;

  const reviewUnavailable =
    store.sources?.errors?.review !== undefined ||
    (store.sources !== undefined && store.sources.review === null) ||
    store.todayCache?.errors?.review !== undefined;
  const reviewTotal = store.sources?.review?.total ?? 0;
  const effectiveSegment = insightsStore.ensurePreferencesLoaded().spendingSegment;
  const spendingBase =
    effectiveSegment === "personal"
      ? `${INSIGHTS_BASE}/spending/personal`
      : `${INSIGHTS_BASE}/spending/work`;

  return (
    <>
      <hr className="ins-rail-hr" />
      <div className="rail-label">Money &amp; work</div>
      <a
        href={insightsStore.getRememberedRoute(INSIGHTS_BASE)}
        aria-current={parsed === "today" ? "page" : undefined}
      >
        <Icon name="today" size={16} />
        <span>Today</span>
      </a>
      <a
        href={insightsStore.getRememberedRoute(`${INSIGHTS_BASE}/activity`)}
        aria-current={parsed === "activity" ? "page" : undefined}
      >
        <Icon name="activity" size={16} />
        <span>Activity</span>
      </a>
      <a
        href={insightsStore.getRememberedRoute(spendingBase)}
        aria-current={parsed === "work" || parsed === "personal" ? "page" : undefined}
      >
        <Icon name="spending" size={16} />
        <span>Spending</span>
        {reviewUnavailable ? (
          <span className="ins-count ins-count-warn" aria-label="Review count unavailable" title="Review count unavailable">
            !
          </span>
        ) : reviewTotal > 0 ? (
          <span className="ins-count" aria-label={`${reviewTotal} transactions to review`}>
            {reviewTotal}
          </span>
        ) : null}
      </a>
      <a
        href={insightsStore.getRememberedRoute(`${INSIGHTS_BASE}/wealth`)}
        aria-current={parsed === "wealth" ? "page" : undefined}
      >
        <Icon name="wealth" size={16} />
        <span>Wealth</span>
      </a>
    </>
  );
}

function TabsSlot(props: TabsSlotProps) {
  return (
    <PhoneTabs
      hash={props.hash}
      devices={props.devices}
      healthOf={props.healthOf}
      connected={props.connected}
      updates={props.updates}
    />
  );
}

function PageSlot(props: PageSlotProps) {
  const store = useInsightsStore();
  // Synchronously initialize sessionStorage preferences before parsing routes so
  // `#/insights/spending` honours a saved "personal" segment on the very first render.
  const prefs = insightsStore.ensurePreferencesLoaded();

  useEffect(() => {
    mountedOnce = true;
    insightsStore.activate(props.token, props.onGone, props.onUnauthorized);
  }, [props.token, props.onGone, props.onUnauthorized]);

  const parsed = parseInsightsRoute(props.hash, { defaultSegment: prefs.spendingSegment });
  const route = parsed.route;

  // Normalize invalid or redirect hashes via replaceState (never sent to API).
  useEffect(() => {
    if (parsed.changed) {
      try {
        window.history.replaceState(window.history.state, "", parsed.normalizedHash);
        window.dispatchEvent(new HashChangeEvent("hashchange"));
      } catch {
        window.location.replace(parsed.normalizedHash);
      }
    }
  }, [parsed.changed, parsed.normalizedHash]);

  // Set document title and remember view query for rail resume.
  useEffect(() => {
    const nextTitle = `${VIEW_TITLE[route.view]} · Penatia`;
    mountedOnce = true;
    lastOwnedTitle = nextTitle;
    document.title = nextTitle;
    if (route.view === "work" || route.view === "personal") {
      insightsStore.setSpendingSegment(route.view);
    }
    const baseKey =
      route.view === "today"
        ? INSIGHTS_BASE
        : route.view === "activity"
          ? `${INSIGHTS_BASE}/activity`
          : route.view === "work"
            ? `${INSIGHTS_BASE}/spending/work`
            : route.view === "personal"
              ? `${INSIGHTS_BASE}/spending/personal`
              : `${INSIGHTS_BASE}/wealth`;
    insightsStore.rememberRoute(baseKey, serializeInsightsRoute(route));
  }, [route]);

  const onNavigate = useCallback((nextHash: string, replace = false) => {
    if (replace) {
      try {
        window.history.replaceState(window.history.state, "", nextHash);
        window.dispatchEvent(new HashChangeEvent("hashchange"));
      } catch {
        window.location.replace(nextHash);
      }
    } else if (window.location.hash !== nextHash) {
      window.location.hash = nextHash;
    }
  }, []);

  return (
    <>
      {route.view === "today" ? (
        <Today
          token={props.token}
          devices={props.devices}
          healthOf={props.healthOf}
          connected={props.connected}
          now={props.now}
        />
      ) : route.view === "activity" ? (
        <Activity
          token={props.token}
          range={route.range}
          repo={route.repo}
          day={route.day}
          focus={route.focus}
          onNavigate={onNavigate}
        />
      ) : route.view === "work" ? (
        <SpendingWork
          token={props.token}
          range={route.range}
          provider={route.provider}
          fixed={route.fixed}
          onNavigate={onNavigate}
        />
      ) : route.view === "personal" ? (
        <SpendingPersonal
          token={props.token}
          month={route.month}
          category={route.category}
          all={route.all}
          focus={route.focus}
          onNavigate={onNavigate}
        />
      ) : (
        <Wealth
          token={props.token}
          range={route.range}
          ccy={route.ccy}
          scope={route.scope}
          holding={route.holding}
          onNavigate={onNavigate}
        />
      )}

      {store.toast ? (
        <div className="ins-toast" role="status" aria-live="polite">
          {store.toast}
        </div>
      ) : null}
    </>
  );
}

const insightsModule: ShellModule = {
  id: "insights",
  home: INSIGHTS_BASE,
  claims: claimsInsightsHash,
  dispose() {
    insightsStore.dispose();
    if (
      mountedOnce &&
      lastOwnedTitle !== null &&
      typeof document !== "undefined" &&
      document.title === lastOwnedTitle
    ) {
      document.title = "Penatia";
    }
    mountedOnce = false;
    lastOwnedTitle = null;
  },
  slots: {
    page: PageSlot,
    topBar: TopBarSlot,
    rail: RailSlot,
    tabs: TabsSlot,
  },
};

export default insightsModule;
