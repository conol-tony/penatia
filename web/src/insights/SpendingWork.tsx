// Spending · Work view (CONTRACT.md §2.3 Work & §5.1).

import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { insightsApi } from "./api";
import { type BarSeries, DayBars } from "./charts/DayBars";
import {
  formatDayRange,
  formatDayShort,
  formatDayTimeInOffset,
  formatMonthName,
  formatOffsetLabel,
  formatTimeInOffset,
} from "./dates";
import { dayStateMark, formatCoverageQualifications } from "./issues";
import {
  centsToPlotNumber,
  formatMoney,
  formatMoneyAxis,
  formatPercent,
  formatRate,
  formatShare,
  formatUsage,
  MASK,
  parseMoneyCents,
  spokenText,
} from "./money";
import { INSIGHTS_BASE, serializeInsightsRoute, type WorkRange } from "./routes";
import { SourcesButton } from "./Sources";
import { insightsStore, useInsightsStore } from "./store";
import type { Coverage, Provider, WorkResponse } from "./types";
import {
  BlockErrorCard,
  Dialog,
  EmptyState,
  Fragments,
  Icon,
  SegmentedControl,
  seriesColor,
  SkeletonBlock,
  StatusPill,
  Swatch,
  TrackBar,
  ValueText,
} from "./ui";

const WORK_RANGE_OPTIONS: readonly { value: WorkRange; label: string }[] = [
  { value: "mtd", label: "MTD" },
  { value: "7d", label: "7d" },
  { value: "30d", label: "30d" },
  { value: "90d", label: "90d" },
];

/** Set while one Spending page replaces the other, when the focus was on the switch between them. */
let switchHadFocus = false;

export function SpendingHeader({
  segment,
  subtitle,
}: {
  segment: "work" | "personal";
  subtitle: string;
}) {
  const workHref = insightsStore.getRememberedRoute(`${INSIGHTS_BASE}/spending/work`);
  const personalHref = insightsStore.getRememberedRoute(`${INSIGHTS_BASE}/spending/personal`);
  // Each page has its own header, so the switch that was used is gone with the old page; the new one takes the focus over.
  const switchRef = useRef<HTMLDivElement | null>(null);
  useLayoutEffect(() => {
    const el = switchRef.current;
    if (switchHadFocus) el?.querySelector<HTMLElement>('[aria-current="page"]')?.focus({ preventScroll: true });
    switchHadFocus = false;
    return () => {
      switchHadFocus = Boolean(el?.contains(document.activeElement));
      // The new header mounts in this same commit; a page without one must not leave a request behind.
      queueMicrotask(() => {
        switchHadFocus = false;
      });
    };
  }, []);
  return (
    <div className="ins-heading">
      <div>
        <h1>Spending</h1>
        <p>{subtitle}</p>
      </div>
      <div ref={switchRef} className="ins-seg" role="group" aria-label="Spending type">
        <a href={workHref} aria-current={segment === "work" ? "page" : undefined}>
          Work
        </a>
        <a href={personalHref} aria-current={segment === "personal" ? "page" : undefined}>
          Personal
        </a>
      </div>
    </div>
  );
}

function budgetPill(state: Provider["budget_state"]) {
  switch (state) {
    case "over":
      return <StatusPill tone="crit">Over budget</StatusPill>;
    case "at":
      return <StatusPill tone="crit">At budget</StatusPill>;
    case "near":
      return <StatusPill tone="warn">Near budget</StatusPill>;
    case "incomplete":
      return <StatusPill tone="warn">Incomplete</StatusPill>;
    case "on_track":
      return <StatusPill tone="ok">On track</StatusPill>;
    case "no_budget":
      return <StatusPill tone="info">No budget</StatusPill>;
    case "unknown":
      return <StatusPill tone="warn">Unknown</StatusPill>;
  }
}

function monthBudgetPill(percent: number | null, coverage: Coverage) {
  if (coverage.excludes.length > 0) return <StatusPill tone="warn">Partial coverage</StatusPill>;
  if (percent === null) return <StatusPill tone="info">No budget</StatusPill>;
  if (percent > 100) return <StatusPill tone="crit">Over budget</StatusPill>;
  if (percent === 100) return <StatusPill tone="crit">At budget</StatusPill>;
  if (percent >= 80) return <StatusPill tone="warn">Near budget</StatusPill>;
  return <StatusPill tone="ok">On track</StatusPill>;
}

function providerStatusNotice(p: Provider, offsetMinutes: number) {
  const tz = formatOffsetLabel(offsetMinutes);
  if (p.status === "error") {
    const bits = [
      `Fetch failed${p.error?.http_status ? ` · ${p.error.http_status}` : ""}`,
      p.error?.kind === "auth" ? "Check the token" : p.error?.message || null,
      p.last_success_at ? `Last success ${formatDayTimeInOffset(p.last_success_at, offsetMinutes)} ${tz}` : null,
      p.next_attempt_at ? `Next attempt ${formatTimeInOffset(p.next_attempt_at, offsetMinutes)} ${tz}` : null,
    ].filter(Boolean);
    return <StatusPill tone="crit">{bits.join(". ")}.</StatusPill>;
  }
  if (p.status === "stale") {
    const bits = [
      p.through ? `Stale · known so far, through ${formatDayShort(p.through)}` : "Stale",
      p.next_attempt_at ? `Next attempt ${formatDayTimeInOffset(p.next_attempt_at, offsetMinutes)} ${tz}` : null,
    ].filter(Boolean);
    return <StatusPill tone="warn">{bits.join(". ")}.</StatusPill>;
  }
  if (p.flags.includes("awaiting")) {
    return <StatusPill tone="warn">Waiting for the first run</StatusPill>;
  }
  if (p.flags.includes("incomplete")) {
    return <StatusPill tone="warn">Partly fetched · known so far</StatusPill>;
  }
  return null;
}

export function SpendingWork({
  token,
  range,
  provider,
  fixed,
  onNavigate,
}: {
  token: string;
  range: WorkRange;
  provider: string;
  fixed: boolean;
  onNavigate: (hash: string, replace?: boolean) => void;
}) {
  const store = useInsightsStore();
  const hide = store.hide;
  const [data, setData] = useState<WorkResponse | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<unknown>(null);
  const [forecastOpen, setForecastOpen] = useState(false);
  const [reloadNonce, setReloadNonce] = useState(0);
  const genRef = useRef(insightsStore.getGeneration());
  genRef.current = insightsStore.getGeneration();
  const reqSeqRef = useRef(0);
  const providerRef = useRef(provider);
  providerRef.current = provider;

  const fetchWork = useCallback(
    async (signal: AbortSignal) => {
      const gen = genRef.current;
      const seq = ++reqSeqRef.current;
      setLoading(true);
      setError(null);
      try {
        const res = await insightsApi.spendingWork(token, { range, fixed }, signal);
        if (signal.aborted || !insightsStore.isCurrent(gen) || reqSeqRef.current !== seq) return;
        if (!res || typeof res !== "object" || !res.month || !Array.isArray(res.providers) || !res.daily) {
          throw new Error("Invalid work spending response");
        }
        setData(res);
        setLoading(false);
        const curProvider = providerRef.current;
        if (curProvider && !res.providers.some((p) => p.id === curProvider)) {
          onNavigate(
            serializeInsightsRoute({ view: "work", range, provider: "", fixed }),
            true,
          );
        }
      } catch (err) {
        if (signal.aborted || reqSeqRef.current !== seq) return;
        if (insightsStore.handleError(err, gen)) return;
        setError(err);
        setLoading(false);
      }
    },
    [token, range, fixed, onNavigate],
  );

  useEffect(() => {
    const ctrl = new AbortController();
    void fetchWork(ctrl.signal);
    const timer = window.setInterval(() => {
      if (!document.hidden) void fetchWork(ctrl.signal);
    }, 300_000);
    const onVis = () => {
      if (!document.hidden) void fetchWork(ctrl.signal);
    };
    document.addEventListener("visibilitychange", onVis);
    return () => {
      ctrl.abort();
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onVis);
    };
  }, [fetchWork, reloadNonce]);

  const updateRoute = (patch: Partial<{ range: WorkRange; provider: string; fixed: boolean }>) => {
    onNavigate(
      serializeInsightsRoute({
        view: "work",
        range: patch.range ?? range,
        provider: patch.provider ?? provider,
        fixed: patch.fixed ?? fixed,
      }),
    );
  };

  if (!data && loading) {
    return (
      <div className="ins-page" aria-busy="true">
        <SpendingHeader segment="work" subtitle="Provider usage and fixed bills · USD · UTC days" />
        <div className="ins-stack">
          <div className="ins-trio">
            <SkeletonBlock height={154} />
            <SkeletonBlock height={154} />
            <SkeletonBlock height={154} />
          </div>
          <SkeletonBlock height={340} />
          <SkeletonBlock height={300} />
        </div>
      </div>
    );
  }

  if (!data && error) {
    return (
      <div className="ins-page">
        <SpendingHeader segment="work" subtitle="Provider usage and fixed bills · USD · UTC days" />
        <BlockErrorCard
          title="Work spending unavailable"
          message="Could not load work spending."
          onRetry={() => setReloadNonce((n) => n + 1)}
        />
      </div>
    );
  }

  if (!data) return null;

  const { month, providers, daily } = data;
  const offset = data.today.utc_offset_minutes;
  const monthQual = formatCoverageQualifications(month.coverage);
  const dailyQual = formatCoverageQualifications(daily.coverage);
  const excludeNote = monthQual.excludesText;
  const pendingNote = monthQual.pendingText;
  const provisionalNote = monthQual.provisionalText;
  const provisionalOnly = monthQual.provisionalOnly;
  const estimatedNote = monthQual.estimatedText;
  const monthName = formatMonthName(month.id);

  // Month delta vs previous (only when both non-null and no excludes)
  const monthDeltaCents = (() => {
    const cur = parseMoneyCents(month.spent);
    const prev = parseMoneyCents(month.previous.amount);
    if (cur === null || prev === null) return null;
    return cur - prev;
  })();

  const dailySeries: BarSeries[] = daily.series.map((s) => ({
    id: s.provider,
    name: s.name,
    color: seriesColor(s.slot),
    values: s.values.map((v) => {
      const c = parseMoneyCents(v);
      return c === null ? null : centsToPlotNumber(c);
    }),
    states: s.states,
  }));

  const dailyValueText = (seriesIdx: number, k: number): string => {
    const raw = daily.series[seriesIdx];
    if (!raw) return "—";
    const v = raw.values[k];
    const st = raw.states[k];
    if (v === null || v === undefined) {
      if (st === "pending") return "Pending";
      if (st === "missing") return "Unknown";
      return "—";
    }
    return formatMoney(v, "USD", { hide });
  };

  const dailyTotalText = (k: number): string => {
    let acc = 0n;
    let count = 0;
    for (const s of daily.series) {
      const c = parseMoneyCents(s.values[k]);
      if (c !== null) {
        acc += c;
        count++;
      }
    }
    return count > 0 ? formatMoney(acc, "USD", { hide }) : "—";
  };

  const allUnconfigured = providers.length > 0 && providers.every((p) => p.status === "not_configured");

  return (
    <div className="ins-page" aria-busy={loading}>
      <SpendingHeader segment="work" subtitle="Provider usage and fixed bills · USD · UTC days" />

      <div className="ins-stack">
        {error ? (
          <div className="ins-box ins-warn ins-between" role="alert">
            <StatusPill tone="warn">
              Refresh failed · showing data from {formatTimeInOffset(data.as_of, offset)} {formatOffsetLabel(offset)}
            </StatusPill>
            <button type="button" className="ins-link" onClick={() => setReloadNonce((n) => n + 1)}>
              Retry
            </button>
          </div>
        ) : null}

        {excludeNote ? (
          <div className="ins-box ins-warn ins-between">
            <StatusPill tone="warn">{excludeNote}</StatusPill>
            <button
              type="button"
              className="ins-link"
              onClick={() => insightsStore.setSourcesDialogOpen(true)}
            >
              Source status
            </button>
          </div>
        ) : null}

        {allUnconfigured ? (
          <section className="ins-panel">
            <EmptyState
              title="No work providers configured"
              description="Configure at least one usage provider or fixed bill schedule in the collector to track work spending."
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
        ) : (
          <>
            {/* Three KPI tiles */}
            <div className="ins-trio ins-work-kpis">
              <section className="ins-panel ins-metric">
                <div className="ins-label">{monthName} to date</div>
                <ValueText>{formatMoney(month.spent, month.ccy, { hide })}</ValueText>
                <p>
                  <Fragments
                    items={[
                      month.budget !== null
                        ? `${formatPercent(month.percent, { hide })} of ${formatMoney(month.budget, month.ccy, { decimals: 0, hide })}`
                        : "No total budget",
                      month.left !== null ? `${formatMoney(month.left, month.ccy, { hide })} left` : null,
                      provisionalOnly ? "recorded to date" : null,
                    ]}
                  />
                </p>
                <div className="ins-work-meter">
                  {monthBudgetPill(month.percent, month.coverage)}
                  {month.percent !== null ? (
                    <TrackBar value={month.percent} max={100} marks={[50, 80, 100]} />
                  ) : null}
                </div>
              </section>

              <section className="ins-panel ins-metric">
                <div className="ins-label">Estimated month end</div>
                <ValueText>
                  {month.projection ? formatMoney(month.projection.amount, month.ccy, { hide }) : "—"}
                </ValueText>
                <p>
                  {month.projection
                    ? month.budget !== null
                      ? `${formatPercent(month.projection.percent, { hide })} of ${formatMoney(month.budget, month.ccy, { decimals: 0, hide })} budget`
                      : "Based on settled closed days"
                    : "Available after day 5 with closed days"}
                </p>
                <div className="ins-work-meter">
                  {month.projection ? (
                    month.projection.partial ? (
                      <StatusPill tone="warn">Partial estimate</StatusPill>
                    ) : (
                      monthBudgetPill(month.projection.percent, { ...month.coverage, excludes: [], pending: [], provisional: [] })
                    )
                  ) : (
                    <StatusPill tone="info">Not projected yet</StatusPill>
                  )}
                  {month.projection && month.projection.percent !== null ? (
                    <TrackBar value={month.projection.percent} max={100} marks={[50, 80, 100]} />
                  ) : null}
                </div>
              </section>

              <section className="ins-panel ins-metric">
                <div className="ins-label">Cost per merged PR</div>
                <ValueText>
                  {month.cost_per_merged_pr.reason === "ok"
                    ? formatMoney(month.cost_per_merged_pr.amount, month.ccy, { hide })
                    : "—"}
                </ValueText>
                <p>
                  {month.cost_per_merged_pr.reason === "ok"
                    ? `${formatMoney(month.spent, month.ccy, { hide })} ÷ ${month.cost_per_merged_pr.merged_prs} PRs · ${formatDayRange(month.from, month.through)}${provisionalOnly ? " · recorded to date" : ""}`
                    : month.cost_per_merged_pr.reason === "no_merges"
                      ? `No merged PRs in ${monthName}`
                      : month.cost_per_merged_pr.reason === "no_github"
                        ? "GitHub not configured"
                        : "Incomplete coverage"}
                </p>
                <a className="ins-link" href={`${INSIGHTS_BASE}/activity?range=mtd`}>
                  View activity <Icon name="arrow" size={15} />
                </a>
              </section>
            </div>

            {/* Provider budgets */}
            <section className="ins-panel">
              <div className="ins-head">
                <div>
                  <h2>Provider budgets</h2>
                  <p>
                    <Fragments
                      items={[
                        formatDayRange(month.from, month.through),
                        excludeNote,
                        pendingNote,
                        provisionalNote,
                        estimatedNote,
                      ]}
                    />
                  </p>
                </div>
                <SourcesButton asOf={data.as_of} offsetMinutes={offset} />
              </div>

              <div className="ins-provider ins-budhead" aria-hidden="true">
                <span>Provider</span>
                <div className="ins-scale">
                  {[50, 80, 100].map((mark) => (
                    <span key={mark} style={{ left: `${(mark / 115) * 100}%` }}>
                      {mark}%
                    </span>
                  ))}
                </div>
                <span className="ins-right">Spent / budget</span>
                <span className="ins-right">Used</span>
                <span className="ins-right">Status</span>
              </div>

              {providers.map((p) => {
                if (p.status === "not_configured") {
                  return (
                    <div key={p.id} id={`provider-${p.id}`} className="ins-row ins-prov-unconfigured">
                      <div className="ins-grow">
                        <strong>{p.name}</strong>
                        <p>Not configured. Its cost and budget are unknown and excluded from totals.</p>
                      </div>
                      <StatusPill tone="warn">Not configured</StatusPill>
                    </div>
                  );
                }

                const isOpen = provider === p.id;
                const notice = providerStatusNotice(p, offset);
                const partHeading =
                  p.part_label === "bill" ? "Bill" : p.part_label === "service" ? "Service" : "Model";
                const usageHeading =
                  p.usage_label === "charged" ? "Charged" : p.usage_label === "usage" ? "Usage" : "Tokens";
                const prevSpan = formatDayRange(p.previous.from, p.previous.to);
                const curSpan = formatDayRange(month.from, p.through ?? month.through);

                return (
                  <div key={p.id} id={`provider-${p.id}`} className="ins-prov">
                    <button
                      type="button"
                      className="ins-provider"
                      aria-expanded={isOpen}
                      aria-controls={`ins-parts-${p.id}`}
                      aria-label={spokenText(
                        `${p.name}, ${formatMoney(p.spent, "USD", { hide })} of ${formatMoney(p.budget, "USD", { decimals: 0, hide })}, ${formatPercent(p.percent, { hide })}`,
                      )}
                      onClick={() => updateRoute({ provider: isOpen ? "" : p.id })}
                    >
                      <span className="ins-inline">
                        <Icon name="next" size={14} className="ins-turn" />
                        <Swatch color={seriesColor(p.slot)} />
                        <span>{p.name}</span>
                      </span>
                      {p.percent !== null ? (
                        <TrackBar
                          value={p.percent}
                          max={115}
                          color={seriesColor(p.slot)}
                          marks={[50, 80, 100]}
                        />
                      ) : (
                        <span className="ins-track-unknown quiet small" aria-hidden="true">
                          —
                        </span>
                      )}
                      <span className="ins-right num">
                        {formatMoney(p.spent, "USD", { hide })}{" "}
                        <span className="quiet">
                          / {p.budget !== null ? formatMoney(p.budget, "USD", { decimals: 0, hide }) : "—"}
                        </span>
                      </span>
                      <strong className="ins-right">{formatPercent(p.percent, { hide })}</strong>
                      <span className="ins-right">{budgetPill(p.budget_state)}</span>
                    </button>

                    {notice && !isOpen ? <div className="ins-prov-notice">{notice}</div> : null}

                    {isOpen ? (
                      <div className="ins-box ins-prov-detail" id={`ins-parts-${p.id}`}>
                        {notice ? <div className="ins-space-bottom">{notice}</div> : null}
                        <table className="ins-table ins-fold ins-breakdown" aria-label={`${p.name} costs`}>
                          <thead>
                            <tr>
                              <th scope="col">{partHeading}</th>
                              <th scope="col">{curSpan}</th>
                              <th scope="col">Share</th>
                              <th scope="col">{usageHeading}</th>
                              <th scope="col">{prevSpan}</th>
                              <th scope="col">Change</th>
                            </tr>
                          </thead>
                          <tbody>
                            {p.parts.map((part) => {
                              let usageCell = "—";
                              if (p.part_label === "bill") {
                                if (part.charged_on) {
                                  usageCell = formatDayShort(part.charged_on);
                                } else if (part.due) {
                                  usageCell = `Due ${formatDayShort(part.due.on)} (${formatMoney(part.due.amount, "USD", { hide })})`;
                                } else if (part.spent === null) {
                                  usageCell = "Unknown · no coverage";
                                }
                              } else if (part.usage) {
                                const val = formatUsage(part.usage);
                                usageCell = part.usage.kind === "level" ? `${val} (level)` : val;
                              }

                              return (
                                <tr key={part.id}>
                                  <td>{part.name}</td>
                                  <td className="num">{formatMoney(part.spent, "USD", { hide })}</td>
                                  <td className="num" data-title="Share">
                                    {formatShare(part.share, hide)}
                                  </td>
                                  <td data-title={usageHeading}>{usageCell}</td>
                                  <td className="num" data-title={prevSpan}>
                                    {formatMoney(part.previous, "USD", { hide })}
                                  </td>
                                  <td className="num" data-title="Change">
                                    {formatPercent(part.change_percent, { signed: true, hide })}
                                  </td>
                                </tr>
                              );
                            })}
                          </tbody>
                          <tfoot>
                            <tr>
                              <td>Total</td>
                              <td className="num">{formatMoney(p.spent, "USD", { hide })}</td>
                              <td className="num">
                                {p.spent !== null && (parseMoneyCents(p.spent) ?? 0n) > 0n
                                  ? hide
                                    ? MASK
                                    : "100.0%"
                                  : "—"}
                              </td>
                              <td />
                              <td className="num">{formatMoney(p.previous.amount, "USD", { hide })}</td>
                              <td className="num">
                                {formatPercent(p.change_percent, { signed: true, hide })}
                              </td>
                            </tr>
                          </tfoot>
                        </table>

                        <p className="ins-space-sm quiet small">
                          {p.note ? `${p.note}. ` : ""}
                          {p.part_label !== "bill" && p.previous.amount !== null
                            ? `Cost change compares ${prevSpan} (${formatMoney(p.previous.amount, "USD", { hide })}) with ${curSpan}.`
                            : p.part_label === "bill"
                              ? "Posted on the charge date from schedule; future charges appear in the projection only."
                              : "Previous month comparison unavailable due to coverage gaps."}
                        </p>
                      </div>
                    ) : null}
                  </div>
                );
              })}

              <div className="ins-foot ins-between">
                <p className="quiet small">
                  <Fragments
                    items={[
                      monthDeltaCents !== null && month.previous.amount !== null
                        ? `${formatMoney(monthDeltaCents, "USD", { signed: true, hide })} vs ${formatDayRange(month.previous.from, month.previous.to)} (${formatMoney(month.previous.amount, "USD", { hide })})`
                        : "No full month-to-date comparison",
                      month.fx
                        ? `≈ ${formatMoney(month.fx.converted, "SGD", { hide })} · ${formatDayShort(month.fx.day)} FX`
                        : null,
                    ]}
                  />
                </p>
                <button type="button" className="ins-link" onClick={() => setForecastOpen(true)}>
                  <Icon name="info" size={15} />
                  <span>How estimates work</span>
                </button>
              </div>
            </section>

            {/* Daily cost chart */}
            <section className="ins-panel">
              <div className="ins-head">
                <div>
                  <h2>Daily cost by provider</h2>
                  <p>
                    <Fragments
                      items={[
                        `${formatMoney(daily.total, "USD", { hide })} recorded · ${formatDayRange(daily.range.from, daily.range.to)}`,
                        "UTC",
                        daily.include_fixed ? "includes fixed bills" : "excludes fixed bills",
                      ]}
                    />
                  </p>
                </div>
                <div className="ins-actions">
                  <label className="ins-check">
                    <input
                      type="checkbox"
                      checked={fixed}
                      onChange={(e) => updateRoute({ fixed: e.target.checked })}
                    />
                    <span>Include fixed bills</span>
                  </label>
                  <SegmentedControl
                    label="Time range"
                    value={range}
                    options={WORK_RANGE_OPTIONS}
                    onChange={(next) => updateRoute({ range: next })}
                  />
                </div>
              </div>

              <div className="ins-legend ins-space-bottom">
                {dailySeries.map((s) => (
                  <span key={s.id} className="ins-inline">
                    <Swatch color={s.color} />
                    <span>{s.name}</span>
                  </span>
                ))}
              </div>

              <DayBars
                name="Daily cost by provider"
                basis="USD · UTC day"
                days={daily.days}
                series={dailySeries}
                formatValue={(_v, s, k) => {
                  const idx = daily.series.findIndex((x) => x.provider === s.id);
                  return dailyValueText(idx, k);
                }}
                formatAxis={(v) => formatMoneyAxis(BigInt(Math.round(v * 100)), "USD", hide)}
                formatTotal={(_sum, k) => dailyTotalText(k)}
                dayNote={(k) => {
                  const notes: string[] = [];
                  for (const s of daily.series) {
                    const st = s.states[k];
                    if (st && st !== "complete") {
                      notes.push(`${s.name} ${dayStateMark(st).label.toLowerCase()}`);
                    }
                  }
                  return notes.join(" · ");
                }}
                note={
                  <Fragments
                    items={[
                      <span key="h" className="ins-inline">
                        <Swatch stripe />
                        Partial, pending or missing day
                      </span>,
                      dailyQual.excludesText,
                      dailyQual.pendingText,
                      dailyQual.provisionalText,
                      dailyQual.estimatedText,
                    ]}
                  />
                }
              />

              <p className="ins-topline quiet small">
                These filters affect only the chart. {monthName} totals include fixed bills and all repositories.
              </p>
            </section>
          </>
        )}
      </div>

      <Dialog open={forecastOpen} title="Work cost estimates" onClose={() => setForecastOpen(false)}>
        <p>
          Each usage provider’s average daily cost over its complete closed days of {monthName} is projected across{" "}
          {month.days_in_month} days, then scheduled fixed bills are added once.
        </p>
        <p>
          Open, settling, pending, incomplete and missing days are excluded from provider averages. Projections are
          hidden during the first five days of the month.
        </p>
        <p>
          Cost per merged PR divides recorded month-to-date costs (including posted fixed bills) by pull requests merged
          in {monthName} to date. It is a directional cost ratio, not a productivity measure.
        </p>
        {month.fx ? (
          <p>
            Indicative conversion uses the {formatDayShort(month.fx.day)} exchange rate ·{" "}
            {hide ? MASK : `1 USD = ${formatRate(month.fx.rate)} SGD`}.
          </p>
        ) : (
          <p>No recent USD/SGD exchange rate is stored within the carry limit.</p>
        )}
      </Dialog>
    </div>
  );
}
