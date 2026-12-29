// Wealth view (CONTRACT.md §2.3 Wealth, #16–#18 & §3.3).

import { Fragment, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { insightsApi } from "./api";
import { DayLine } from "./charts/DayLine";
import { Ring } from "./charts/Ring";
import { monthTickIndices } from "./charts/scale";
import {
  formatDayFull,
  formatDayShort,
  formatMonthShort,
  formatOffsetLabel,
  formatOffsetZoneName,
  formatTimeInOffset,
  parseDay,
} from "./dates";
import { SetPriceDialog } from "./dialogs/SetPrice";
import type { SaveOutcome } from "./dialogs/outcome";
import { UpdateBalanceDialog } from "./dialogs/UpdateBalance";
import {
  centsToPlotNumber,
  formatMoney,
  formatMoneyAxis,
  formatQuantity,
  formatRate,
  formatShare,
  formatSignedPercentString,
  formatUnitPrice,
  MASK,
  parseMoneyCents,
  spokenText,
} from "./money";
import {
  serializeInsightsRoute,
  type WealthCcy,
  type WealthRange,
  type WealthScope,
} from "./routes";
import { SourcesButton } from "./Sources";
import { insightsStore, useInsightsStore } from "./store";
import type { Change, Holding, WealthResponse } from "./types";
import {
  BlockErrorCard,
  Dialog,
  EmptyState,
  Fragments,
  Icon,
  SegmentedControl,
  SkeletonBlock,
  StatusPill,
  Swatch,
  ValueText,
} from "./ui";

const SCOPE_OPTIONS: readonly { value: WealthScope; label: string }[] = [
  { value: "all", label: "All" },
  { value: "liquid", label: "Liquid" },
];

const CCY_OPTIONS: readonly { value: WealthCcy; label: string }[] = [
  { value: "SGD", label: "SGD" },
  { value: "USD", label: "USD" },
];

const WEALTH_RANGE_OPTIONS: readonly { value: WealthRange; label: string }[] = [
  { value: "7d", label: "7d" },
  { value: "30d", label: "30d" },
  { value: "90d", label: "90d" },
  { value: "12m", label: "12m" },
];

function formatPriceSourceLabel(source: Holding["price_source"]): string {
  if (source === "yahoo") return "Yahoo";
  if (source === "coingecko") return "CoinGecko";
  if (source === "manual") return "manual";
  return "";
}

/** Contract §3.3: Offer Set price on a market holding whose configured source is manual or whose price is missing. */
function canSetManualPrice(h: Holding): boolean {
  return h.kind === "market" && (h.price_configured === "manual" || h.state === "price_missing");
}

export function Wealth({
  token,
  range,
  ccy,
  scope,
  holding,
  onNavigate,
}: {
  token: string;
  range: WealthRange;
  ccy: WealthCcy;
  scope: WealthScope;
  holding: string;
  onNavigate: (hash: string, replace?: boolean) => void;
}) {
  const store = useInsightsStore();
  const hide = store.hide;
  const reqKey = `${range}|${ccy}|${scope}`;
  const [loaded, setLoaded] = useState<{
    key: string;
    range: WealthRange;
    ccy: WealthCcy;
    scope: WealthScope;
    data: WealthResponse;
  } | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<{ key: string; err: unknown } | null>(null);
  const [reloadNonce, setReloadNonce] = useState(0);

  const [balanceDlg, setBalanceDlg] = useState<{ open: boolean; holdingId: string }>({
    open: false,
    holdingId: "",
  });
  const [priceDlgHoldingId, setPriceDlgHoldingId] = useState<string | null>(null);
  /** The opened asset class, with its name for when a later report no longer has it. */
  const [openAlloc, setOpenAlloc] = useState<{ class: string; name: string } | null>(null);

  const genRef = useRef(insightsStore.getGeneration());
  genRef.current = insightsStore.getGeneration();
  const reqSeqRef = useRef(0);
  const holdingRef = useRef(holding);
  holdingRef.current = holding;
  const holdingsSectionRef = useRef<HTMLElement | null>(null);
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const fetchWealth = useCallback(
    async (signal?: AbortSignal) => {
      const gen = genRef.current;
      const seq = ++reqSeqRef.current;
      const key = `${range}|${ccy}|${scope}`;
      setLoading(true);
      setError(null);
      try {
        const res = await insightsApi.wealth(token, { range, ccy, scope }, signal);
        if (signal?.aborted || !insightsStore.isCurrent(gen) || reqSeqRef.current !== seq || !mountedRef.current) return;
        if (!res || typeof res !== "object" || !res.today || !Array.isArray(res.accounts) || !Array.isArray(res.allocation)) {
          throw new Error("Invalid wealth response");
        }
        const resolvedCcy: WealthCcy = res.ccy === "USD" || res.ccy === "SGD" ? res.ccy : ccy;
        const resolvedScope: WealthScope = res.scope === "liquid" || res.scope === "all" ? res.scope : scope;
        setLoaded({ key, range, ccy: resolvedCcy, scope: resolvedScope, data: res });
        setLoading(false);
        const curHolding = holdingRef.current;
        const allHoldings = res.accounts.flatMap((a) => a.holdings);
        if (curHolding && !allHoldings.some((h) => h.id === curHolding)) {
          onNavigate(serializeInsightsRoute({ view: "wealth", range, ccy, scope, holding: "" }), true);
        }
      } catch (err) {
        if (signal?.aborted || reqSeqRef.current !== seq) return;
        if (insightsStore.handleError(err, gen)) return;
        setError({ key, err });
        setLoading(false);
      }
    },
    [token, range, ccy, scope, onNavigate],
  );

  // Scroll/focus Holdings section when arriving directly with a `holding=` hash parameter.
  const initialHoldingScrolledRef = useRef(false);
  useEffect(() => {
    if (!loaded || !holding || initialHoldingScrolledRef.current) return;
    initialHoldingScrolledRef.current = true;
    requestAnimationFrame(() => {
      holdingsSectionRef.current?.scrollIntoView({ block: "nearest" });
    });
  }, [loaded, holding]);

  useEffect(() => {
    const ctrl = new AbortController();
    void fetchWealth(ctrl.signal);
    const timer = window.setInterval(() => {
      if (!document.hidden) void fetchWealth(ctrl.signal);
    }, 300_000);
    const onVis = () => {
      if (!document.hidden) void fetchWealth(ctrl.signal);
    };
    document.addEventListener("visibilitychange", onVis);
    return () => {
      ctrl.abort();
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onVis);
    };
  }, [fetchWealth, reloadNonce, store.writeNonce]);

  const updateRoute = (
    patch: Partial<{ range: WealthRange; ccy: WealthCcy; scope: WealthScope; holding: string }>,
  ) => {
    onNavigate(
      serializeInsightsRoute({
        view: "wealth",
        range: patch.range ?? range,
        ccy: patch.ccy ?? ccy,
        scope: patch.scope ?? scope,
        holding: patch.holding !== undefined ? patch.holding : holding,
      }),
    );
  };

  const handleAfterWrite = async (holdingId: string, message: string, outcome: SaveOutcome) => {
    const gen = genRef.current;
    if (!insightsStore.isCurrent(gen)) return;
    const stillHere = () =>
      mountedRef.current &&
      insightsStore.isCurrent(gen) &&
      window.location.hash === outcome.initiatedHash &&
      outcome.isActive();
    if (!stillHere()) {
      insightsStore.noteLateWrite(gen);
      return;
    }
    await Promise.all([fetchWealth(), insightsStore.notifyAfterWrite(token, gen)]);
    if (!stillHere()) return;
    updateRoute({ holding: holdingId });
    insightsStore.showToast(message);
  };

  const data = loaded?.data ?? null;
  const dataAsOf = loaded?.data.as_of ?? null;
  const displayCcy: WealthCcy = loaded?.ccy ?? ccy;
  const displayScope: WealthScope = loaded?.scope ?? scope;
  const displayRange: WealthRange = loaded?.range ?? range;
  const selectedAlloc = openAlloc ? data?.allocation.find((a) => a.class === openAlloc.class) ?? null : null;

  // Details of an asset or a holding that left the report close for good: they must not open again when it returns.
  useEffect(() => {
    if (!data) return;
    if (openAlloc && !data.allocation.some((a) => a.class === openAlloc.class)) {
      setOpenAlloc(null);
      insightsStore.showToast(`${openAlloc.name} is no longer in this allocation`);
    }
    if (priceDlgHoldingId && !data.accounts.some((a) => a.holdings.some((h) => h.id === priceDlgHoldingId))) {
      setPriceDlgHoldingId(null);
    }
  }, [data, openAlloc, priceDlgHoldingId]);

  const isStaleFilter = Boolean(loaded && loaded.key !== reqKey);
  const series = data?.series ?? null;

  const manualDotIndices = useMemo(() => {
    if (!series || !Array.isArray(series.days) || !Array.isArray(series.manual_updates)) {
      return new Set<number>();
    }
    const map = new Map<string, number>();
    series.days.forEach((d, idx) => map.set(d, idx));
    const set = new Set<number>();
    for (const u of series.manual_updates) {
      const idx = map.get(u.day);
      if (idx !== undefined) set.add(idx);
    }
    return set;
  }, [series]);

  const manualUpdateByDay = useMemo(() => {
    const map = new Map<string, string[]>();
    if (!series || !Array.isArray(series.manual_updates)) return map;
    for (const u of series.manual_updates) {
      map.set(u.day, u.holdings);
    }
    return map;
  }, [series]);

  if (!data && loading) {
    return (
      <div className="ins-page" aria-busy="true">
        <div className="ins-heading">
          <div>
            <h1>Wealth</h1>
            <p>Loading holdings and valuations…</p>
          </div>
        </div>
        <div className="ins-stack">
          <div className="ins-pair">
            <SkeletonBlock height={240} />
            <SkeletonBlock height={240} />
          </div>
          <SkeletonBlock height={280} />
          <SkeletonBlock height={320} />
        </div>
      </div>
    );
  }

  if (!data && error) {
    return (
      <div className="ins-page">
        <div className="ins-heading">
          <div>
            <h1>Wealth</h1>
            <p>Valuations unavailable</p>
          </div>
        </div>
        <BlockErrorCard
          title="Wealth unavailable"
          message="Could not load wealth holdings."
          onRetry={() => setReloadNonce((n) => n + 1)}
        />
      </div>
    );
  }

  if (!data) return null;

  const offset = data.today.utc_offset_minutes;
  const tz = formatOffsetLabel(offset);

  const controls = (
    <div className="ins-tools">
      <SegmentedControl
        label="Assets included"
        value={scope}
        options={SCOPE_OPTIONS}
        onChange={(next) => updateRoute({ scope: next })}
      />
      <SegmentedControl
        label="Reporting currency"
        value={ccy}
        options={CCY_OPTIONS}
        onChange={(next) => updateRoute({ ccy: next })}
      />
    </div>
  );

  if (data.state === "not_configured" || (data.accounts.length === 0 && !series)) {
    return (
      <div className="ins-page">
        <div className="ins-heading">
          <div>
            <h1>Wealth</h1>
            <p>No holdings configured</p>
          </div>
          <SourcesButton asOf={data.as_of} offsetMinutes={offset} />
        </div>
        <section className="ins-panel">
          <EmptyState
            title="No holdings configured"
            description="Configure accounts and holdings in the collector configuration to track total assets and allocation."
            action={
              <button
                type="button"
                className="ins-btn"
                onClick={() => insightsStore.setSourcesDialogOpen(true)}
              >
                Source status
              </button>
            }
          />
        </section>
      </div>
    );
  }

  const allHoldings = data.accounts.flatMap((a) => a.holdings);
  const holdingNameById = new Map(allHoldings.map((h) => [h.id, h.name]));
  const priceDlgHolding = priceDlgHoldingId
    ? allHoldings.find((h) => h.id === priceDlgHoldingId) ?? null
    : null;

  const partialLabel = data.partial
    ? `Partial · excludes ${data.excludes.map((e) => e.name).join(", ")}`
    : null;

  const overdueOrEmptyManuals = allHoldings.filter(
    (h) => h.kind === "manual" && (h.overdue !== null || h.state === "no_balance"),
  );

  // Build subtitle summarizing as-of time and market price dates
  const marketHoldings = allHoldings.filter((h) => h.kind === "market");
  const asOfFragments = [
    `As of ${formatDayShort(data.today.local)}, ${formatTimeInOffset(data.as_of, offset)} ${tz}`,
    ...marketHoldings.slice(0, 4).map((h) =>
      h.state === "price_missing"
        ? `${h.name} no price`
        : h.price_day
          ? `${h.name} ${formatDayShort(h.price_day)}`
          : null,
    ),
  ];

  // Trend series calculations (guarded against null/empty series per §2.3)
  const seriesDays = series?.days ?? [];
  const seriesRawValues = series?.values ?? [];
  const seriesStates = series?.states ?? [];
  const seriesFx = series?.fx ?? [];
  const seriesFxDay = series?.fx_day ?? [];
  const seriesValues = seriesRawValues.map((v) => {
    const c = parseMoneyCents(v);
    return c === null ? null : centsToPlotNumber(c);
  });
  const knownIndices = seriesRawValues
    .map((v, idx) => (v !== null ? idx : -1))
    .filter((idx) => idx >= 0);
  const missingDaysCount = seriesDays.length - knownIndices.length;
  const trendSpanText = (() => {
    if (!series || seriesDays.length === 0) return "No historical snapshots yet";
    if (knownIndices.length === 0) return "No complete snapshots in this period";
    if (knownIndices.length === 1) return "One complete snapshot";
    const firstIdx = knownIndices[0]!;
    const lastIdx = knownIndices[knownIndices.length - 1]!;
    const firstCents = parseMoneyCents(seriesRawValues[firstIdx]);
    const lastCents = parseMoneyCents(seriesRawValues[lastIdx]);
    const diff = firstCents !== null && lastCents !== null ? lastCents - firstCents : null;
    const firstDay = seriesDays[firstIdx]!;
    const lastDay = seriesDays[lastIdx]!;
    const fmtBound = (d: string) =>
      displayRange === "12m" ? `${formatDayShort(d)} ${d.slice(0, 4)}` : formatDayShort(d);
    return `${fmtBound(firstDay)} – ${fmtBound(lastDay)}${diff !== null ? ` · ${formatMoney(diff, displayCcy, { signed: true, hide })}` : ""}`;
  })();

  const axisLabels = seriesDays.map((d, idx) => {
    if (displayRange === "12m") {
      const p = parseDay(d);
      if (!p) return formatDayShort(d);
      const mShort = formatMonthShort(`${p.y}-${String(p.m).padStart(2, "0")}`);
      return idx === 0 || idx === seriesDays.length - 1 ? `${mShort} ’${String(p.y).slice(2)}` : mShort;
    }
    return formatDayShort(d);
  });

  const renderChange = (label: string, change: Change | null | undefined) => {
    const todayYear = data.today.local.slice(0, 4);
    const sinceText = change?.since
      ? `since ${formatDayShort(change.since)}${change.since.slice(0, 4) !== todayYear ? ` ’${change.since.slice(2, 4)}` : ""}`
      : "unavailable";
    return (
      <div>
        <span className="ins-kicker">{label}</span>
        <small>{sinceText}</small>
        <strong>
          {change?.amount !== null && change?.amount !== undefined
            ? formatMoney(change.amount, displayCcy, { signed: true, hide })
            : "—"}
        </strong>
        <small>{formatSignedPercentString(change?.percent, hide)}</small>
      </div>
    );
  };

  const requestedLabel = `${scope === "liquid" ? "Liquid" : "All"} · ${ccy} · ${range}`;
  const showingLabel = `${displayScope === "liquid" ? "Liquid" : "All"} · ${displayCcy} · ${displayRange}`;

  return (
    <div className="ins-page" aria-busy={loading}>
      <div className="ins-heading">
        <div>
          <h1>Wealth</h1>
          <p>
            <Fragments items={asOfFragments} />
          </p>
        </div>
        {controls}
      </div>

      <div className="ins-stack">
        {isStaleFilter && loading ? (
          <div className="ins-box ins-between" role="status">
            <StatusPill tone="info">
              Loading {requestedLabel}… Showing {showingLabel}
              {dataAsOf ? ` from ${formatTimeInOffset(dataAsOf, offset)} ${tz}` : ""}
            </StatusPill>
          </div>
        ) : error && dataAsOf ? (
          <div className="ins-box ins-warn ins-between" role="alert">
            <StatusPill tone="warn">
              {isStaleFilter
                ? `Could not load ${requestedLabel} · showing ${showingLabel} from ${formatTimeInOffset(dataAsOf, offset)} ${tz}`
                : `Refresh failed · showing ${showingLabel} from ${formatTimeInOffset(dataAsOf, offset)} ${tz}`}
            </StatusPill>
            <div className="ins-actions">
              {isStaleFilter ? (
                <button
                  type="button"
                  className="ins-link"
                  onClick={() => updateRoute({ range: displayRange, ccy: displayCcy, scope: displayScope })}
                >
                  Keep {showingLabel}
                </button>
              ) : null}
              <button type="button" className="ins-link" onClick={() => setReloadNonce((n) => n + 1)}>
                Retry
              </button>
            </div>
          </div>
        ) : null}

        {/* Summary + Allocation */}
        <div className="ins-pair">
          <section className="ins-panel ins-wealth-total">
            <div className="ins-kicker">
              {displayScope === "liquid" ? "Liquid" : "Total"} assets · {displayCcy}
            </div>
            <ValueText className="ins-large">{formatMoney(data.total, displayCcy, { hide })}</ValueText>
            <p className="quiet small">
              {data.partial ? (
                <Fragments
                  items={[
                    <StatusPill key="p" tone="warn">
                      {partialLabel}
                    </StatusPill>,
                    "Changes unavailable",
                  ]}
                />
              ) : data.other_ccy && data.other_ccy.total !== null ? (
                <>
                  ≈ {formatMoney(data.other_ccy.total, data.other_ccy.ccy, { hide })}
                  {data.fx
                    ? ` · ${formatDayShort(data.fx.day)} FX${hide ? "" : ` ${formatRate(data.fx.rate)}`}`
                    : ""}
                </>
              ) : data.fx ? (
                `${formatDayShort(data.fx.day)} FX${hide ? "" : ` ${formatRate(data.fx.rate)}`}`
              ) : (
                "No FX rate within carry limit"
              )}
            </p>

            <div className="ins-changes ins-topline">
              {renderChange("Today", data.changes?.day)}
              {renderChange("Month to date", data.changes?.month)}
              {renderChange("Year to date", data.changes?.year)}
            </div>

            <p className="ins-space-sm quiet small">
              {displayScope === "liquid" && data.excluded_illiquid !== null
                ? `Excludes illiquid holdings (${formatMoney(data.excluded_illiquid, displayCcy, { hide })}).`
                : "Changes include manual balances and currency moves."}
            </p>
          </section>

          <section className="ins-panel" id="ins-allocation">
            <div className="ins-head">
              <div>
                <h2>Allocation</h2>
                <p>{data.partial ? `${partialLabel} · over known subtotal` : "By asset class"}</p>
              </div>
            </div>
            {data.allocation.length === 0 ? (
              <EmptyState
                title="No positive balances"
                description="Allocation is shown once at least one in-scope holding has a positive value."
              />
            ) : (
              <Ring
                slices={data.allocation}
                ccy={displayCcy}
                hide={hide}
                onSelect={(assetClass) => {
                  const slice = data.allocation.find((a) => a.class === assetClass);
                  if (slice) setOpenAlloc({ class: slice.class, name: slice.name });
                }}
              />
            )}
          </section>
        </div>

        {/* Trend chart */}
        <section className="ins-panel">
          <div className="ins-head">
            <div>
              <h2>{displayScope === "liquid" ? "Liquid" : "Total"} assets over time</h2>
              <p>{trendSpanText}</p>
            </div>
            <SegmentedControl
              label="Time range"
              value={range}
              options={WEALTH_RANGE_OPTIONS}
              onChange={(next) => updateRoute({ range: next })}
            />
          </div>

          {!series || seriesDays.length === 0 ? (
            <EmptyState
              title="No asset history yet"
              description="Snapshots will appear once balances or market prices are recorded."
            />
          ) : (
            <DayLine
              name={`${displayScope === "liquid" ? "Liquid" : "Total"} assets over time`}
              basis={`${displayCcy} · ${formatOffsetZoneName(offset)}`}
              labels={seriesDays.map((d) => formatDayFull(d))}
              axisLabels={axisLabels}
              tickIndices={displayRange === "12m" ? monthTickIndices(seriesDays) : undefined}
              series={[
                {
                  id: "total",
                  name: displayScope === "liquid" ? "Liquid assets" : "Total assets",
                  color: "var(--s1)",
                  values: seriesValues,
                },
              ]}
              fillFirst
              gapHatch
              manualDotIndices={manualDotIndices}
              formatValue={(_v, _s, k) => {
                const raw = seriesRawValues[k];
                if (raw === null || raw === undefined) {
                  return seriesStates[k] === "partial" ? "Partial snapshot" : "No snapshot";
                }
                return formatMoney(raw, displayCcy, { hide });
              }}
              formatAxis={(v) => formatMoneyAxis(BigInt(Math.round(v * 100)), displayCcy, hide, true)}
              pointNote={(k) => {
                const d = seriesDays[k]!;
                const st = seriesStates[k];
                const updates = manualUpdateByDay.get(d);
                const fxRate = seriesFx[k];
                const fxDay = seriesFxDay[k];
                const parts: string[] = [];
                if (st === "live") parts.push(`As of ${formatTimeInOffset(data.as_of, offset)} ${tz}`);
                else if (st === "partial") parts.push("Partial snapshot");
                else if (st === "missing") parts.push("No snapshot");
                else parts.push("Nightly snapshot");
                // Day change vs previous known snapshot in the series
                const curC = parseMoneyCents(seriesRawValues[k]);
                if (curC !== null && k > 0) {
                  let prevIdx = k - 1;
                  while (prevIdx >= 0 && seriesRawValues[prevIdx] === null) prevIdx--;
                  if (prevIdx >= 0) {
                    const prevC = parseMoneyCents(seriesRawValues[prevIdx]);
                    if (prevC !== null) {
                      parts.push(`Day change ${formatMoney(curC - prevC, displayCcy, { signed: true, hide })}`);
                    }
                  }
                }
                // Interop #2: holdings listed in manual_updates may be IDs or display names; map IDs if known, else show as given.
                if (updates && updates.length > 0) {
                  const labels = updates.map((u) => holdingNameById.get(u) ?? u);
                  parts.push(`Manual update · ${labels.join(", ")}`);
                }
                if (!hide && fxRate) {
                  parts.push(`USD/SGD ${formatRate(fxRate)}${fxDay ? ` (${formatDayShort(fxDay)})` : ""}`);
                }
                return parts.join(" · ");
              }}
              note={
                <Fragments
                  items={[
                    missingDaysCount > 0 ? (
                      <span key="g" className="ins-inline">
                        <Swatch stripe />
                        {missingDaysCount} {missingDaysCount === 1 ? "missing or partial day" : "missing or partial days"}
                      </span>
                    ) : null,
                    partialLabel,
                    `Daily FX · ${formatOffsetZoneName(offset)} dates`,
                  ]}
                />
              }
              emptyTitle="No complete snapshots"
              emptyDescription="Select a longer range or enter missing prices and balances to see historical snapshots."
            />
          )}
        </section>

        {/* Overdue / no-balance banners */}
        {overdueOrEmptyManuals.map((h) => (
          <div key={h.id} className="ins-box ins-warn ins-between">
            <StatusPill tone="warn">
              {h.state === "no_balance"
                ? `${h.name} · no balance entered yet`
                : `${h.name} balance overdue · Last entry ${h.history[0] ? formatDayShort(h.history[0].day) : "unknown"} (${h.overdue?.days} days old)`}
            </StatusPill>
            <button
              type="button"
              className="ins-link"
              onClick={() => setBalanceDlg({ open: true, holdingId: h.id })}
            >
              {h.state === "no_balance" ? `Enter ${h.name} balance` : `Update ${h.name}`}
            </button>
          </div>
        ))}

        {/* Holdings table */}
        <section className="ins-panel" id="ins-holdings" ref={holdingsSectionRef} tabIndex={-1}>
          <div className="ins-head">
            <div>
              <h2>Holdings</h2>
              <p>By account · Unrealised P/L stays in the holding’s own currency and excludes FX</p>
            </div>
            {data.manual_holdings.length > 0 ? (
              <button
                type="button"
                className="ins-btn"
                onClick={() =>
                  setBalanceDlg({
                    open: true,
                    holdingId: overdueOrEmptyManuals[0]?.id ?? data.manual_holdings[0]!.holding_id,
                  })
                }
              >
                <Icon name="plus" size={16} />
                <span>Update a balance</span>
              </button>
            ) : null}
          </div>

          <table className="ins-table ins-holdings ins-fold" aria-label="Holdings">
            <thead>
              <tr>
                <th scope="col">Holding</th>
                <th scope="col">Quantity</th>
                <th scope="col">Unit price</th>
                <th scope="col">Value · {displayCcy}</th>
                <th scope="col">Share</th>
                <th scope="col">Unrealised P/L</th>
              </tr>
            </thead>
            <tbody>
              {data.accounts.map((acct) => (
                <Fragment key={`acct-${acct.name}`}>
                  <tr className="ins-group">
                    <th colSpan={6} scope="rowgroup">
                      <div className="ins-between">
                        <span>{acct.name}</span>
                        <b>
                          {acct.partial ? "Partial · " : ""}
                          {formatMoney(acct.value, displayCcy, { hide })}
                        </b>
                      </div>
                    </th>
                  </tr>
                  {acct.holdings.map((h) => {
                    const isOpen = holding === h.id;
                    const valueText =
                      h.value !== null
                        ? formatMoney(h.value, displayCcy, { hide })
                        : h.state === "fx_missing"
                          ? "No rate"
                          : h.state === "price_missing"
                            ? "No price"
                            : "Unknown";
                    // Interop #1: manual/balance holdings may carry price_source: "manual" and price_day equal to balance date.
                    const manualDay = h.price_day ?? h.history[0]?.day ?? null;
                    const manualSrcLabel = h.price_source
                      ? formatPriceSourceLabel(h.price_source) === "manual"
                        ? "Manual"
                        : formatPriceSourceLabel(h.price_source)
                      : "Manual";

                    return (
                      <Fragment key={h.id}>
                        <tr className={h.kind === "manual" ? "ins-manual" : undefined}>
                          <td>
                            <button
                              type="button"
                              className="ins-expand"
                              aria-expanded={isOpen}
                              onClick={() => updateRoute({ holding: isOpen ? "" : h.id })}
                            >
                              <Icon name="next" size={14} className="ins-turn" />
                              <span>{h.name}</span>
                            </button>
                            <small>
                              {h.state === "no_balance" ? (
                                <StatusPill tone="warn">No balance entered yet</StatusPill>
                              ) : h.state === "price_missing" ? (
                                <StatusPill tone="warn">No price</StatusPill>
                              ) : h.state === "fx_missing" ? (
                                <StatusPill tone="warn">No rate</StatusPill>
                              ) : h.kind === "manual" ? (
                                <>
                                  {manualSrcLabel} · {manualDay ? formatDayShort(manualDay) : "—"}{" "}
                                  {h.overdue ? (
                                    <StatusPill tone="warn">Update due · {h.overdue.days}d</StatusPill>
                                  ) : null}
                                </>
                              ) : (
                                <>
                                  Price · {h.price_day ? formatDayShort(h.price_day) : "—"}
                                  {h.price_source ? ` · ${formatPriceSourceLabel(h.price_source)}` : ""}
                                </>
                              )}
                            </small>
                          </td>
                          <td className="num" data-title="Qty">
                            {h.kind === "market" ? formatQuantity(h.quantity, hide) : "—"}
                          </td>
                          <td className="num" data-title="Price">
                            {h.kind === "market" && h.unit_price !== null
                              ? formatUnitPrice(h.unit_price, h.ccy, hide)
                              : "—"}
                          </td>
                          <td className="num">
                            {valueText}
                            {h.ccy !== displayCcy && h.native_value !== null ? (
                              <small>{formatMoney(h.native_value, h.ccy, { hide })}</small>
                            ) : null}
                          </td>
                          <td className="num" data-title="Share">
                            {formatShare(h.share, hide)}
                          </td>
                          <td className="num" data-title="P/L">
                            {h.pl ? (
                              <>
                                {formatMoney(h.pl.amount, h.ccy, { signed: true, hide })}
                                {h.pl.percent ? (
                                  <small>{formatSignedPercentString(h.pl.percent, hide)}</small>
                                ) : null}
                              </>
                            ) : (
                              "—"
                            )}
                          </td>
                        </tr>

                        {isOpen ? (
                          <tr key={`${h.id}-detail`} className="ins-detail">
                            <td colSpan={6}>
                              {h.kind === "manual" ? (
                                <>
                                  <div className="ins-between ins-wrap">
                                    <h3>Balance history · {h.ccy}</h3>
                                    <button
                                      type="button"
                                      className="ins-btn"
                                      onClick={() => setBalanceDlg({ open: true, holdingId: h.id })}
                                    >
                                      Update {h.name} balance
                                    </button>
                                  </div>
                                  {h.history.length === 0 ? (
                                    <p className="quiet small ins-space-sm">No balance entered yet.</p>
                                  ) : (
                                    <table
                                      className="ins-table ins-space-sm"
                                      aria-label={`${h.name} balance history`}
                                    >
                                      <thead>
                                        <tr>
                                          <th scope="col">Effective</th>
                                          <th scope="col">Manual amount</th>
                                        </tr>
                                      </thead>
                                      <tbody>
                                        {h.history.map((entry) => {
                                          const fracLen = entry.value.includes(".") ? entry.value.split(".")[1]!.length : 0;
                                          const formatted =
                                            fracLen > 2
                                              ? formatUnitPrice(entry.value, h.ccy, hide)
                                              : formatMoney(entry.value, h.ccy, { hide });
                                          return (
                                            <tr key={entry.day}>
                                              <td>{formatDayFull(entry.day)}</td>
                                              <td className="num">{formatted}</td>
                                            </tr>
                                          );
                                        })}
                                      </tbody>
                                    </table>
                                  )}
                                </>
                              ) : (
                                <>
                                  <div className="ins-between ins-wrap">
                                    <div>
                                      <h3>Price history · {h.ccy}</h3>
                                      <p className="quiet small">
                                        <Fragments
                                          items={[
                                            h.price_source
                                              ? `Source: ${formatPriceSourceLabel(h.price_source)}${h.price_day ? ` (${formatDayShort(h.price_day)})` : ""}`
                                              : "No current price",
                                            h.cost !== null
                                              ? `Cost basis ${formatMoney(h.cost, h.ccy, { hide })}`
                                              : "Cost basis unknown",
                                          ]}
                                        />
                                      </p>
                                    </div>
                                    {canSetManualPrice(h) ? (
                                      <button
                                        type="button"
                                        className="ins-btn"
                                        onClick={() => setPriceDlgHoldingId(h.id)}
                                      >
                                        Set price
                                      </button>
                                    ) : null}
                                  </div>
                                  {h.state === "price_missing" && h.last_good ? (
                                    <p className="ins-space-sm quiet small">
                                      No usable price within the carry limit. Last good price{" "}
                                      {formatUnitPrice(h.last_good.unit_price, h.ccy, hide)} on{" "}
                                      {formatDayShort(h.last_good.day)}.
                                    </p>
                                  ) : null}
                                  {h.state === "fx_missing" ? (
                                    <p className="ins-space-sm quiet small">
                                      No recent USD/SGD exchange rate. Native value and P/L remain in {h.ccy}.
                                    </p>
                                  ) : null}
                                  {h.history.length > 0 ? (
                                    <table
                                      className="ins-table ins-space-sm"
                                      aria-label={`${h.name} price history`}
                                    >
                                      <thead>
                                        <tr>
                                          <th scope="col">Date</th>
                                          <th scope="col">Unit price</th>
                                        </tr>
                                      </thead>
                                      <tbody>
                                        {h.history.map((entry) => (
                                          <tr key={entry.day}>
                                            <td>{formatDayShort(entry.day)}</td>
                                            <td className="num">
                                              {formatUnitPrice(entry.value, h.ccy, hide)}
                                            </td>
                                          </tr>
                                        ))}
                                      </tbody>
                                    </table>
                                  ) : (
                                    <p className="quiet small ins-space-sm">No recent price history stored.</p>
                                  )}
                                </>
                              )}
                            </td>
                          </tr>
                        ) : null}
                      </Fragment>
                    );
                  })}
                </Fragment>
              ))}
            </tbody>
          </table>

          <div className="ins-between ins-topline">
            <strong>
              {data.partial
                ? partialLabel
                : displayScope === "liquid"
                  ? "Liquid assets"
                  : "Total assets"}
            </strong>
            <strong className="num">{formatMoney(data.total, displayCcy, { hide })}</strong>
          </div>
        </section>

        {/* Footer & price attributions */}
        <div className="ins-between ins-wrap">
          <p className="quiet small">
            <Fragments
              items={[
                "Manual balances carry forward until the next dated entry",
                data.fx
                  ? hide
                    ? `FX ${MASK}`
                    : `1 USD = ${formatRate(data.fx.rate)} SGD (${formatDayShort(data.fx.day)})`
                  : null,
                ...data.attributions,
              ]}
            />
          </p>
          <SourcesButton asOf={data.as_of} offsetMinutes={offset} />
        </div>
      </div>

      {/* Dialogs */}
      <UpdateBalanceDialog
        open={balanceDlg.open}
        token={token}
        manualHoldings={data.manual_holdings}
        initialHoldingId={balanceDlg.holdingId}
        todayLocal={data.today.local}
        hide={hide}
        onClose={() => setBalanceDlg({ open: false, holdingId: "" })}
        onSaved={handleAfterWrite}
      />

      <SetPriceDialog
        open={Boolean(priceDlgHoldingId && priceDlgHolding)}
        token={token}
        holding={priceDlgHolding}
        todayLocal={data.today.local}
        hide={hide}
        onClose={() => setPriceDlgHoldingId(null)}
        onSaved={handleAfterWrite}
      />

      <Dialog
        open={Boolean(selectedAlloc)}
        title={selectedAlloc?.name ?? ""}
        onClose={() => setOpenAlloc(null)}
      >
        {selectedAlloc ? (
          <>
            <p className="quiet small" aria-label={spokenText(`${formatMoney(selectedAlloc.value, displayCcy, { hide })} · ${formatShare(selectedAlloc.share, hide)} of assets${partialLabel ? ` · ${partialLabel}` : ""}`)}>
              {formatMoney(selectedAlloc.value, displayCcy, { hide })} · {formatShare(selectedAlloc.share, hide)} of assets
              {partialLabel ? ` · ${partialLabel}` : ""}
            </p>
            <div className="ins-rows ins-space-sm">
              {selectedAlloc.holdings.map((item) => (
                <div key={item.holding_id} className="ins-row">
                  <div className="ins-grow">
                    <strong>{item.name}</strong>
                    <small>{item.account}</small>
                  </div>
                  {item.value === null ? (
                    <StatusPill tone="warn">Missing</StatusPill>
                  ) : (
                    <span className="num">{formatMoney(item.value, displayCcy, { hide })}</span>
                  )}
                </div>
              ))}
            </div>
          </>
        ) : null}
      </Dialog>
    </div>
  );
}
