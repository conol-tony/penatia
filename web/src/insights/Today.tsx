// Today landing view (CONTRACT.md §2.3 Today & §5.1–§5.2).

import { useCallback, useEffect, useRef, useState } from "react";
import type { Device } from "../api";
import type { HostHealth } from "../host";
import { insightsApi } from "./api";
import { AttentionPanel } from "./Attention";
import { DayLine } from "./charts/DayLine";
import { Spark } from "./charts/Spark";
import {
  addDays,
  formatDayFull,
  formatDayLong,
  formatDayRange,
  formatDayShort,
  formatMonthName,
  formatMonthShort,
  formatOffsetLabel,
  formatOffsetZoneName,
  formatTimeInOffset,
  weekdayShort,
} from "./dates";
import { formatCoverageQualifications } from "./issues";
import { Machines } from "./Machines";
import {
  centsToPlotNumber,
  formatInteger,
  formatMoney,
  formatMoneyAxis,
  formatPercent,
  parseMoneyCents,
} from "./money";
import { INSIGHTS_BASE } from "./routes";
import { SourcesButton } from "./Sources";
import { insightsStore, useInsightsStore } from "./store";
import type { Pace, TodayResponse } from "./types";
import {
  BlockErrorCard,
  EmptyState,
  Fragments,
  Icon,
  SegmentedControl,
  SkeletonBlock,
  StatusPill,
  Swatch,
  TableDisclosure,
  ValueText,
} from "./ui";

const PACE_OPTIONS: readonly { value: "personal" | "work"; label: string }[] = [
  { value: "personal", label: "Personal" },
  { value: "work", label: "Work" },
];

function moneySeriesToNumbers(values: readonly (string | null)[]): (number | null)[] {
  return values.map((v) => {
    const c = parseMoneyCents(v);
    return c === null ? null : centsToPlotNumber(c);
  });
}

export function Today({
  token,
  devices,
  healthOf,
  connected,
  now,
}: {
  token: string;
  devices: Device[] | undefined;
  healthOf: (device: Device) => HostHealth | undefined;
  connected: boolean;
  now: number;
}) {
  const store = useInsightsStore();
  const hide = store.hide;
  const [data, setData] = useState<TodayResponse | null>(() => store.todayCache ?? null);
  const [loadedAt, setLoadedAt] = useState<number | null>(() => store.todayCacheAt ?? null);
  const [loading, setLoading] = useState(!store.todayCache);
  const [error, setError] = useState<unknown>(null);
  const [paceTab, setPaceTab] = useState<"personal" | "work">("personal");
  const [reloadNonce, setReloadNonce] = useState(0);
  const genRef = useRef(insightsStore.getGeneration());
  genRef.current = insightsStore.getGeneration();
  const reqSeqRef = useRef(0);

  const fetchToday = useCallback(
    async (signal: AbortSignal) => {
      const gen = genRef.current;
      const seq = ++reqSeqRef.current;
      setLoading(true);
      setError(null);
      try {
        const res = await insightsApi.today(token, signal);
        if (signal.aborted || !insightsStore.isCurrent(gen) || reqSeqRef.current !== seq) return;
        if (!res || typeof res !== "object" || !res.today || !res.errors) {
          throw new Error("Invalid today response");
        }
        setData(res);
        setLoadedAt(Date.now());
        setLoading(false);
        insightsStore.setTodayCache(res, gen);
      } catch (err) {
        if (signal.aborted || reqSeqRef.current !== seq) return;
        if (insightsStore.handleError(err, gen)) return;
        setError(err);
        setLoading(false);
      }
    },
    [token],
  );

  useEffect(() => {
    const ctrl = new AbortController();
    void fetchToday(ctrl.signal);
    const timer = window.setInterval(() => {
      if (!document.hidden) void fetchToday(ctrl.signal);
    }, 300_000);
    const onVis = () => {
      if (!document.hidden) void fetchToday(ctrl.signal);
    };
    document.addEventListener("visibilitychange", onVis);
    return () => {
      ctrl.abort();
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onVis);
    };
  }, [fetchToday, reloadNonce, store.todayNonce]);

  const retry = () => setReloadNonce((n) => n + 1);

  if (!data && loading) {
    return (
      <div className="ins-page" aria-busy="true">
        <div className="ins-heading">
          <div>
            <h1>Today</h1>
            <p>Loading today’s summary…</p>
          </div>
        </div>
        <div className="ins-stack">
          <div className="ins-trio">
            <SkeletonBlock height={166} />
            <SkeletonBlock height={166} />
            <SkeletonBlock height={166} />
          </div>
          <div className="ins-split">
            <SkeletonBlock height={320} />
            <SkeletonBlock height={320} />
          </div>
        </div>
      </div>
    );
  }

  if (!data && error) {
    return (
      <div className="ins-page">
        <div className="ins-heading">
          <div>
            <h1>Today</h1>
            <p>Summary unavailable</p>
          </div>
        </div>
        <BlockErrorCard title="Today unavailable" message="Could not load today’s summary." onRetry={retry} />
      </div>
    );
  }

  if (!data) return null;

  const offset = data.today.utc_offset_minutes;
  const activePace: Pace | null = data.pace ? data.pace[paceTab] : null;

  const renderPace = () => {
    if (data.errors.pace) {
      return <BlockErrorCard title="Spending pace" onRetry={retry} />;
    }
    const header = (
      <div className="ins-head">
        <div>
          <h2>Spending pace</h2>
          <p>Cumulative spend by day of month</p>
        </div>
        <SegmentedControl label="Spending pace" value={paceTab} options={PACE_OPTIONS} onChange={setPaceTab} />
      </div>
    );

    if (!activePace) {
      const workExcludes =
        paceTab === "work" && data.work && data.work.coverage.excludes.length > 0
          ? formatCoverageQualifications(data.work.coverage).excludesText
          : null;
      return (
        <section className="ins-panel">
          {header}
          <EmptyState
            title="— · No comparison yet"
            description={
              paceTab === "personal"
                ? "Verified current and previous month bank history are needed to compare spending."
                : workExcludes
                  ? `Work pace is unavailable (${workExcludes}).`
                  : "Comparable work spending pace is not available yet."
            }
            action={
              <a
                className="ins-link"
                href={paceTab === "personal" ? `${INSIGHTS_BASE}/spending/personal` : `${INSIGHTS_BASE}/spending/work`}
              >
                {paceTab === "personal" ? "Personal spending" : "Work spending"} <Icon name="arrow" size={15} />
              </a>
            }
          />
        </section>
      );
    }

    const curMonthName = formatMonthName(activePace.current.month);
    const prevMonthName = formatMonthName(activePace.previous.month);
    const prevShort = formatMonthShort(activePace.previous.month);
    const daysCount = Math.max(activePace.current.cumulative.length, activePace.previous.cumulative.length, 31);
    const dayLabels = Array.from({ length: daysCount }, (_, k) => `Day ${k + 1}`);
    const axisLabels = Array.from({ length: daysCount }, (_, k) => String(k + 1));

    const curSeries = {
      id: "current",
      name: curMonthName,
      color: "var(--s1)",
      values: moneySeriesToNumbers(activePace.current.cumulative),
      endDot: true,
    };
    const prevSeries = {
      id: "previous",
      name: prevMonthName,
      color: "var(--other)",
      values: moneySeriesToNumbers(activePace.previous.cumulative),
      dashed: true,
      endDot: true,
    };

    const basisText = `${activePace.ccy} · ${activePace.basis === "utc" ? "UTC" : formatOffsetZoneName(offset)}`;
    const paceQual = formatCoverageQualifications(activePace.coverage);
    const noteParts: string[] = [];
    if (paceQual.excludesText) noteParts.push(paceQual.excludesText);
    if (paceQual.pendingText) noteParts.push(paceQual.pendingText);
    if (paceQual.provisionalText) noteParts.push(paceQual.provisionalText);
    if (paceTab === "personal") {
      noteParts.push(`Through day ${activePace.limit}${activePace.later_excluded ? " · later entries excluded" : ""}`);
    }

    return (
      <section className="ins-panel">
        {header}
        <div className="ins-between ins-space-bottom">
          <div className="ins-legend">
            <span className="ins-inline">
              <Swatch color="var(--s1)" />
              <span>{curMonthName}</span>
            </span>
            <span className="ins-inline">
              <Swatch color="var(--other)" dashed />
              <span>{prevMonthName}</span>
            </span>
          </div>
          <p className="quiet small">
            {activePace.delta !== null
              ? `${formatMoney(activePace.delta, activePace.ccy, { signed: true, hide })} vs 1–${activePace.limit} ${prevShort}`
              : "No comparable delta"}
          </p>
        </div>

        <DayLine
          name={`${paceTab === "work" ? "Work" : "Personal"} spending pace`}
          basis={basisText}
          labels={dayLabels}
          axisLabels={axisLabels}
          tickIndices={[0, 4, 9, 14, 19, 24, daysCount - 1]}
          series={[curSeries, prevSeries]}
          zero
          fillFirst
          gapHatch={false}
          height={216}
          formatValue={(_v, s, k) => {
            const raw = s.id === "current" ? activePace.current.cumulative[k] : activePace.previous.cumulative[k];
            return formatMoney(raw ?? null, activePace.ccy, { hide });
          }}
          formatAxis={(v) => formatMoneyAxis(BigInt(Math.round(v * 100)), activePace.ccy, hide)}
          pointNote={(k) => (k >= activePace.limit ? `${curMonthName} outside coverage` : "")}
          note={noteParts.join(" · ")}
        />
      </section>
    );
  };

  const renderShipped = () => {
    if (data.errors.shipped) {
      return <BlockErrorCard title="Shipped" onRetry={retry} />;
    }
    const sh = data.shipped;
    const throughText = sh?.through ? `Through ${formatTimeInOffset(sh.through, 0)} UTC` : "UTC";
    return (
      <section className="ins-panel" aria-label="Shipped">
        <div className="ins-head">
          <div>
            <h2>Shipped</h2>
            <p>{throughText}</p>
          </div>
          <a className="ins-link" href={`${INSIGHTS_BASE}/activity?range=7d`}>
            Activity <Icon name="arrow" size={15} />
          </a>
        </div>

        {!sh || sh.state === "not_configured" ? (
          <EmptyState
            title="GitHub is not configured"
            description="Configure a read-only GitHub token in the collector to collect commits, pull requests, reviews and runs."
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
        ) : (
          <>
            <table className="ins-table" aria-label="Shipped">
              <thead>
                <tr>
                  <th scope="col">Metric</th>
                  <th scope="col">Yesterday</th>
                  <th scope="col">Last 7 days</th>
                </tr>
              </thead>
              <tbody>
                <tr>
                  <td>Commits</td>
                  <td className="num">{formatInteger(sh.yesterday?.commits ?? null)}</td>
                  <td className="num">{formatInteger(sh.last7?.commits ?? null)}</td>
                </tr>
                <tr>
                  <td>PRs merged</td>
                  <td className="num">{formatInteger(sh.yesterday?.prs_merged ?? null)}</td>
                  <td className="num">{formatInteger(sh.last7?.prs_merged ?? null)}</td>
                </tr>
                <tr>
                  <td>Reviews given</td>
                  <td className="num">{formatInteger(sh.yesterday?.reviews ?? null)}</td>
                  <td className="num">{formatInteger(sh.last7?.reviews ?? null)}</td>
                </tr>
                <tr>
                  <td>CI pass rate</td>
                  <td className="num">{formatPercent(sh.yesterday?.ci_pass_rate ?? null)}</td>
                  <td className="num">{formatPercent(sh.last7?.ci_pass_rate ?? null)}</td>
                </tr>
                <tr>
                  <td>Failed runs</td>
                  <td className="num">{formatInteger(sh.yesterday?.failed_runs ?? null)}</td>
                  <td className="num">{formatInteger(sh.last7?.failed_runs ?? null)}</td>
                </tr>
              </tbody>
            </table>

            {sh.daily.length > 0 ? (
              <div className="ins-daily-ship">
                <div className="ins-between">
                  <h3>Daily commits</h3>
                  <small>
                    {formatDayRange(sh.daily[0]!.day, sh.daily[sh.daily.length - 1]!.day)} · Today so far
                  </small>
                </div>
                <div className="ins-seven">
                  {(() => {
                    const peak = Math.max(1, ...sh.daily.map((d) => d.commits ?? 0));
                    return sh.daily.map((d) => {
                      const pctH = d.commits !== null ? Math.round((100 * d.commits) / peak) : 24;
                      const isMissing = d.commits === null || d.state === "missing" || d.state === "pending";
                      const isHatched = d.state !== "complete" && d.state !== "estimated";
                      const spokenCount =
                        d.commits === null
                          ? "unknown commits (no coverage)"
                          : d.state === "incomplete"
                            ? `at least ${d.commits} ${d.commits === 1 ? "commit" : "commits"} (incomplete)`
                            : `${d.commits} ${d.commits === 1 ? "commit" : "commits"}`;
                      return (
                        <a
                          key={d.day}
                          href={`${INSIGHTS_BASE}/activity?range=7d&day=${d.day}&focus=events`}
                          aria-label={`${formatDayFull(d.day)} · ${spokenCount}, see events`}
                        >
                          <b>{d.commits === null ? "—" : d.state === "incomplete" ? `≥${d.commits}` : d.commits}</b>
                          <span>
                            <i
                              className={
                                isMissing
                                  ? "ins-bar-missing"
                                  : isHatched
                                    ? "ins-bar-hatched"
                                    : undefined
                              }
                              style={{ height: `${pctH}%` }}
                            />
                          </span>
                          <span>{weekdayShort(d.day)}</span>
                        </a>
                      );
                    });
                  })()}
                </div>
                <TableDisclosure name="Daily commits (last 7 days)">
                  <table className="ins-table ins-numbers" aria-label="Daily commits (last 7 days)">
                    <thead>
                      <tr>
                        <th scope="col">Date</th>
                        <th scope="col">Commits</th>
                        <th scope="col">State</th>
                      </tr>
                    </thead>
                    <tbody>
                      {sh.daily.map((d) => (
                        <tr key={d.day}>
                          <td>{formatDayFull(d.day)}</td>
                          <td className="num">
                            {d.commits === null ? "—" : d.state === "incomplete" ? `≥${d.commits}` : d.commits}
                          </td>
                          <td>{d.state}</td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </TableDisclosure>
              </div>
            ) : null}
          </>
        )}
      </section>
    );
  };

  return (
    <div className="ins-page" aria-busy={loading}>
      <div className="ins-heading">
        <div>
          <h1>Today</h1>
          <p>
            {formatDayLong(data.today.local)} · {formatOffsetZoneName(offset)}
          </p>
        </div>
        <SourcesButton asOf={data.as_of} offsetMinutes={offset} />
      </div>

      <div className="ins-stack">
        {error && loadedAt ? (
          <div className="ins-box ins-warn ins-between" role="alert">
            <StatusPill tone="warn">
              Refresh failed · showing data from {formatTimeInOffset(loadedAt, offset)} {formatOffsetLabel(offset)}
            </StatusPill>
            <button type="button" className="ins-link" onClick={retry}>
              Retry
            </button>
          </div>
        ) : null}

        {/* Three linked tiles */}
        <div className="ins-trio">
          {/* Assets tile */}
          {data.errors.assets ? (
            <BlockErrorCard title="Total assets" onRetry={retry} />
          ) : (
            <a className="ins-panel ins-metric ins-tile" href={`${INSIGHTS_BASE}/wealth`}>
              <div className="ins-between ins-label">
                <span className="ins-inline">
                  <Icon name="wealth" size={17} />
                  <span>Total assets</span>
                </span>
                <Icon name="up" size={17} className="ins-action" />
              </div>
              {data.assets ? (
                <>
                  <ValueText>{formatMoney(data.assets.total, data.assets.ccy, { hide })}</ValueText>
                  <p className="ins-tile-note">
                    {data.assets.partial ? (
                      <Fragments
                        items={[
                          <StatusPill key="p" tone="warn">
                            Partial · excludes {data.assets.excludes.map((e) => e.name).join(", ")}
                          </StatusPill>,
                          "Changes unavailable",
                        ]}
                      />
                    ) : (
                      (() => {
                        const yesterdayLocal = addDays(data.today.local, -1);
                        const prevMonthEndLocal = addDays(`${data.today.local.slice(0, 7)}-01`, -1);
                        const dayAnchor = data.assets.change_day?.since
                          ? data.assets.change_day.since === yesterdayLocal
                            ? "today"
                            : `since ${formatDayShort(data.assets.change_day.since)}`
                          : "today";
                        const monthAnchor = data.assets.change_month?.since
                          ? data.assets.change_month.since === prevMonthEndLocal
                            ? "MTD"
                            : `since ${formatDayShort(data.assets.change_month.since)}`
                          : "MTD";
                        return (
                          <Fragments
                            items={[
                              data.assets.change_day
                                ? `${formatMoney(data.assets.change_day.amount, data.assets.ccy, { signed: true, hide })} ${dayAnchor}`
                                : null,
                              data.assets.change_month
                                ? `${formatMoney(data.assets.change_month.amount, data.assets.ccy, { signed: true, hide })} ${monthAnchor}`
                                : null,
                            ]}
                          />
                        );
                      })()
                    )}
                  </p>
                  <Spark
                    label="Total assets trend"
                    values={moneySeriesToNumbers(data.assets.trend.values)}
                    hide={hide}
                  />
                </>
              ) : (
                <>
                  <ValueText>—</ValueText>
                  <p className="ins-tile-note">No holdings configured</p>
                </>
              )}
            </a>
          )}

          {/* Work spend tile */}
          {data.errors.work ? (
            <BlockErrorCard title="Work spend MTD" onRetry={retry} />
          ) : (
            <a className="ins-panel ins-metric ins-tile" href={`${INSIGHTS_BASE}/spending/work`}>
              <div className="ins-between ins-label">
                <span className="ins-inline">
                  <Icon name="work" size={17} />
                  <span>Work spend MTD</span>
                </span>
                <Icon name="up" size={17} className="ins-action" />
              </div>
              {data.work ? (
                (() => {
                  const wq = formatCoverageQualifications(data.work.coverage);
                  return (
                    <>
                      <ValueText>{formatMoney(data.work.spent, data.work.ccy, { hide })}</ValueText>
                      <p className="ins-tile-note">
                        <Fragments
                          items={[
                            data.work.budget !== null
                              ? `${formatPercent(data.work.percent, { hide })} of ${formatMoney(data.work.budget, data.work.ccy, { decimals: 0, hide })}`
                              : null,
                            wq.excludesText ? (
                              <StatusPill key="ex" tone="warn">
                                {wq.excludesText}
                              </StatusPill>
                            ) : null,
                            wq.pendingText,
                            wq.provisionalText,
                            wq.provisionalOnly ? "recorded to date" : null,
                          ]}
                        />
                      </p>
                      <Spark
                        label="Work spend trend"
                        values={moneySeriesToNumbers(data.work.trend.values)}
                        hide={hide}
                      />
                    </>
                  );
                })()
              ) : (
                <>
                  <ValueText>—</ValueText>
                  <p className="ins-tile-note">No work providers configured</p>
                </>
              )}
            </a>
          )}

          {/* Personal spend tile */}
          {data.errors.personal ? (
            <BlockErrorCard title="Personal spend MTD" onRetry={retry} />
          ) : (
            <a
              className="ins-panel ins-metric ins-tile"
              href={
                data.personal
                  ? `${INSIGHTS_BASE}/spending/personal?month=${encodeURIComponent(data.personal.month)}`
                  : `${INSIGHTS_BASE}/spending/personal`
              }
            >
              <div className="ins-between ins-label">
                <span className="ins-inline">
                  <Icon name="spending" size={17} />
                  <span>Personal spend MTD</span>
                </span>
                <Icon name="up" size={17} className="ins-action" />
              </div>
              {data.personal ? (
                <>
                  <ValueText>
                    {data.personal.state === "empty"
                      ? "—"
                      : formatMoney(data.personal.spent, data.personal.ccy, { hide })}
                  </ValueText>
                  <p className="ins-tile-note">
                    {data.personal.state === "empty" ? (
                      "Unknown · Import a DBS CSV"
                    ) : data.personal.compared ? (
                      (() => {
                        const cur = parseMoneyCents(data.personal.compared.current);
                        const prev = parseMoneyCents(data.personal.compared.previous);
                        const diff = cur !== null && prev !== null ? cur - prev : null;
                        const laterCents = parseMoneyCents(data.personal.later);
                        const prevMonthIso = addDays(`${data.personal.month}-01`, -1).slice(0, 7);
                        const prevMoShort = formatMonthShort(prevMonthIso);
                        return (
                          <Fragments
                            items={[
                              data.personal.budget !== null
                                ? `${formatPercent(data.personal.percent, { hide })} of ${formatMoney(data.personal.budget, data.personal.ccy, { decimals: 0, hide })}`
                                : null,
                              diff !== null
                                ? `${formatMoney(diff, data.personal.ccy, { signed: true, hide })} vs 1–${data.personal.compared.days} ${prevMoShort}`
                                : null,
                              laterCents !== null && laterCents !== 0n
                                ? `${formatMoney(laterCents, data.personal.ccy, { signed: true, hide })} later`
                                : null,
                            ]}
                          />
                        );
                      })()
                    ) : data.personal.state === "partial" ? (
                      "Partial bank coverage"
                    ) : data.personal.state === "manual_only" ? (
                      "Manual entries only"
                    ) : (
                      data.personal.through ? `Through ${formatDayShort(data.personal.through)}` : "Recorded"
                    )}
                  </p>
                  {data.personal.state !== "empty" ? (
                    <Spark
                      label="Personal daily spending"
                      values={moneySeriesToNumbers(data.personal.daily.values)}
                      bars
                      hide={hide}
                    />
                  ) : null}
                </>
              ) : (
                <>
                  <ValueText>—</ValueText>
                  <p className="ins-tile-note">Unknown · Import a DBS CSV</p>
                </>
              )}
            </a>
          )}
        </div>

        {/* Pace + Needs attention */}
        <div className="ins-split ins-today-grid">
          {renderPace()}
          <AttentionPanel
            attention={data.attention}
            sources={data.sources}
            todayErrors={data.errors}
            devices={devices}
            healthOf={healthOf}
            connected={connected}
            now={now}
            offsetMinutes={offset}
            hide={hide}
            onRetry={retry}
          />
        </div>

        {/* Shipped + Machines */}
        <div className="ins-split">
          {renderShipped()}
          <Machines
            devices={devices}
            healthOf={healthOf}
            connected={connected}
            now={now}
            offsetMinutes={offset}
          />
        </div>
      </div>
    </div>
  );
}
