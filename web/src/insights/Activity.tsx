// Activity view (CONTRACT.md §2.3 Activity & §5.1).

import { useCallback, useEffect, useRef, useState } from "react";
import { insightsApi, isApiError } from "./api";
import { type BarSeries, DayBars } from "./charts/DayBars";
import { DayLine } from "./charts/DayLine";
import { Heatmap } from "./charts/Heatmap";
import {
  formatDayFull,
  formatDayRange,
  addDays,
  formatDayShort,
  formatDuration,
  formatOffsetLabel,
  formatTimeInOffset,
} from "./dates";
import { dayStateMark, formatSourceStatus } from "./issues";
import { formatInteger, formatPercent } from "./money";
import { readCurrentViewMemory, writeCurrentViewMemory } from "./privacy";
import { type ActivityRange, serializeInsightsRoute, validateEventUrl } from "./routes";
import { SourcesButton } from "./Sources";
import { insightsStore, useInsightsStore } from "./store";
import type {
  ActivityDayResponse,
  ActivityRepoResponse,
  ActivityRepositoryRow,
  ActivityResponse,
  Day,
  PullRequest,
  Run,
} from "./types";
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

const ACTIVITY_RANGE_OPTIONS: readonly { value: ActivityRange; label: string }[] = [
  { value: "mtd", label: "MTD" },
  { value: "7d", label: "7d" },
  { value: "30d", label: "30d" },
  { value: "90d", label: "90d" },
];

type SortKey = "name" | "commits" | "additions" | "deletions" | "prs_merged" | "reviews" | "ci_pass_rate" | "median_run_s" | "last_commit";

function formatStatDelta(
  stat: { value: number | null; previous: number | null },
  days: number,
  suffix = "",
): string {
  if (stat.value === null || stat.previous === null) return "No comparison";
  const d = stat.value - stat.previous;
  if (d === 0) return `Same as prior ${days}d`;
  return `${formatInteger(d, true)}${suffix} vs prior ${days}d`;
}

function runStatusPill(r: Run) {
  if (r.result === "passed") return <StatusPill tone="ok">Passed</StatusPill>;
  if (r.result === "failed") {
    return <StatusPill tone="crit">{r.timed_out ? "Timed out" : "Failed"}</StatusPill>;
  }
  return <StatusPill tone="info">Cancelled</StatusPill>;
}

export function Activity({
  token,
  range,
  repo,
  day,
  focus,
  onNavigate,
}: {
  token: string;
  range: ActivityRange;
  repo: string;
  day: Day | null;
  focus: "events" | null;
  onNavigate: (hash: string, replace?: boolean) => void;
}) {
  const store = useInsightsStore();
  const reqKey = `${range}|${repo}`;
  const [loaded, setLoaded] = useState<{
    key: string;
    range: ActivityRange;
    repo: string;
    data: ActivityResponse;
  } | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<{ key: string; err: unknown } | null>(null);
  // One counter refreshes the report and whatever detail is open under it.
  const [reloadNonce, setReloadNonce] = useState(0);

  const dayKey = day ? `${day}|${repo}` : "";
  const [dayLoaded, setDayLoaded] = useState<{ key: string; data: ActivityDayResponse } | null>(null);
  const [dayLoading, setDayLoading] = useState(false);
  const [dayError, setDayError] = useState<{ key: string; err: unknown } | null>(null);
  const [dayRetryNonce, setDayRetryNonce] = useState(0);

  const [openRepo, setOpenRepo] = useState<string>(() => readCurrentViewMemory().openRepo ?? "");
  const repoKey = openRepo ? `${openRepo}|${range}` : "";
  const [repoLoaded, setRepoLoaded] = useState<{ key: string; data: ActivityRepoResponse } | null>(null);
  const [repoLoading, setRepoLoading] = useState(false);
  const [repoError, setRepoError] = useState<{ key: string; err: unknown } | null>(null);
  const [repoRetryNonce, setRepoRetryNonce] = useState(0);

  const [sort, setSort] = useState<[SortKey, 1 | -1]>(["commits", -1]);
  const [moreRuns, setMoreRuns] = useState(false);
  const [activePr, setActivePr] = useState<PullRequest | null>(null);
  const [activeRun, setActiveRun] = useState<Run | null>(null);

  const eventsRef = useRef<HTMLElement | null>(null);
  const genRef = useRef(insightsStore.getGeneration());
  genRef.current = insightsStore.getGeneration();
  const mainSeqRef = useRef(0);
  const daySeqRef = useRef(0);
  const repoSeqRef = useRef(0);
  const knownReposRef = useRef<Set<string> | null>(null);
  // Choosing a day never re-reads the report, so its request only looks at the current day when it must rewrite the URL.
  const placeRef = useRef({ day, focus });
  placeRef.current = { day, focus };
  /** A report that was just read for this key while validating the URL; the next effect run does not read it again. */
  const justLoadedKeyRef = useRef<string | null>(null);
  const eventsFocusPendingRef = useRef(false);

  // Restore openRepo from opaque history.state memory on generation change or same-view Back/Forward
  useEffect(() => {
    const syncMemory = () => setOpenRepo(readCurrentViewMemory().openRepo ?? "");
    syncMemory();
    window.addEventListener("popstate", syncMemory);
    window.addEventListener("hashchange", syncMemory);
    return () => {
      window.removeEventListener("popstate", syncMemory);
      window.removeEventListener("hashchange", syncMemory);
    };
  }, [store.generation, range, repo, day]);

  const fetchActivity = useCallback(
    async (signal: AbortSignal) => {
      const gen = genRef.current;
      const seq = ++mainSeqRef.current;
      const key = `${range}|${repo}`;

      // Validate dynamic `repo` against known repo catalogue before sending an unvalidated query.
      if (repo && knownReposRef.current && !knownReposRef.current.has(repo)) {
        onNavigate(serializeInsightsRoute({ view: "activity", range, repo: "", ...placeRef.current }), true);
        return;
      }

      setLoading(true);
      setError(null);
      try {
        let targetRepo: string | null = repo || null;
        if (targetRepo && !knownReposRef.current) {
          // Direct entry with a repo filter: fetch unfiltered first to validate the repository id.
          const catalogRes = await insightsApi.activity(token, { range, repo: null }, signal);
          if (signal.aborted || !insightsStore.isCurrent(gen) || mainSeqRef.current !== seq) return;
          if (!catalogRes || typeof catalogRes !== "object" || !catalogRes.today || !Array.isArray(catalogRes.repos)) {
            throw new Error("Invalid activity response");
          }
          knownReposRef.current = new Set(catalogRes.repos.map((r) => r.id));
          if (!knownReposRef.current.has(targetRepo)) {
            setLoaded({ key: `${range}|`, range, repo: "", data: catalogRes });
            setLoading(false);
            justLoadedKeyRef.current = `${range}|`;
            onNavigate(serializeInsightsRoute({ view: "activity", range, repo: "", ...placeRef.current }), true);
            return;
          }
        }

        const res = await insightsApi.activity(token, { range, repo: targetRepo }, signal);
        if (signal.aborted || !insightsStore.isCurrent(gen) || mainSeqRef.current !== seq) return;
        if (!res || typeof res !== "object" || !res.today || !Array.isArray(res.repos)) {
          throw new Error("Invalid activity response");
        }
        if (!targetRepo) {
          knownReposRef.current = new Set(res.repos.map((r) => r.id));
        }
        setLoaded({ key, range, repo: targetRepo ?? "", data: res });
        setLoading(false);
      } catch (err) {
        if (signal.aborted || mainSeqRef.current !== seq) return;
        if (insightsStore.handleError(err, gen)) return;
        // Contract §5.1 / Fable #6: on 404 not_found or 400 bad_request for a repo filter, drop it and refetch cleanly.
        if (repo && isApiError(err) && (err.status === 404 || err.status === 400)) {
          onNavigate(serializeInsightsRoute({ view: "activity", range, repo: "", ...placeRef.current }), true);
          return;
        }
        setError({ key, err });
        setLoading(false);
      }
    },
    [token, range, repo, onNavigate],
  );

  useEffect(() => {
    const justLoaded = justLoadedKeyRef.current;
    justLoadedKeyRef.current = null;
    if (justLoaded === `${range}|${repo}`) return;
    const ctrl = new AbortController();
    void fetchActivity(ctrl.signal);
    return () => ctrl.abort();
  }, [fetchActivity, range, repo, reloadNonce]);

  useEffect(() => {
    const refresh = () => {
      if (!document.hidden) setReloadNonce((n) => n + 1);
    };
    const timer = window.setInterval(refresh, 300_000);
    document.addEventListener("visibilitychange", refresh);
    return () => {
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", refresh);
    };
  }, []);

  // Focus and scrolling follow a navigation to a day, never a refresh of the day already shown.
  useEffect(() => {
    eventsFocusPendingRef.current = Boolean(day) && focus === "events";
  }, [day, repo, focus]);

  const data = loaded?.data ?? null;
  const dataAsOf = loaded?.data.as_of ?? null;
  const displayRange: ActivityRange = loaded?.range ?? range;
  const displayRepo: string = loaded?.repo ?? repo;
  const isStaleFilter = Boolean(loaded && loaded.key !== reqKey);

  // Without the heatmap block the span is still known: 365 UTC days ending today (§2.3).
  const minDay = data ? data.heatmap?.from ?? addDays(data.today.utc, -364) : null;
  const maxDay = data ? data.heatmap?.to ?? data.today.utc : null;
  const dayAllowed = !day || !data || !minDay || !maxDay ? null : day >= minDay && day <= maxDay && day <= data.today.utc;

  // Fetch day events when `day` is selected, ONLY after validating `day` against the heatmap span.
  useEffect(() => {
    if (!day) {
      setDayLoaded(null);
      setDayError(null);
      setDayLoading(false);
      return;
    }
    if (dayAllowed === null) return;
    if (!dayAllowed) {
      setDayLoaded(null);
      setDayError(null);
      setDayLoading(false);
      onNavigate(serializeInsightsRoute({ view: "activity", range, repo, day: null, focus: null }), true);
      return;
    }
    if (repo && knownReposRef.current && !knownReposRef.current.has(repo)) {
      return;
    }

    const gen = genRef.current;
    const seq = ++daySeqRef.current;
    const key = `${day}|${repo}`;
    const ctrl = new AbortController();
    setDayLoading(true);
    setDayError(null);
    insightsApi
      .activityDay(token, { day, repo: repo || null }, ctrl.signal)
      .then((res) => {
        if (ctrl.signal.aborted || !insightsStore.isCurrent(gen) || daySeqRef.current !== seq) return;
        setDayLoaded({ key, data: res });
        setDayLoading(false);
        if (eventsFocusPendingRef.current) {
          eventsFocusPendingRef.current = false;
          requestAnimationFrame(() => {
            eventsRef.current?.focus({ preventScroll: true });
            eventsRef.current?.scrollIntoView({ block: "nearest" });
          });
        }
      })
      .catch((err) => {
        if (ctrl.signal.aborted || daySeqRef.current !== seq) return;
        if (insightsStore.handleError(err, gen)) return;
        if (isApiError(err) && (err.status === 404 || err.status === 400)) {
          onNavigate(serializeInsightsRoute({ view: "activity", range, repo, day: null, focus: null }), true);
          return;
        }
        setDayError({ key, err });
        setDayLoading(false);
      });
    return () => ctrl.abort();
  }, [token, day, repo, range, dayAllowed, dayRetryNonce, reloadNonce, onNavigate]);

  // Fetch expanded repository details when `openRepo` changes
  useEffect(() => {
    if (!openRepo) {
      setRepoLoaded(null);
      setRepoError(null);
      setRepoLoading(false);
      return;
    }
    const gen = genRef.current;
    const seq = ++repoSeqRef.current;
    const key = `${openRepo}|${range}`;
    const ctrl = new AbortController();
    setRepoLoading(true);
    setRepoError(null);
    insightsApi
      .activityRepo(token, { repo: openRepo, range }, ctrl.signal)
      .then((res) => {
        if (ctrl.signal.aborted || !insightsStore.isCurrent(gen) || repoSeqRef.current !== seq) return;
        setRepoLoaded({ key, data: res });
        setRepoLoading(false);
      })
      .catch((err) => {
        if (ctrl.signal.aborted || repoSeqRef.current !== seq) return;
        if (insightsStore.handleError(err, gen)) return;
        setRepoError({ key, err });
        setRepoLoading(false);
      });
    return () => ctrl.abort();
  }, [token, openRepo, range, repoRetryNonce, reloadNonce]);

  const dayData = dayLoaded && dayLoaded.key === dayKey ? dayLoaded.data : null;
  const dayErrActive = dayError && dayError.key === dayKey ? dayError.err : null;
  const repoData = repoLoaded && repoLoaded.key === repoKey ? repoLoaded.data : null;
  const repoErrActive = repoError && repoError.key === repoKey ? repoError.err : null;

  const updateRoute = (
    patch: Partial<{ range: ActivityRange; repo: string; day: Day | null; focus: "events" | null }>,
  ) => {
    const nextDay = patch.day !== undefined ? patch.day : day;
    onNavigate(
      serializeInsightsRoute({
        view: "activity",
        range: patch.range ?? range,
        repo: patch.repo !== undefined ? patch.repo : repo,
        day: nextDay,
        focus: patch.focus !== undefined ? patch.focus : null,
      }),
    );
    // A new history entry starts empty; the expanded repository stays open while only the view around it changes.
    if (openRepo && (patch.repo ?? repo) === repo) writeCurrentViewMemory({ openRepo });
  };

  const toggleOpenRepo = (repoId: string) => {
    const next = openRepo === repoId ? "" : repoId;
    setOpenRepo(next);
    writeCurrentViewMemory({ openRepo: next || undefined });
  };

  const jumpToDay = (targetDay: Day) => {
    setActivePr(null);
    setActiveRun(null);
    updateRoute({ day: targetDay, focus: "events" });
  };

  if (!data && loading) {
    return (
      <div className="ins-page" aria-busy="true">
        <div className="ins-heading">
          <div>
            <h1>Activity</h1>
            <p>Loading GitHub activity…</p>
          </div>
        </div>
        <div className="ins-stack">
          <SkeletonBlock height={110} />
          <SkeletonBlock height={240} />
          <SkeletonBlock height={260} />
        </div>
      </div>
    );
  }

  if (!data && error) {
    return (
      <div className="ins-page">
        <div className="ins-heading">
          <div>
            <h1>Activity</h1>
            <p>GitHub activity unavailable</p>
          </div>
        </div>
        <BlockErrorCard
          title="Activity unavailable"
          message="Could not load GitHub activity."
          onRetry={() => setReloadNonce((n) => n + 1)}
        />
      </div>
    );
  }

  if (!data) return null;

  const offset = data.today.utc_offset_minutes;
  const ghSource = data.sources.find((s) => s.id === "github");

  if (data.state === "not_configured") {
    return (
      <div className="ins-page">
        <div className="ins-heading">
          <div>
            <h1>Activity</h1>
            <p>GitHub · Source not configured</p>
          </div>
          <SourcesButton asOf={data.as_of} offsetMinutes={offset} />
        </div>
        <section className="ins-panel">
          <EmptyState
            title="GitHub is not configured"
            description="Configure a read-only GitHub token in the collector to collect commits, pull requests, reviews and workflow runs."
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

  const ghBanner =
    ghSource && (ghSource.status === "error" || ghSource.status === "stale" || ghSource.flags.includes("awaiting") || ghSource.flags.includes("incomplete"))
      ? formatSourceStatus(ghSource, offset)
      : null;

  const rangeDays = data.range?.days ?? 30;
  const rangeSpan = data.range ? formatDayRange(data.range.from, data.range.to) : "";
  const ghThrough = ghSource?.data_as_of
    ? `GitHub through ${formatTimeInOffset(ghSource.data_as_of, 0)} UTC`
    : ghSource?.flags.includes("awaiting")
      ? "Waiting for the first run"
      : "GitHub · UTC";

  // Sort repositories
  const sortedRepos: ActivityRepositoryRow[] = [...(data.repositories ?? [])].sort((a, b) => {
    const [key, dir] = sort;
    if (key === "name") return dir * a.name.localeCompare(b.name);
    if (key === "last_commit") {
      const av = a.last_commit ?? "";
      const bv = b.last_commit ?? "";
      return dir * av.localeCompare(bv);
    }
    const av = a[key] ?? -1;
    const bv = b[key] ?? -1;
    return dir * (av - bv);
  });

  const handleSort = (key: SortKey) => {
    setSort(([cur, dir]) => (cur === key ? [key, (dir === 1 ? -1 : 1) as 1 | -1] : [key, key === "name" ? 1 : -1]));
  };

  const renderPrRow = (p: PullRequest) => {
    const statusTag =
      p.state === "merged" && p.merged_on
        ? `Merged ${formatDayShort(p.merged_on)}`
        : p.state === "closed" && p.closed_on
          ? `Closed ${formatDayShort(p.closed_on)}`
          : "Open";
    return (
      <div key={p.id} className="ins-row">
        <div className="ins-grow">
          <button type="button" className="ins-link" onClick={() => setActivePr(p)}>
            #{p.number} · {p.title}
          </button>
          <small>
            {p.repo_name} · Opened {formatDayShort(p.opened_on)}
            {p.reviewed ? " · Reviewed" : ""}
          </small>
        </div>
        <span className="ins-tag">{statusTag}</span>
      </div>
    );
  };

  const renderRunRow = (r: Run) => (
    <div key={r.id} className="ins-row">
      <div className="ins-grow">
        <button type="button" className="ins-link" onClick={() => setActiveRun(r)}>
          {r.repo_name} / {r.workflow} #{r.run_number}
        </button>
        <small>
          {formatDayShort(new Date(r.finished_at).toISOString().slice(0, 10))} · {formatTimeInOffset(r.finished_at, 0)}{" "}
          UTC · {formatDuration(r.duration_s)}
        </small>
      </div>
      {runStatusPill(r)}
    </div>
  );

  const dailySeries: BarSeries[] = (data.daily?.series ?? []).map((s) => ({
    id: s.repo,
    name: s.name,
    color: seriesColor(s.slot),
    values: s.commits,
  }));

  const ciRunSeries: BarSeries[] = data.ci
    ? [
        { id: "passed", name: "✓ Passed", color: "var(--ok)", values: data.ci.passed_daily },
        { id: "failed", name: "× Failed", color: "var(--crit)", hatch: true, values: data.ci.failed_daily },
      ]
    : [];

  const prValidUrl = activePr
    ? validateEventUrl(activePr.url, "pull_request", activePr.repo, activePr.number)
    : null;
  const runValidUrl = activeRun
    ? validateEventUrl(activeRun.url, "ci_run", activeRun.repo, activeRun.id)
    : null;

  const renderDayEvents = () =>
    day ? (
      <section
        id="ins-events"
        ref={eventsRef}
        className="ins-box ins-space"
        tabIndex={-1}
        aria-label={`Events for ${formatDayFull(day)}`}
      >
        <div className="ins-between">
          <h3>
            {formatDayFull(day)}
            {repo ? ` · ${data.repos.find((r) => r.id === repo)?.name ?? repo}` : ""}
          </h3>
        </div>

        {dayLoading && !dayData ? (
          <p className="quiet small ins-space-sm">Loading day events…</p>
        ) : null}
        {dayErrActive ? (
          <div className="ins-between ins-space-sm" role="alert">
            <p className="ins-err">
              {dayData
                ? `Could not refresh these events · showing ${formatTimeInOffset(dayData.as_of, offset)} ${formatOffsetLabel(offset)}`
                : `Could not load events for ${formatDayFull(day)}.`}
            </p>
            <button
              type="button"
              className="ins-link"
              onClick={() => setDayRetryNonce((n) => n + 1)}
            >
              Retry
            </button>
          </div>
        ) : null}
        {dayData ? (
          dayData.state === "missing" || dayData.state === "pending" ? (
            <p className="ins-space-sm">Unknown · No data was collected for this day.</p>
          ) : (
            <div className="ins-space-sm">
              <p>
                {dayData.state === "incomplete" && dayData.commits !== null
                  ? `At least ${dayData.commits} ${dayData.commits === 1 ? "commit" : "commits"} (incomplete)`
                  : `${formatInteger(dayData.commits)} ${dayData.commits === 1 ? "commit" : "commits"}`}{" "}
                · {formatInteger(dayData.reviews)} {dayData.reviews === 1 ? "review" : "reviews"} given ·{" "}
                {formatInteger(dayData.ci_passed)} CI passed · {formatInteger(dayData.ci_failed)} failed
              </p>
              {dayData.by_repo.length > 0 ? (
                <div className="ins-legend ins-space-sm">
                  {dayData.by_repo.map((r) => (
                    <span key={r.repo} className="ins-inline">
                      <Swatch color={seriesColor(r.slot)} />
                      <span>
                        {r.name} · {r.commits}
                      </span>
                    </span>
                  ))}
                </div>
              ) : null}
              {!dayData.lists_complete ? (
                <p className="ins-space-sm">
                  <StatusPill tone="warn">Event lists may be incomplete for this day</StatusPill>
                </p>
              ) : null}
              {dayData.pull_requests.length > 0 || dayData.runs.length > 0 ? (
                <div className="ins-pair ins-space-sm">
                  <div>
                    <h4>Pull requests</h4>
                    {dayData.pull_requests.length > 0 ? (
                      dayData.pull_requests.map(renderPrRow)
                    ) : (
                      <p className="quiet small">
                        {dayData.lists_complete ? "No PR events" : "Event list incomplete"}
                      </p>
                    )}
                  </div>
                  <div>
                    <h4>Workflow runs · UTC</h4>
                    {dayData.runs.length > 0 ? (
                      dayData.runs.map(renderRunRow)
                    ) : (
                      <p className="quiet small">
                        {dayData.lists_complete ? "No runs" : "Event list incomplete"}
                      </p>
                    )}
                  </div>
                </div>
              ) : dayData.lists_complete ? (
                <p className="quiet small ins-space-sm">No pull request events or CI runs.</p>
              ) : null}
            </div>
          )
        ) : null}
      </section>
    ) : null;

  return (
    <div className="ins-page" aria-busy={loading}>
      <div className="ins-heading">
        <div>
          <h1>Activity</h1>
          <p>
            <Fragments items={[rangeSpan, ghThrough]} />
          </p>
        </div>
        <div className="ins-tools">
          <select
            id="ins-repo-select"
            aria-label="Repository"
            value={repo}
            onChange={(e) => {
              setOpenRepo("");
              setMoreRuns(false);
              updateRoute({ repo: e.target.value, day: null });
            }}
          >
            <option value="">All repos</option>
            {data.repos.map((r) => (
              <option key={r.id} value={r.id}>
                {r.name}
              </option>
            ))}
          </select>
          <SegmentedControl
            label="Time range"
            value={range}
            options={ACTIVITY_RANGE_OPTIONS}
            onChange={(next) => {
              setMoreRuns(false);
              updateRoute({ range: next, day: null });
            }}
          />
        </div>
      </div>

      <div className="ins-stack">
        {isStaleFilter && loading ? (
          <div className="ins-box ins-between" role="status">
            <StatusPill tone="info">
              Loading {range}{repo ? ` · ${data.repos.find((r) => r.id === repo)?.name ?? repo}` : ""}… Showing{" "}
              {displayRange}
              {displayRepo ? ` · ${data.repos.find((r) => r.id === displayRepo)?.name ?? displayRepo}` : ""}
            </StatusPill>
          </div>
        ) : error && dataAsOf ? (
          <div className="ins-box ins-warn ins-between" role="alert">
            <StatusPill tone="warn">
              {isStaleFilter
                ? `Could not load ${range}${repo ? ` · ${repo}` : ""} · showing ${displayRange}${displayRepo ? ` · ${displayRepo}` : ""} from ${formatTimeInOffset(dataAsOf, offset)} ${formatOffsetLabel(offset)}`
                : `Refresh failed · showing data from ${formatTimeInOffset(dataAsOf, offset)} ${formatOffsetLabel(offset)}`}
            </StatusPill>
            <div className="ins-actions">
              {isStaleFilter ? (
                <button
                  type="button"
                  className="ins-link"
                  onClick={() => updateRoute({ range: displayRange, repo: displayRepo })}
                >
                  Keep {displayRange}
                </button>
              ) : null}
              <button type="button" className="ins-link" onClick={() => setReloadNonce((n) => n + 1)}>
                Retry
              </button>
            </div>
          </div>
        ) : null}

        {ghBanner ? (
          <div className={`ins-box ins-${ghBanner.tone === "crit" ? "crit" : "warn"} ins-between`}>
            <StatusPill tone={ghBanner.tone}>
              GitHub: {ghBanner.text}
              {ghSource?.status === "error" && ghSource.error?.message ? ` · ${ghSource.error.message}` : ""}
            </StatusPill>
            <button
              type="button"
              className="ins-link"
              onClick={() => insightsStore.setSourcesDialogOpen(true)}
            >
              Source status
            </button>
          </div>
        ) : null}

        {/* Summary strip */}
        {data.errors.summary ? (
          <BlockErrorCard title="Summary" onRetry={() => setReloadNonce((n) => n + 1)} />
        ) : data.summary ? (
          <section className="ins-panel ins-stats" aria-label="Activity summary">
            <div>
              <span className="ins-label">Commits</span>
              <ValueText>{formatInteger(data.summary.commits.value)}</ValueText>
              <small>{formatStatDelta(data.summary.commits, rangeDays)}</small>
            </div>
            <div>
              <span className="ins-label">PRs merged</span>
              <ValueText>{formatInteger(data.summary.prs_merged.value)}</ValueText>
              <small>{formatStatDelta(data.summary.prs_merged, rangeDays)}</small>
            </div>
            <div>
              <span className="ins-label">Reviews given</span>
              <ValueText>{formatInteger(data.summary.reviews.value)}</ValueText>
              <small>{formatStatDelta(data.summary.reviews, rangeDays)}</small>
            </div>
            <div>
              <span className="ins-label">CI pass rate</span>
              <ValueText>{formatPercent(data.summary.ci_pass_rate.value)}</ValueText>
              <small>{formatStatDelta(data.summary.ci_pass_rate, rangeDays, " pp")}</small>
            </div>
            <div>
              <span className="ins-label">Current streak</span>
              <ValueText>
                {data.summary.streak.current === null
                  ? "—"
                  : `${data.summary.streak.current} ${data.summary.streak.current === 1 ? "day" : "days"}`}
              </ValueText>
              <small>
                {data.summary.streak.current !== null && data.summary.streak.current_unconfirmed ? "Unconfirmed · " : ""}
                {data.summary.streak.longest === null
                  ? "Longest unknown"
                  : `Longest ${data.summary.streak.longest} ${data.summary.streak.longest === 1 ? "day" : "days"}${data.summary.streak.longest_or_more ? " or more" : ""}`}
              </small>
            </div>
          </section>
        ) : null}

        {/* Heatmap + Day events */}
        {data.errors.heatmap ? (
          <>
            <BlockErrorCard title="Contributions" onRetry={() => setReloadNonce((n) => n + 1)} />
            {renderDayEvents()}
          </>
        ) : data.heatmap ? (
          <section className="ins-panel">
            <Heatmap
              from={data.heatmap.from}
              to={data.heatmap.to}
              total={data.heatmap.total}
              uncoveredDays={data.heatmap.uncovered_days}
              commits={data.heatmap.commits}
              states={data.heatmap.states}
              selectedDay={day}
              onSelectDay={(d) => updateRoute({ day: d, focus: "events" })}
              onClearDay={() => updateRoute({ day: null, focus: null })}
            />

            {renderDayEvents()}
          </section>
        ) : null}

        {/* Daily commits by repository */}
        {data.errors.daily ? (
          <BlockErrorCard title="Daily commits by repository" onRetry={() => setReloadNonce((n) => n + 1)} />
        ) : data.daily ? (
          <section className="ins-panel">
            <div className="ins-head">
              <div>
                <h2>Daily commits by repository</h2>
                <p>
                  <Fragments
                    items={[
                      data.summary?.commits.value !== null && data.summary?.commits.value !== undefined
                        ? `${formatInteger(data.summary.commits.value)} commits`
                        : "Known daily commits",
                      rangeSpan,
                      "Select a bar for events",
                    ]}
                  />
                </p>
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
              name="Daily commits"
              basis="UTC day"
              days={data.daily.days}
              dayStates={data.daily.states}
              series={dailySeries}
              integer
              selectedDay={day}
              onSelectDay={(d) => updateRoute({ day: d, focus: "events" })}
              formatValue={(v, _s, k) => {
                const st = data.daily?.states[k];
                if (v === null) return "Unknown";
                if (st === "incomplete") return `≥ ${formatInteger(v)}`;
                return formatInteger(v);
              }}
              formatAxis={(v) => formatInteger(v)}
              formatTotal={(sum, k) => {
                if (sum === null) return "Unknown";
                const st = data.daily?.states[k];
                return st === "incomplete" ? `≥ ${formatInteger(sum)}` : formatInteger(sum);
              }}
              dayNote={(k) => {
                const st = data.daily?.states[k];
                return st && st !== "complete" ? dayStateMark(st).label : "";
              }}
              note={
                <span className="ins-inline">
                  <Swatch stripe />
                  <span>Open or incomplete day · Default-branch commits · Feature branches count after merge</span>
                </span>
              }
            />
          </section>
        ) : null}

        {/* Repositories table */}
        {data.errors.repositories ? (
          <BlockErrorCard title="Repositories" onRetry={() => setReloadNonce((n) => n + 1)} />
        ) : data.repositories ? (
          <section className="ins-panel">
            <div className="ins-head">
              <div>
                <h2>Repositories</h2>
                <p>
                  {rangeSpan} · Select a repository to view its PRs and failed runs
                </p>
              </div>
            </div>
            {sortedRepos.length === 0 ? (
              <EmptyState title="No repositories" description="No repositories are configured for this selection." />
            ) : (
              <div className="ins-table-scroll">
                <table className="ins-table ins-repos" aria-label="Repositories">
                  <thead>
                    <tr>
                      {(
                        [
                          ["name", "Repo", ""],
                          ["commits", "Commits", ""],
                          ["additions", "Added", "ins-aux"],
                          ["deletions", "Removed", "ins-aux"],
                          ["prs_merged", "Merged", ""],
                          ["reviews", "Reviews", "ins-late"],
                          ["ci_pass_rate", "CI pass", ""],
                          ["median_run_s", "Median run", "ins-aux"],
                          ["last_commit", "Last commit", "ins-late"],
                        ] as const
                      ).map(([k, lbl, cls]) => (
                        <th
                          key={k}
                          scope="col"
                          className={cls || undefined}
                          aria-sort={sort[0] === k ? (sort[1] === 1 ? "ascending" : "descending") : "none"}
                        >
                          <button type="button" className="ins-sort" onClick={() => handleSort(k)}>
                            {lbl}
                            {sort[0] === k ? (sort[1] === 1 ? " ↑" : " ↓") : ""}
                          </button>
                        </th>
                      ))}
                    </tr>
                  </thead>
                  <tbody>
                    {sortedRepos.map((r) => {
                      const isOpen = openRepo === r.repo;
                      return (
                        <>
                          <tr key={r.repo}>
                            <td>
                              <button
                                type="button"
                                className="ins-expand"
                                aria-expanded={isOpen}
                                onClick={() => toggleOpenRepo(r.repo)}
                              >
                                <Icon name="next" size={14} className="ins-turn" />
                                <Swatch color={seriesColor(r.slot)} />
                                <span>{r.name}</span>
                              </button>
                            </td>
                            <td className="num">{formatInteger(r.commits)}</td>
                            <td className="num ins-aux">
                              {r.additions !== null ? `+${formatInteger(r.additions)}` : "—"}
                            </td>
                            <td className="num ins-aux">
                              {r.deletions !== null ? `−${formatInteger(r.deletions)}` : "—"}
                            </td>
                            <td className="num">{formatInteger(r.prs_merged)}</td>
                            <td className="num ins-late">{formatInteger(r.reviews)}</td>
                            <td className="num">{formatPercent(r.ci_pass_rate)}</td>
                            <td className="num ins-aux">{formatDuration(r.median_run_s)}</td>
                            <td className="ins-late">
                              {r.last_commit
                                ? r.last_commit === data.today.utc
                                  ? "today"
                                  : formatDayShort(r.last_commit)
                                : "—"}
                            </td>
                          </tr>
                          {isOpen ? (
                            <tr key={`${r.repo}-detail`} className="ins-detail">
                              <td colSpan={9}>
                                <p className="quiet small">
                                  {r.additions !== null ? `+${formatInteger(r.additions)}` : "—"} added ·{" "}
                                  {r.deletions !== null ? `−${formatInteger(r.deletions)}` : "—"} removed ·{" "}
                                  {formatInteger(r.reviews)} reviews · Median run {formatDuration(r.median_run_s)} ·
                                  Last commit {r.last_commit ? formatDayShort(r.last_commit) : "—"}
                                </p>
                                {repoLoading && !repoData ? (
                                  <p className="quiet small ins-space-sm">Loading repository events…</p>
                                ) : null}
                                {repoErrActive ? (
                                  <div className="ins-between ins-space-sm" role="alert">
                                    <p className="ins-err">
                                      {repoData
                                        ? `Could not refresh these events · showing ${formatTimeInOffset(repoData.as_of, offset)} ${formatOffsetLabel(offset)}`
                                        : "Could not load repository events."}
                                    </p>
                                    <button
                                      type="button"
                                      className="ins-link"
                                      onClick={() => setRepoRetryNonce((n) => n + 1)}
                                    >
                                      Retry
                                    </button>
                                  </div>
                                ) : null}
                                {repoData && repoData.repo === r.repo ? (
                                  <div className="ins-space-sm">
                                    {!repoData.lists_complete ? (
                                      <p className="ins-space-bottom">
                                        <StatusPill tone="warn">Event lists may be incomplete for this window</StatusPill>
                                      </p>
                                    ) : null}
                                    <div className="ins-pair">
                                      <div>
                                        <h4>
                                          Pull requests ·{" "}
                                          {repoData.lists_complete
                                            ? repoData.pull_requests.length
                                            : repoData.pull_requests.length > 0
                                              ? `at least ${repoData.pull_requests.length} (incomplete)`
                                              : "incomplete"}
                                        </h4>
                                        {repoData.pull_requests.length > 0 ? (
                                          repoData.pull_requests.map(renderPrRow)
                                        ) : (
                                          <p className="quiet small">
                                            {repoData.lists_complete
                                              ? "No PR events."
                                              : "Event list incomplete for this window."}
                                          </p>
                                        )}
                                      </div>
                                      <div>
                                        <h4>
                                          Failed runs ·{" "}
                                          {repoData.lists_complete
                                            ? repoData.failed_runs.length
                                            : repoData.failed_runs.length > 0
                                              ? `at least ${repoData.failed_runs.length} (incomplete)`
                                              : "incomplete"}
                                        </h4>
                                        {repoData.failed_runs.length > 0 ? (
                                          repoData.failed_runs.map(renderRunRow)
                                        ) : (
                                          <p className="quiet small">
                                            {repoData.lists_complete
                                              ? "No failed runs."
                                              : "Event list incomplete for this window."}
                                          </p>
                                        )}
                                      </div>
                                    </div>
                                  </div>
                                ) : null}
                              </td>
                            </tr>
                          ) : null}
                        </>
                      );
                    })}
                  </tbody>
                </table>
              </div>
            )}
          </section>
        ) : null}

        {/* PR funnel + Reviews by repo */}
        <div className="ins-pair">
          {data.errors.pull_requests ? (
            <BlockErrorCard title="Pull requests" onRetry={() => setReloadNonce((n) => n + 1)} />
          ) : data.pull_requests ? (
            <section className="ins-panel">
              <div className="ins-head">
                <div>
                  <h2>Pull requests</h2>
                  <p>Outcomes for PRs opened in these {rangeDays} days</p>
                </div>
              </div>
              {data.pull_requests.state === "incomplete" ? (
                <EmptyState
                  title="Pull request counts incomplete"
                  description="Coverage gaps in this window prevent exact PR cohort totals."
                />
              ) : data.pull_requests.opened === 0 ? (
                <EmptyState
                  title="No PRs opened"
                  description={
                    data.pull_requests.merged_in_range
                      ? `${data.pull_requests.merged_in_range} earlier PRs merged in this window.`
                      : "No new pull requests opened in this window."
                  }
                  action={
                    range !== "90d" ? (
                      <button type="button" className="ins-btn" onClick={() => updateRoute({ range: "90d" })}>
                        Show 90 days
                      </button>
                    ) : undefined
                  }
                />
              ) : (
                <>
                  <div className="ins-grid">
                    {(
                      [
                        ["Opened", data.pull_requests.opened],
                        ["Reviewed", data.pull_requests.reviewed],
                        ["Merged", data.pull_requests.merged],
                      ] as const
                    ).map(([lbl, val]) => (
                      <div key={lbl} className="ins-rel">
                        <span>{lbl}</span>
                        <TrackBar value={val} max={Math.max(data.pull_requests!.opened ?? 1, 1)} />
                        <b className="num ins-right">{formatInteger(val)}</b>
                      </div>
                    ))}
                  </div>
                  <p className="ins-space-sm">
                    {formatInteger(data.pull_requests.merged_without_review)} merged without review ·{" "}
                    {formatInteger(data.pull_requests.closed_unmerged)} closed unmerged ·{" "}
                    {formatInteger(data.pull_requests.still_open)} still open
                  </p>
                  <p className="ins-space-sm">
                    {formatInteger(data.pull_requests.merged_opened_earlier)} of{" "}
                    {formatInteger(data.pull_requests.merged_in_range)} PRs merged in this window were opened earlier.
                  </p>
                </>
              )}
            </section>
          ) : null}

          {data.errors.reviews_by_repo ? (
            <BlockErrorCard title="Reviews given" onRetry={() => setReloadNonce((n) => n + 1)} />
          ) : data.reviews_by_repo ? (
            <section className="ins-panel">
              <div className="ins-head">
                <div>
                  <h2>Reviews given</h2>
                  <p>
                    {data.summary?.reviews.value !== null && data.summary?.reviews.value !== undefined
                      ? `${formatInteger(data.summary.reviews.value)} reviews across selected repositories`
                      : "Review counts unavailable due to coverage gaps"}
                  </p>
                </div>
              </div>
              <div className="ins-grid">
                {(() => {
                  const maxRev = Math.max(1, ...data.reviews_by_repo.flatMap((x) => (x.reviews === null ? [] : [x.reviews])));
                  return data.reviews_by_repo.map((r) => (
                    <div key={r.repo} className="ins-rel">
                      <span className="ins-inline">
                        <Swatch color={seriesColor(r.slot)} />
                        <span>{r.name}</span>
                      </span>
                      <TrackBar value={r.reviews} max={maxRev} color={seriesColor(r.slot)} />
                      <span className="num ins-right">{formatInteger(r.reviews)}</span>
                    </div>
                  ));
                })()}
              </div>
            </section>
          ) : null}
        </div>

        {/* CI pass rate + CI runs */}
        {data.errors.ci ? (
          <BlockErrorCard title="CI health" onRetry={() => setReloadNonce((n) => n + 1)} />
        ) : data.ci ? (
          <div className="ins-pair">
            <section className="ins-panel">
              <div className="ins-head">
                <div>
                  <h2>CI pass rate</h2>
                  <p>
                    {data.ci.state === "ok"
                      ? `${formatPercent(data.ci.pass_rate)} · ${formatInteger(data.ci.passed)} passed out of ${
                          data.ci.passed !== null && data.ci.failed !== null
                            ? formatInteger(data.ci.passed + data.ci.failed)
                            : "—"
                        } · UTC`
                      : data.ci.state === "no_runs"
                        ? "No completed runs in this period · UTC"
                        : data.ci.state === "partial_coverage"
                          ? "Partial coverage · range rate unavailable · UTC"
                          : "No coverage in this period · UTC"}
                  </p>
                </div>
              </div>
              <DayLine
                name="CI pass rate"
                basis="UTC day"
                labels={data.ci.days.map((d) => formatDayFull(d))}
                axisLabels={data.ci.days.map((d) => formatDayShort(d))}
                series={[{ id: "pass_rate", name: "Passed", color: "var(--s1)", values: data.ci.pass_rate_daily }]}
                fixedGrid={[0, 25, 50, 75, 100]}
                height={170}
                hatchIndices={
                  new Set(
                    data.ci.days
                      .map((_, k) =>
                        data.ci!.passed_daily[k] === null || data.ci!.failed_daily[k] === null ? k : -1,
                      )
                      .filter((k) => k >= 0),
                  )
                }
                formatValue={(v, _s, k) => {
                  if (v !== null) return `${v}%`;
                  const p = data.ci?.passed_daily[k];
                  const f = data.ci?.failed_daily[k];
                  return p === 0 && f === 0 ? "No runs" : "No coverage";
                }}
                formatAxis={(v) => `${v}%`}
                note="Gaps indicate days with no completed runs or no coverage"
                emptyTitle={data.ci.state === "no_runs" ? "No completed runs" : "No coverage"}
                emptyDescription={
                  data.ci.state === "no_runs"
                    ? "Every day in this range was covered with zero completed workflow runs."
                    : "No CI coverage is available for these days."
                }
              />
            </section>

            <section className="ins-panel">
              <div className="ins-head">
                <div>
                  <h2>CI runs</h2>
                  <p>
                    {data.ci.state === "no_runs"
                      ? "0 completed runs · UTC"
                      : data.ci.state === "no_coverage"
                        ? "No coverage · UTC"
                        : "Completed runs per UTC day"}
                  </p>
                </div>
                <div className="ins-legend">
                  <span className="ins-inline">
                    <Swatch color="var(--ok)" />
                    <span>Passed</span>
                  </span>
                  <span className="ins-inline">
                    <Swatch color="var(--crit)" />
                    <span>Failed</span>
                  </span>
                </div>
              </div>
              <DayBars
                name="CI runs"
                basis="UTC day"
                days={data.ci.days}
                series={ciRunSeries}
                integer
                height={170}
                formatValue={(v) => (v === null ? "No coverage" : formatInteger(v))}
                formatAxis={(v) => formatInteger(v)}
                formatTotal={(sum) => (sum === null ? "No coverage" : formatInteger(sum))}
                note="Cancelled and skipped runs excluded from both charts"
                emptyTitle={data.ci.state === "no_runs" ? "No completed runs" : "No coverage"}
                emptyDescription={
                  data.ci.state === "no_runs"
                    ? "No workflow runs completed in this period."
                    : "No CI coverage is available for these days."
                }
              />
            </section>
          </div>
        ) : null}

        {/* Latest runs (Interop #6: handle [] and null identically, deciding empty copy strictly from data.ci.state) */}
        {data.errors.latest_runs ? (
          <BlockErrorCard title="Latest runs" onRetry={() => setReloadNonce((n) => n + 1)} />
        ) : (
          (() => {
            const latestRuns = data.latest_runs ?? [];
            return (
              <section className="ins-panel">
                <div className="ins-head">
                  <div>
                    <h2>Latest runs</h2>
                    <p>Finished in UTC · {ghThrough}</p>
                  </div>
                  <button
                    type="button"
                    className="ins-link"
                    onClick={() => insightsStore.setSourcesDialogOpen(true)}
                  >
                    Source status
                  </button>
                </div>
                {latestRuns.length === 0 ? (
                  <p className="quiet small">
                    {data.errors.ci || !data.ci
                      ? "CI coverage could not be loaded, so runs in this period are unknown."
                      : data.ci.state === "no_coverage"
                        ? "No CI coverage in this period."
                        : data.ci.state === "partial_coverage"
                          ? "No runs recorded across covered days (CI coverage is partial)."
                          : "No runs in this period."}
                  </p>
                ) : (
                  <>
                    <table className="ins-table ins-fold ins-recent" aria-label="Latest runs">
                      <thead>
                        <tr>
                          <th scope="col">Workflow</th>
                          <th scope="col">Result</th>
                          <th scope="col">Duration</th>
                          <th scope="col">Finished (UTC)</th>
                        </tr>
                      </thead>
                      <tbody>
                        {latestRuns.slice(0, moreRuns ? 8 : 4).map((r) => (
                          <tr key={r.id}>
                            <td>
                              <button type="button" className="ins-link" onClick={() => setActiveRun(r)}>
                                {r.repo_name} / {r.workflow}
                              </button>
                              <small>#{r.run_number}</small>
                            </td>
                            <td>{runStatusPill(r)}</td>
                            <td className="num">{formatDuration(r.duration_s)}</td>
                            <td>
                              {formatDayShort(new Date(r.finished_at).toISOString().slice(0, 10))} ·{" "}
                              {formatTimeInOffset(r.finished_at, 0)}
                            </td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                    {latestRuns.length > 4 ? (
                      <button
                        type="button"
                        className="ins-btn ins-space-sm"
                        aria-expanded={moreRuns}
                        onClick={() => setMoreRuns((v) => !v)}
                      >
                        {moreRuns ? "Show fewer runs" : `Show all ${latestRuns.length} runs`}
                      </button>
                    ) : null}
                  </>
                )}
              </section>
            );
          })()
        )}
      </div>

      {/* PR detail dialog */}
      <Dialog open={Boolean(activePr)} title={activePr ? `Pull request #${activePr.number}` : ""} onClose={() => setActivePr(null)}>
        {activePr ? (
          <>
            <h3>{activePr.title}</h3>
            <p className="quiet small">
              {activePr.repo_name} · {activePr.reviewed ? "Reviewed" : "No review recorded"}
            </p>
            <div className="ins-rows ins-space-sm">
              <div className="ins-row">
                <span>Opened</span>
                <button type="button" className="ins-link" onClick={() => jumpToDay(activePr.opened_on)}>
                  {formatDayFull(activePr.opened_on)}
                </button>
              </div>
              {activePr.merged_on ? (
                <div className="ins-row">
                  <span>Merged</span>
                  <button type="button" className="ins-link" onClick={() => jumpToDay(activePr.merged_on!)}>
                    {formatDayFull(activePr.merged_on)}
                  </button>
                </div>
              ) : activePr.closed_on ? (
                <div className="ins-row">
                  <span>Closed</span>
                  <button type="button" className="ins-link" onClick={() => jumpToDay(activePr.closed_on!)}>
                    {formatDayFull(activePr.closed_on)}
                  </button>
                </div>
              ) : (
                <div className="ins-row">
                  <span>Status</span>
                  <span className="ins-tag">Still open</span>
                </div>
              )}
              {prValidUrl ? (
                <div className="ins-row">
                  <span>GitHub</span>
                  <a className="ins-link" href={prValidUrl} target="_blank" rel="noreferrer">
                    Open on GitHub <Icon name="up" size={14} />
                  </a>
                </div>
              ) : null}
            </div>
            <p className="ins-topline quiet small">Select a date to see that day’s activity.</p>
          </>
        ) : null}
      </Dialog>

      {/* Run detail dialog */}
      <Dialog open={Boolean(activeRun)} title={activeRun ? `Workflow run #${activeRun.run_number}` : ""} onClose={() => setActiveRun(null)}>
        {activeRun ? (
          <>
            <h3>
              {activeRun.repo_name} / {activeRun.workflow}
            </h3>
            <div className="ins-rows ins-space-sm">
              <div className="ins-row">
                <span>Result</span>
                {runStatusPill(activeRun)}
              </div>
              <div className="ins-row">
                <span>Duration</span>
                <span className="num">{formatDuration(activeRun.duration_s)}</span>
              </div>
              <div className="ins-row">
                <span>Finished</span>
                <span>
                  {formatDayShort(new Date(activeRun.finished_at).toISOString().slice(0, 10))} ·{" "}
                  {formatTimeInOffset(activeRun.finished_at, 0)} UTC
                </span>
              </div>
              {runValidUrl ? (
                <div className="ins-row">
                  <span>GitHub</span>
                  <a className="ins-link" href={runValidUrl} target="_blank" rel="noreferrer">
                    Open on GitHub <Icon name="up" size={14} />
                  </a>
                </div>
              ) : null}
            </div>
            <div className="ins-actions ins-space-sm">
              <button
                type="button"
                className="ins-btn"
                onClick={() => jumpToDay(new Date(activeRun.finished_at).toISOString().slice(0, 10))}
              >
                See activity on {formatDayShort(new Date(activeRun.finished_at).toISOString().slice(0, 10))}
              </button>
            </div>
          </>
        ) : null}
      </Dialog>
    </div>
  );
}
