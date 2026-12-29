// Wealth view (CONTRACT.md §2.3 Wealth, #16–#18 & §3.3).

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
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
  const [data, setData] = useState<WealthResponse | null>(null);
  const [loadedAt, setLoadedAt] = useState<number | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<unknown>(null);
  const [reloadNonce, setReloadNonce] = useState(0);

  const [balanceDlg, setBalanceDlg] = useState<{ open: boolean; holdingId: string }>({
    open: false,
    holdingId: "",
  });
  const [priceDlgHoldingId, setPriceDlgHoldingId] = useState<string | null>(null);
  const [allocIdx, setAllocIdx] = useState<number | null>(null);

  const genRef = useRef(insightsStore.getGeneration());
  genRef.current = insightsStore.getGeneration();

  const fetchWealth = useCallback(
    async (signal?: AbortSignal) => {
      const gen = genRef.current;
      setLoading(true);
      setError(null);
      try {
        const res = await insightsApi.wealth(token, { range, ccy, scope }, signal);
        if (signal?.aborted || !insightsStore.isCurrent(gen)) return;
        setData(res);
        setLoadedAt(Date.now());
        setLoading(false);
        const allHoldings = res.accounts.flatMap((a) => a.holdings);
        if (holding && !allHoldings.some((h) => h.id === holding)) {
          onNavigate(serializeInsightsRoute({ view: "wealth", range, ccy, scope, holding: "" }), true);
        }
      } catch (err) {
        if (signal?.aborted) return;
        if (insightsStore.handleError(err, gen)) return;
        setError(err);
        setLoading(false);
      }
    },
    [token, range, ccy, scope, holding, onNavigate],
  );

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
  }, [fetchWealth, reloadNonce]);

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

  const handleAfterWrite = async (holdingId: string, message: string) => {
    const gen = genRef.current;
    await Promise.all([fetchWealth(), insightsStore.notifyAfterWrite(token, gen)]);
    if (!insightsStore.isCurrent(gen)) return;
    updateRoute({ holding: holdingId });
    insightsStore.showToast(message);
  };

  const manualDotIndices = useMemo(() => {
    if (!data) return new Set<number>();
    const map = new Map<string, number>();
    data.series.days.forEach((d, idx) => map.set(d, idx));
    const set = new Set<number>();
    for (const u of data.series.manual_updates) {
      const idx = map.get(u.day);
      if (idx !== undefined) set.add(idx);
    }
    return set;
  }, [data]);

  const manualUpdateByDay = useMemo(() => {
    const map = new Map<string, string[]>();
    if (!data) return map;
    for (const u of data.series.manual_updates) {
      map.set(u.day, u.holdings);
    }
    return map;
  }, [data]);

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

  if (data.state === "not_configured") {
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
  const priceDlgHolding = priceDlgHoldingId
    ? allHoldings.find((h) => h.id === priceDlgHoldingId) ?? null
    : null;
  const selectedAlloc = allocIdx !== null ? data.allocation[allocIdx] ?? null : null;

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

  // Trend series calculations
  const seriesValues = data.series.values.map((v) => {
    const c = parseMoneyCents(v);
    return c === null ? null : centsToPlotNumber(c);
  });
  const knownIndices = data.series.values
    .map((v, idx) => (v !== null ? idx : -1))
    .filter((idx) => idx >= 0);
  const missingDaysCount = data.series.days.length - knownIndices.length;
  const trendSpanText = (() => {
    if (knownIndices.length === 0) return "No complete snapshots in this period";
    if (knownIndices.length === 1) return "One complete snapshot";
    const firstIdx = knownIndices[0]!;
    const lastIdx = knownIndices[knownIndices.length - 1]!;
    const firstCents = parseMoneyCents(data.series.values[firstIdx]);
    const lastCents = parseMoneyCents(data.series.values[lastIdx]);
    const diff = firstCents !== null && lastCents !== null ? lastCents - firstCents : null;
    const firstDay = data.series.days[firstIdx]!;
    const lastDay = data.series.days[lastIdx]!;
    const fmtBound = (d: string) =>
      range === "12m" ? `${formatDayShort(d)} ${d.slice(0, 4)}` : formatDayShort(d);
    return `${fmtBound(firstDay)} – ${fmtBound(lastDay)}${diff !== null ? ` · ${formatMoney(diff, ccy, { signed: true, hide })}` : ""}`;
  })();

  const axisLabels = data.series.days.map((d, idx) => {
    if (range === "12m") {
      const p = parseDay(d);
      if (!p) return formatDayShort(d);
      const mShort = formatMonthShort(`${p.y}-${String(p.m).padStart(2, "0")}`);
      return idx === 0 || idx === data.series.days.length - 1 ? `${mShort} ’${String(p.y).slice(2)}` : mShort;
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
            ? formatMoney(change.amount, ccy, { signed: true, hide })
            : "—"}
        </strong>
        <small>{formatSignedPercentString(change?.percent, hide)}</small>
      </div>
    );
  };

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
        {error && loadedAt ? (
          <div className="ins-box ins-warn ins-between" role="alert">
            <StatusPill tone="warn">
              Refresh failed · showing data from {formatTimeInOffset(loadedAt, offset)} {tz}
            </StatusPill>
            <button type="button" className="ins-link" onClick={() => setReloadNonce((n) => n + 1)}>
              Retry
            </button>
          </div>
        ) : null}

        {/* Summary + Allocation */}
        <div className="ins-pair">
          <section className="ins-panel ins-wealth-total">
            <div className="ins-kicker">
              {scope === "liquid" ? "Liquid" : "Total"} assets · {ccy}
            </div>
            <ValueText className="ins-large">{formatMoney(data.total, ccy, { hide })}</ValueText>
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
              {scope === "liquid" && data.excluded_illiquid !== null
                ? `Excludes illiquid holdings (${formatMoney(data.excluded_illiquid, ccy, { hide })}).`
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
                ccy={ccy}
                hide={hide}
                onSelect={(idx) => setAllocIdx(idx)}
              />
            )}
          </section>
        </div>

        {/* Trend chart */}
        <section className="ins-panel">
          <div className="ins-head">
            <div>
              <h2>{scope === "liquid" ? "Liquid" : "Total"} assets over time</h2>
              <p>{trendSpanText}</p>
            </div>
            <SegmentedControl
              label="Time range"
              value={range}
              options={WEALTH_RANGE_OPTIONS}
              onChange={(next) => updateRoute({ range: next })}
            />
          </div>

          <DayLine
            name={`${scope === "liquid" ? "Liquid" : "Total"} assets over time`}
            basis={`${ccy} · ${formatOffsetZoneName(offset)}`}
            labels={data.series.days.map((d) => formatDayFull(d))}
            axisLabels={axisLabels}
            tickIndices={range === "12m" ? monthTickIndices(data.series.days) : undefined}
            series={[
              {
                id: "total",
                name: scope === "liquid" ? "Liquid assets" : "Total assets",
                color: "var(--s1)",
                values: seriesValues,
              },
            ]}
            fillFirst
            gapHatch
            manualDotIndices={manualDotIndices}
            formatValue={(_v, _s, k) => {
              const raw = data.series.values[k];
              if (raw === null || raw === undefined) {
                return data.series.states[k] === "partial" ? "Partial snapshot" : "No snapshot";
              }
              return formatMoney(raw, ccy, { hide });
            }}
            formatAxis={(v) => formatMoneyAxis(BigInt(Math.round(v * 100)), ccy, hide, true)}
            pointNote={(k) => {
              const d = data.series.days[k]!;
              const st = data.series.states[k];
              const updates = manualUpdateByDay.get(d);
              const fxRate = data.series.fx[k];
              const fxDay = data.series.fx_day[k];
              const parts: string[] = [];
              if (st === "live") parts.push(`As of ${formatTimeInOffset(data.as_of, offset)} ${tz}`);
              else if (st === "partial") parts.push(partialLabel ?? "Partial snapshot");
              else if (st === "missing") parts.push("No snapshot");
              else parts.push("Nightly snapshot");
              if (updates && updates.length > 0) parts.push(`Manual update · ${updates.join(", ")}`);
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
        <section className="ins-panel" id="ins-holdings">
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
                <th scope="col">Value · {ccy}</th>
                <th scope="col">Share</th>
                <th scope="col">Unrealised P/L</th>
              </tr>
            </thead>
            <tbody>
              {data.accounts.map((acct) => (
                <>
                  <tr key={`acct-${acct.name}`} className="ins-group">
                    <th colSpan={6} scope="rowgroup">
                      <div className="ins-between">
                        <span>{acct.name}</span>
                        <b>
                          {acct.partial ? "Partial · " : ""}
                          {formatMoney(acct.value, ccy, { hide })}
                        </b>
                      </div>
                    </th>
                  </tr>
                  {acct.holdings.map((h) => {
                    const isOpen = holding === h.id;
                    const valueText =
                      h.value !== null
                        ? formatMoney(h.value, ccy, { hide })
                        : h.state === "fx_missing"
                          ? "No rate"
                          : h.state === "price_missing"
                            ? "No price"
                            : "Unknown";

                    return (
                      <>
                        <tr key={h.id} className={h.kind === "manual" ? "ins-manual" : undefined}>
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
                                  Manual · {h.history[0] ? formatDayShort(h.history[0].day) : "—"}{" "}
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
                            {h.ccy !== ccy && h.native_value !== null ? (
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
                                        {h.history.map((entry) => (
                                          <tr key={entry.day}>
                                            <td>{formatDayFull(entry.day)}</td>
                                            <td className="num">{formatMoney(entry.value, h.ccy, { hide })}</td>
                                          </tr>
                                        ))}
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
                      </>
                    );
                  })}
                </>
              ))}
            </tbody>
          </table>

          <div className="ins-between ins-topline">
            <strong>
              {data.partial
                ? partialLabel
                : scope === "liquid"
                  ? "Liquid assets"
                  : "Total assets"}
            </strong>
            <strong className="num">{formatMoney(data.total, ccy, { hide })}</strong>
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
        onClose={() => setAllocIdx(null)}
      >
        {selectedAlloc ? (
          <>
            <p className="quiet small">
              {spokenText(
                `${formatMoney(selectedAlloc.value, ccy, { hide })} · ${formatShare(selectedAlloc.share, hide)} of assets${partialLabel ? ` · ${partialLabel}` : ""}`,
              )}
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
                    <span className="num">{formatMoney(item.value, ccy, { hide })}</span>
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
