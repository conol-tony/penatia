// Spending · Personal view (CONTRACT.md §2.3 Personal & Ledger writes #7–#15).

import { useCallback, useEffect, useRef, useState } from "react";
import { insightsApi, isApiError } from "./api";
import {
  daysInMonth,
  daysOutside,
  formatDayRange,
  formatDayShort,
  formatMonthName,
  formatMonthShort,
  formatMonthYear,
  formatOffsetLabel,
  formatTimeInOffset,
} from "./dates";
import { AddEditTxDialog } from "./dialogs/AddEditTx";
import { CategoriseDialog } from "./dialogs/Categorise";
import { DuplicateCompareDialog } from "./dialogs/DuplicateCompare";
import { ImportCsvDialog } from "./dialogs/ImportCsv";
import {
  findDuplicatePair,
  findTransaction,
  type LatestPersonal,
  type SaveOutcome,
} from "./dialogs/outcome";
import {
  centsToPlotNumber,
  formatMoney,
  formatPercent,
  looksLikeAmount,
  MASK,
  matchesSearch,
  parseMoneyCents,
  spokenText,
  sumMoneyCents,
} from "./money";
import { readCurrentViewMemory, writeCurrentViewMemory } from "./privacy";
import { serializeInsightsRoute } from "./routes";
import { SpendingHeader } from "./SpendingWork";
import { insightsStore, useInsightsStore } from "./store";
import type { Day, Month, PersonalResponse, Tx } from "./types";
import {
  BlockErrorCard,
  EmptyState,
  Fragments,
  Icon,
  SkeletonBlock,
  StatusPill,
  TrackBar,
  ValueText,
} from "./ui";

function txFlowLabel(tx: Tx): string {
  if (tx.flow === "spend") return tx.category ?? "Uncategorised";
  if (tx.flow === "refund") return `${tx.category ?? "Uncategorised"} · Refund`;
  if (tx.flow === "income") return "Income";
  if (tx.flow === "transfer") return "Transfer · excluded";
  return "Work · excluded";
}

/**
 * A suggestion has one amount and three dates, and each of its three charges is within 10 % of their median (§2.3). The
 * amount the gateway sends is the newest charge's; the other two are not in the response, so the text does not give them
 * one.
 */
function candidateNote(charges: readonly Day[], latestAmount: string): string {
  const days = [...charges].sort().map((d) => formatDayShort(d));
  const latest = days.pop();
  if (!latest) return `Latest charge ${latestAmount}`;
  const earlier = days.length > 0 ? `. Similar charges on ${days.join(" and ")}. Each of the three is within 10% of their median amount.` : "";
  return `Latest charge ${latestAmount} on ${latest}${earlier}`;
}

export function SpendingPersonal({
  token,
  month,
  category,
  all,
  focus,
  onNavigate,
}: {
  token: string;
  month: Month | null;
  category: string;
  all: boolean;
  focus: "review" | null;
  onNavigate: (hash: string, replace?: boolean) => void;
}) {
  const store = useInsightsStore();
  const hide = store.hide;
  const [loaded, setLoaded] = useState<{ key: string; data: PersonalResponse } | null>(null);
  const [loading, setLoading] = useState(true);
  const [failure, setError] = useState<{ key: string; err: unknown } | null>(null);
  const [reloadNonce, setReloadNonce] = useState(0);
  const [importNotice, setImportNotice] = useState<string | null>(null);

  // Search text stays in memory only, behind an opaque history.state key; switching Hide amounts clears it.
  const [search, setSearch] = useState<string>(() => readCurrentViewMemory().search ?? "");

  // Dialog states
  const [addEditState, setAddEditState] = useState<{ open: boolean; txId: string | null }>({
    open: false,
    txId: null,
  });
  const [categoriseTxId, setCategoriseTxId] = useState<string | null>(null);
  const [duplicateTxId, setDuplicateTxId] = useState<string | null>(null);
  const [importOpen, setImportOpen] = useState(false);
  const [subBusy, setSubBusy] = useState(false);
  const [subError, setSubError] = useState("");

  const reviewRef = useRef<HTMLElement | null>(null);
  const txRef = useRef<HTMLElement | null>(null);
  const genRef = useRef(insightsStore.getGeneration());
  genRef.current = insightsStore.getGeneration();
  const reqSeqRef = useRef(0);
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const clearSearch = useCallback(() => {
    setSearch("");
    writeCurrentViewMemory({ search: undefined });
  }, []);

  const lastHideRef = useRef(hide);
  useEffect(() => {
    if (lastHideRef.current === hide) return;
    lastHideRef.current = hide;
    clearSearch();
  }, [hide, clearSearch]);

  // Restore in-memory search text on same-view Back/Forward or generation change.
  useEffect(() => {
    const syncMemory = () => setSearch(readCurrentViewMemory().search ?? "");
    syncMemory();
    window.addEventListener("popstate", syncMemory);
    window.addEventListener("hashchange", syncMemory);
    return () => {
      window.removeEventListener("popstate", syncMemory);
      window.removeEventListener("hashchange", syncMemory);
    };
  }, [store.generation, month, category, all]);

  const fetchPersonal = useCallback(
    async (signal?: AbortSignal): Promise<LatestPersonal | { status: "superseded" }> => {
      const gen = genRef.current;
      const seq = ++reqSeqRef.current;
      const key = month ?? "";
      setLoading(true);
      setError(null);
      try {
        const res = await insightsApi.spendingPersonal(token, { month }, signal);
        if (signal?.aborted || !insightsStore.isCurrent(gen) || reqSeqRef.current !== seq) return { status: "superseded" };
        if (
          !res ||
          typeof res !== "object" ||
          !res.today ||
          !res.summary ||
          !res.coverage ||
          !res.subscriptions ||
          !res.review ||
          !Array.isArray(res.transactions) ||
          !Array.isArray(res.categories)
        ) {
          throw new Error("Invalid personal spending response");
        }
        if (!mountedRef.current) return { status: "superseded" };
        setLoaded({ key, data: res });
        setLoading(false);
        return { status: "ok", data: res };
      } catch (err) {
        if (signal?.aborted || reqSeqRef.current !== seq) return { status: "superseded" };
        if (insightsStore.handleError(err, gen)) return { status: "superseded" };
        setError({ key, err });
        setLoading(false);
        return { status: "failed" };
      }
    },
    [token, month],
  );

  // Category, "Show all" and focus only change what is shown of the month, so they never read it again.
  const loadedRef = useRef(loaded);
  loadedRef.current = loaded;
  const busyRef = useRef(false);
  busyRef.current = loading;
  const lastReadRef = useRef("");
  useEffect(() => {
    const trigger = `${reloadNonce}|${store.writeNonce}`;
    const current = loadedRef.current;
    if (month && current && !busyRef.current && lastReadRef.current === trigger && current.data.month === month) {
      // The current month has just been given its name in the URL: the report on screen is already the right one.
      if (current.key !== month) setLoaded({ key: month, data: current.data });
      return;
    }
    lastReadRef.current = trigger;
    const ctrl = new AbortController();
    void fetchPersonal(ctrl.signal);
    return () => ctrl.abort();
  }, [fetchPersonal, month, reloadNonce, store.writeNonce]);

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

  // Validate the dynamic category filter against known categories and flows; strip an invalid one via replaceState.
  useEffect(() => {
    const res = loaded?.data;
    if (!res || !category || loaded.key !== (month ?? "")) return;
    const known = new Set<string>([
      ...(res.category_options ?? []),
      ...res.categories.map((c) => c.name),
      "Uncategorised",
      "refund",
      "income",
      "transfer",
      "work",
    ]);
    if (known.has(category)) return;
    onNavigate(serializeInsightsRoute({ view: "personal", month: res.month, category: "", all, focus }), true);
  }, [loaded, month, category, all, focus, onNavigate]);

  // Focus and scrolling follow a navigation to the review queue, never a refresh of the page already shown.
  const reviewFocusPendingRef = useRef(false);
  useEffect(() => {
    reviewFocusPendingRef.current = focus === "review";
  }, [focus]);
  useEffect(() => {
    if (!loaded || loaded.key !== (month ?? "") || !reviewFocusPendingRef.current) return;
    reviewFocusPendingRef.current = false;
    requestAnimationFrame(() => {
      reviewRef.current?.focus({ preventScroll: true });
      reviewRef.current?.scrollIntoView({ block: "nearest" });
    });
  }, [loaded, month, focus]);

  const data = loaded?.data ?? null;
  const dataAsOf = loaded?.data.as_of ?? null;
  const isStaleMonth = Boolean(loaded && month && loaded.data.month !== month);
  // A failure belongs to the month that was asked for. After Keep or Back it says nothing about the month on screen.
  const error =
    failure && (failure.key === (month ?? "") || (failure.key === "" && loaded?.data.month === month)) ? failure : null;

  const updateRoute = (
    patch: Partial<{ month: Month | null; category: string; all: boolean; focus: "review" | null }>,
  ) => {
    onNavigate(
      serializeInsightsRoute({
        view: "personal",
        month: patch.month !== undefined ? patch.month : month ?? data?.month ?? null,
        category: patch.category !== undefined ? patch.category : category,
        all: patch.all !== undefined ? patch.all : all,
        focus: patch.focus !== undefined ? patch.focus : null,
      }),
    );
  };

  /** A new history entry starts empty; carry the search over when only the list around it changes. */
  const updateRouteKeepingSearch = (patch: Parameters<typeof updateRoute>[0]) => {
    updateRoute(patch);
    if (search) writeCurrentViewMemory({ search });
  };

  /** Fresh rows for a dialog that hit a conflict. A read overtaken by another one is repeated, not reported lost. */
  const reloadForDialog = async (): Promise<LatestPersonal> => {
    for (let attempt = 0; attempt < 3; attempt++) {
      const result = await fetchPersonal();
      if (result.status !== "superseded") return result;
      if (!mountedRef.current || !insightsStore.isCurrent(genRef.current)) break;
    }
    return { status: "failed" };
  };

  const focusAfterDialogRef = useRef<SaveOutcome["focusId"] | null>(null);
  const handleAfterWrite = async (message: string, outcome: SaveOutcome) => {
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
    const activeMo = data?.month ?? month ?? null;
    if (outcome.targetMonth && activeMo && outcome.targetMonth !== activeMo) {
      // M11: Move to the saved transaction's month so a backdated entry is immediately visible.
      clearSearch();
      updateRoute({ month: outcome.targetMonth, category: "", all: false, focus: null });
      void insightsStore.notifyAfterWrite(token, gen);
      insightsStore.showToast(message);
      return;
    }
    await Promise.all([fetchPersonal(), insightsStore.notifyAfterWrite(token, gen)]);
    if (!stillHere()) return;
    insightsStore.showToast(message);
    if (outcome.focusId) focusAfterDialogRef.current = outcome.focusId;
  };

  // A saved dialog closes right after handleAfterWrite. Nothing outside a modal dialog can take the focus while it is
  // open, so the focus moves once it has closed; the row it was opened from may be gone by then.
  const dialogOpen = addEditState.open || Boolean(categoriseTxId) || Boolean(duplicateTxId) || importOpen;
  useEffect(() => {
    const target = focusAfterDialogRef.current;
    if (dialogOpen || !target) return;
    focusAfterDialogRef.current = null;
    (target === "ins-review" ? reviewRef : txRef).current?.focus({ preventScroll: true });
  }, [dialogOpen]);

  const handleSubscriptionDecision = async (
    merchantKey: string,
    decision: "confirmed" | "dismissed" | "undo",
  ) => {
    if (!data) return;
    const gen = genRef.current;
    const initiatedHash = window.location.hash;
    setSubBusy(true);
    setSubError("");
    try {
      const res = await insightsApi.setSubscriptionDecision(token, merchantKey, data.month, decision);
      if (!insightsStore.isCurrent(gen)) return;
      if (!mountedRef.current || window.location.hash !== initiatedHash) {
        insightsStore.noteLateWrite(gen);
        return;
      }
      // Contract §3: response replaces subscriptions block; also re-read personal/today/sources.
      setLoaded((prev) => (prev ? { ...prev, data: { ...prev.data, subscriptions: res.subscriptions } } : prev));
      await Promise.all([fetchPersonal(), insightsStore.notifyAfterWrite(token, gen)]);
      if (!mountedRef.current || !insightsStore.isCurrent(gen) || window.location.hash !== initiatedHash) return;
      insightsStore.showToast(
        decision === "confirmed"
          ? "Subscription confirmed"
          : decision === "dismissed"
            ? "Suggestion dismissed"
            : "Suggestion restored",
      );
    } catch (err) {
      if (insightsStore.handleError(err, gen)) return;
      if (!mountedRef.current || window.location.hash !== initiatedHash) return;
      setSubError(isApiError(err) ? err.message : "Could not update subscription.");
    } finally {
      if (mountedRef.current && insightsStore.isCurrent(gen)) setSubBusy(false);
    }
  };

  if (!data && loading) {
    return (
      <div className="ins-page" aria-busy="true">
        <SpendingHeader segment="personal" subtitle="Personal ledger · SGD" />
        <div className="ins-stack">
          <SkeletonBlock height={140} />
          <div className="ins-split">
            <SkeletonBlock height={280} />
            <SkeletonBlock height={280} />
          </div>
          <SkeletonBlock height={260} />
        </div>
      </div>
    );
  }

  if (!data && error) {
    return (
      <div className="ins-page">
        <SpendingHeader segment="personal" subtitle="Personal ledger · SGD" />
        <BlockErrorCard
          title="Personal spending unavailable"
          message="Could not load personal spending."
          onRetry={() => setReloadNonce((n) => n + 1)}
        />
      </div>
    );
  }

  if (!data) return null;

  const offset = data.today.utc_offset_minutes;
  const activeMonth = data.month;
  const monthName = formatMonthName(activeMonth);
  const currentMonth = data.today.local.slice(0, 7);
  // The server lists months with rows or a verified period (§2.3); a link can open any other month. Without an option of
  // its own the picker would name another month than the report, and that month could not be chosen.
  const monthOptions = data.months.includes(activeMonth)
    ? data.months
    : [...data.months, activeMonth].sort((a, b) => b.localeCompare(a));
  const isCurrentMonth = activeMonth === currentMonth;

  // Build coverage subtitle line per TASK-20.md §5.5.5 — always disclose separated ranges/gaps & later entries!
  const rowsOnlyAccounts = data.coverage.accounts.filter((a) => a.rows_only);
  const laterCents = parseMoneyCents(data.summary.later);
  const hasLater = laterCents !== null && laterCents !== 0n;
  const coverageLine = (() => {
    const parts: string[] = [];
    // §2.3: `ranges` are the verified days, so every other day is a gap: in a past month to its end, in the current one
    // to today. Days still to come are not missing.
    const { ranges, through } = data.coverage;
    const monthEnd = `${activeMonth}-${String(daysInMonth(activeMonth)).padStart(2, "0")}`;
    const gaps = daysOutside(ranges, `${activeMonth}-01`, monthEnd < data.today.local ? monthEnd : data.today.local);
    const list = (days: typeof ranges) => days.map((r) => formatDayRange(r.from, r.to)).join(", ");
    if (through) {
      parts.push(`Bank data covered through ${formatDayShort(through)}`);
      if (gaps.length > 0) parts.push(`gaps (${list(gaps)})`);
      const last = ranges[ranges.length - 1]?.to;
      if (last && last !== through) parts.push(`last covered day ${formatDayShort(last)}`);
    } else if (ranges.length > 0) {
      parts.push(`Partial bank coverage: ${list(ranges)}`);
      if (gaps.length > 0) parts.push(`gaps (${list(gaps)})`);
    } else if (data.state === "manual_only") {
      parts.push("Manual entries only");
    } else if (data.state === "partial") {
      parts.push("Partial · unverified bank rows");
    } else {
      parts.push("No bank import");
    }
    if (rowsOnlyAccounts.length > 0) {
      parts.push(`Unverified rows on ${rowsOnlyAccounts.map((a) => a.account).join(", ")}`);
    }
    if (data.coverage.last_row && data.coverage.last_row !== data.coverage.through) {
      parts.push(`Latest bank row ${formatDayShort(data.coverage.last_row)}`);
    }
    if (hasLater) {
      parts.push(`${formatMoney(data.summary.later, data.ccy, { hide })} after coverage`);
    }
    parts.push("SGD");
    return parts.join(" · ");
  })();

  // §2.3: a past month is only ever compared whole against whole, whichever of the two is longer. The current month
  // compares days 1–through, cut to the previous month's length.
  const comparedDeltaCents = (() => {
    if (!data.summary.compared) return null;
    const cur = parseMoneyCents(data.summary.compared.current);
    const prev = parseMoneyCents(data.summary.compared.previous);
    return cur !== null && prev !== null ? cur - prev : null;
  })();
  const prevComparedDays = data.summary.compared
    ? Math.min(data.summary.compared.days, daysInMonth(data.summary.compared.previous_month))
    : 0;
  const isWholeMonthCompare = Boolean(
    data.summary.compared &&
      !isCurrentMonth &&
      data.summary.compared.days >= daysInMonth(activeMonth),
  );

  // Lookup active dialog transactions from latest loaded `data`
  const editTx = addEditState.txId ? findTransaction(data, addEditState.txId) : null;
  const categoriseTx = categoriseTxId ? findTransaction(data, categoriseTxId) : null;
  const duplicatePair = duplicateTxId ? findDuplicatePair(data, duplicateTxId) : null;

  // Filtered transactions
  const filteredTxs = data.transactions.filter((t) => {
    if (category) {
      const catMatch =
        ((t.flow === "spend" || t.flow === "refund") && (t.category ?? "Uncategorised") === category) ||
        t.flow === category;
      if (!catMatch) return false;
    }
    return matchesSearch(
      { merchant: t.merchant, note: t.note, label: txFlowLabel(t), amount: t.amount },
      search,
      hide,
    );
  });
  // Hidden amounts stay hidden in the field too, and such a search says why it finds nothing.
  const searchMasked = hide && looksLikeAmount(search);

  const visibleTxs = all ? filteredTxs : filteredTxs.slice(0, 12);
  const filteredSpendCents = sumMoneyCents(
    filteredTxs
      .filter((t) => t.counted && (t.flow === "spend" || t.flow === "refund"))
      .map((t) => {
        const c = parseMoneyCents(t.amount);
        return c === null ? null : -c;
      }),
  );

  // Category bar scale
  const maxCatAbs = Math.max(
    1,
    ...data.categories.flatMap((c) => {
      const cur = parseMoneyCents(c.spent);
      const prev = parseMoneyCents(c.previous);
      return [
        cur !== null ? Math.abs(centsToPlotNumber(cur)) : 0,
        prev !== null ? Math.abs(centsToPlotNumber(prev)) : 0,
      ];
    }),
  );

  const defaultAddDay = isCurrentMonth
    ? data.today.local
    : `${activeMonth}-${String(daysInMonth(activeMonth)).padStart(2, "0")}`;

  const renderReviewPanel = () => (
    <section
      id="ins-review"
      ref={reviewRef}
      className="ins-panel"
      tabIndex={-1}
      aria-label="Needs review"
    >
      <div className="ins-head">
        <div>
          <h2>
            {data.review.items.length > 0 ? (
              <>
                Needs review <span className="ins-count">{data.review.items.length}</span>
              </>
            ) : (
              <StatusPill tone="ok">Nothing left to review</StatusPill>
            )}
          </h2>
          {data.review.total_all_months > data.review.in_month ? (
            <p>
              {data.review.total_all_months - data.review.in_month} more in other months
            </p>
          ) : null}
        </div>
        {data.review.next_month ? (
          <button
            type="button"
            className="ins-link"
            onClick={() => updateRoute({ month: data.review.next_month, category: "", all: false, focus: "review" })}
          >
            Next review month ({formatMonthShort(data.review.next_month)})
          </button>
        ) : null}
      </div>

      {data.review.items.length > 0 ? (
        <div className="ins-rows">
          {data.review.items.map((item) =>
            item.kind === "uncategorised" ? (
              <div key={`u-${item.tx.id}`} className="ins-row">
                <div className="ins-grow">
                  <strong>{hide ? MASK : item.tx.merchant}</strong>
                  <small>
                    <Fragments
                      items={[
                        formatDayShort(item.tx.day),
                        formatMoney(item.tx.amount, item.tx.ccy, { signed: true, hide }),
                        "Uncategorised",
                      ]}
                    />
                  </small>
                </div>
                <button
                  type="button"
                  className="ins-btn"
                  aria-label={`Choose category for ${hide ? "hidden merchant" : item.tx.merchant}`}
                  onClick={() => setCategoriseTxId(item.tx.id)}
                >
                  Choose category
                </button>
              </div>
            ) : (
              <div key={`d-${item.tx.id}`} className="ins-row">
                <div className="ins-grow">
                  <strong>{hide ? MASK : item.tx.merchant}</strong>
                  <small>
                    <Fragments
                      items={[
                        <StatusPill key="dup" tone="warn">
                          Possible duplicate
                        </StatusPill>,
                        `${formatMoney(
                          (() => {
                            const c = parseMoneyCents(item.tx.amount);
                            return c === null ? null : c < 0n ? -c : c;
                          })(),
                          item.tx.ccy,
                          { hide },
                        )} counted once`,
                      ]}
                    />
                  </small>
                </div>
                <button
                  type="button"
                  className="ins-btn"
                  onClick={() => setDuplicateTxId(item.tx.id)}
                >
                  Compare
                </button>
              </div>
            ),
          )}
        </div>
      ) : null}
    </section>
  );

  return (
    <div className="ins-page" aria-busy={loading}>
      <SpendingHeader segment="personal" subtitle={coverageLine} />

      <div className="ins-stack">
        {isStaleMonth && loading ? (
          <div className="ins-box ins-between" role="status">
            <StatusPill tone="info">
              Loading {month ? formatMonthYear(month) : "selected month"}… Showing {formatMonthYear(activeMonth)}
            </StatusPill>
          </div>
        ) : error && dataAsOf ? (
          <div className="ins-box ins-warn ins-between" role="alert">
            <StatusPill tone="warn">
              {isStaleMonth && month
                ? `Could not load ${formatMonthYear(month)} · showing ${formatMonthYear(activeMonth)} from ${formatTimeInOffset(dataAsOf, offset)} ${formatOffsetLabel(offset)}`
                : `Refresh failed · showing data from ${formatTimeInOffset(dataAsOf, offset)} ${formatOffsetLabel(offset)}`}
            </StatusPill>
            <div className="ins-actions">
              {isStaleMonth ? (
                <button type="button" className="ins-link" onClick={() => updateRoute({ month: activeMonth })}>
                  Keep {formatMonthYear(activeMonth)}
                </button>
              ) : null}
              <button type="button" className="ins-link" onClick={() => setReloadNonce((n) => n + 1)}>
                Retry
              </button>
            </div>
          </div>
        ) : null}

        {importNotice ? (
          <div className="ins-box ins-warn ins-between" role="status">
            <span>{importNotice}</span>
            <button type="button" className="ins-link" onClick={() => setImportNotice(null)}>
              Dismiss
            </button>
          </div>
        ) : null}

        {/* Month picker + actions */}
        <div className="ins-between ins-wrap">
          <div className="ins-actions">
            <select
              id="ins-month-select"
              aria-label="Month"
              value={activeMonth}
              onChange={(e) => {
                // The address already names this month when its report failed to load; choosing it again reads it again.
                if (e.target.value === month && !loading) return setReloadNonce((n) => n + 1);
                clearSearch();
                updateRoute({ month: e.target.value, category: "", all: false });
              }}
            >
              {monthOptions.map((m) => (
                <option key={m} value={m}>
                  {formatMonthYear(m)}
                </option>
              ))}
            </select>
            {data.state === "empty" && data.review.total_all_months > 0 && data.review.next_month ? (
              <button
                type="button"
                className="ins-link"
                onClick={() => updateRoute({ month: data.review.next_month, focus: "review" })}
              >
                {data.review.total_all_months} to review in {formatMonthShort(data.review.next_month)}
              </button>
            ) : null}
          </div>
          <div className="ins-actions">
            <button type="button" className="ins-btn" onClick={() => setImportOpen(true)}>
              <Icon name="import" size={16} />
              <span>Import CSV</span>
            </button>
            <button
              type="button"
              className="ins-btn ins-primary"
              onClick={() => setAddEditState({ open: true, txId: null })}
            >
              <Icon name="plus" size={16} />
              <span>Add transaction</span>
            </button>
          </div>
        </div>

        {data.state === "empty" ? (
          <section className="ins-panel">
            <EmptyState
              title={`No transactions in ${monthName}`}
              description="Import a DBS export or add a transaction by hand. Months without verified coverage have no spending total."
              action={
                <button type="button" className="ins-btn ins-primary" onClick={() => setImportOpen(true)}>
                  Import CSV
                </button>
              }
            />
          </section>
        ) : (
          <>
            {/* Four KPIs */}
            <div className="ins-personal-kpis">
              <section className="ins-panel ins-metric">
                <div className="ins-label">
                  {data.state === "covered"
                    ? `${monthName}${isCurrentMonth ? " to date" : ""}`
                    : data.state === "partial"
                      ? "Recorded · partial month"
                      : "Recorded · manual only"}
                </div>
                <ValueText>{formatMoney(data.summary.spent, data.ccy, { hide })}</ValueText>
                <p>
                  {data.summary.budget !== null
                    ? `${formatPercent(data.summary.percent, { hide })} of ${formatMoney(data.summary.budget, data.ccy, { decimals: 0, hide })} budget`
                    : "No personal budget"}
                </p>
                {data.summary.percent !== null ? (
                  <div className="ins-space-sm">
                    <TrackBar value={data.summary.percent} max={100} marks={[80, 100]} />
                  </div>
                ) : null}
              </section>

              <section className="ins-panel ins-metric">
                <div className="ins-label">
                  {data.summary.compared
                    ? `Change vs ${formatMonthName(data.summary.compared.previous_month)}`
                    : "Change vs previous month"}
                </div>
                <ValueText>
                  {comparedDeltaCents !== null
                    ? formatMoney(comparedDeltaCents, data.ccy, { signed: true, hide })
                    : "—"}
                </ValueText>
                <p>
                  {data.summary.compared ? (
                    <Fragments
                      items={[
                        isWholeMonthCompare
                          ? `${formatMonthName(activeMonth)} vs ${formatMonthName(data.summary.compared.previous_month)}`
                          : `1–${data.summary.compared.days} ${formatMonthShort(activeMonth)} vs 1–${prevComparedDays} ${formatMonthShort(data.summary.compared.previous_month)}`,
                        `${formatMoney(data.summary.compared.current, data.ccy, { hide })} vs ${formatMoney(data.summary.compared.previous, data.ccy, { hide })}`,
                      ]}
                    />
                  ) : (
                    "No comparable verified coverage"
                  )}
                </p>
              </section>

              <section className="ins-panel ins-metric">
                <div className="ins-label">
                  {data.summary.income !== null ? "Income" : "Income recorded"}
                </div>
                <ValueText>
                  {data.summary.income !== null
                    ? formatMoney(data.summary.income, data.ccy, { hide })
                    : data.summary.income_recorded !== null
                      ? formatMoney(data.summary.income_recorded, data.ccy, { hide })
                      : "—"}
                </ValueText>
                <p>
                  {data.summary.income !== null && data.summary.after_spending !== null
                    ? `${formatMoney(data.summary.after_spending, data.ccy, { hide })} after spending`
                    : data.summary.income_recorded !== null
                      ? data.coverage.through
                        ? `Recorded so far · verified through ${formatDayShort(data.coverage.through)}`
                        : "Recorded so far · month not verified through end"
                      : "No income recorded"}
                </p>
              </section>

              <section className="ins-panel ins-metric">
                <div className="ins-label">To review · all months</div>
                <ValueText>{String(data.review.total_all_months)}</ValueText>
                <p>
                  {data.review.total_all_months > 0 ? (
                    `${data.review.in_month} in ${monthName}`
                  ) : (
                    <StatusPill tone="ok">Up to date</StatusPill>
                  )}
                </p>
                {data.review.total_all_months > 0 ? (
                  <button
                    type="button"
                    className="ins-link"
                    onClick={() => {
                      if (data.review.in_month > 0) {
                        reviewRef.current?.focus({ preventScroll: true });
                        reviewRef.current?.scrollIntoView({ block: "nearest" });
                      } else if (data.review.next_month) {
                        updateRoute({ month: data.review.next_month, focus: "review" });
                      }
                    }}
                  >
                    Review now <Icon name="next" size={14} />
                  </button>
                ) : null}
              </section>
            </div>

            {/* Coverage disclosure line when later entries or partial coverage */}
            {hasLater || data.state !== "covered" || rowsOnlyAccounts.length > 0 ? (
              <p className="quiet small">
                {hasLater && data.coverage.through
                  ? `${formatMoney(data.summary.later, data.ccy, { signed: true, hide })} in spending after ${formatDayShort(data.coverage.through)} (excluded from comparison). `
                  : ""}
                {rowsOnlyAccounts.length > 0
                  ? `Account ${rowsOnlyAccounts.map((a) => a.account).join(", ")} has unverified rows only, so month-to-month comparisons are suppressed.`
                  : data.state === "partial"
                    ? "Only partial bank coverage is verified for this month."
                    : data.state === "manual_only"
                      ? "Only manual entries are available for this month."
                      : ""}
              </p>
            ) : null}

            {/* Review panel on top when items exist */}
            {data.review.total_all_months > 0 ? renderReviewPanel() : null}

            {/* Categories + Subscriptions */}
            <div className="ins-split">
              <section className="ins-panel">
                <div className="ins-head">
                  <div>
                    <h2>Categories</h2>
                    <p>
                      {data.summary.compared
                        ? isWholeMonthCompare
                          ? `Bars show ${formatMonthShort(activeMonth)} spend. Markers show full ${formatMonthShort(data.summary.compared.previous_month)}.`
                          : `Bars show ${formatMonthShort(activeMonth)} spend. Markers show 1–${prevComparedDays} ${formatMonthShort(data.summary.compared.previous_month)}.`
                        : "No previous month comparison available."}
                    </p>
                  </div>
                </div>
                {data.categories.length === 0 ? (
                  <p className="quiet small">No spending in this month.</p>
                ) : (
                  <div className="ins-category-list">
                    {data.categories.map((c) => {
                      const spentCents = parseMoneyCents(c.spent) ?? 0n;
                      const prevCents = parseMoneyCents(c.previous);
                      const matchedCents = parseMoneyCents(c.matched);
                      const delta =
                        matchedCents !== null && prevCents !== null ? matchedCents - prevCents : null;
                      const hasAdj = matchedCents !== null && matchedCents !== spentCents;
                      const barVal = Math.abs(centsToPlotNumber(spentCents));
                      const markVals =
                        prevCents !== null ? [Math.abs(centsToPlotNumber(prevCents))] : [];
                      const barColor = c.refund || spentCents < 0n
                        ? "var(--s2)"
                        : c.name === "Uncategorised"
                          ? "var(--other)"
                          : "var(--s1)";

                      return (
                        <button
                          key={c.name}
                          type="button"
                          className="ins-category"
                          aria-pressed={category === c.name}
                          aria-label={spokenText(
                            `${c.name} · ${formatMoney(c.spent, data.ccy, { hide })}. Filter transactions`,
                          )}
                          onClick={() => {
                            const nextCat = category === c.name ? "" : c.name;
                            // Match mockup line 2761: clicking a category clears any competing search text
                            // without overwriting the previous history entry's view memory (so Back restores it).
                            if (search) {
                              setSearch("");
                            }
                            updateRoute({ category: nextCat, all: false });
                            requestAnimationFrame(() => txRef.current?.scrollIntoView({ block: "nearest" }));
                          }}
                        >
                          <span>{c.name}</span>
                          <TrackBar value={barVal} max={maxCatAbs} color={barColor} marks={markVals} />
                          <span className="num ins-right">{formatMoney(c.spent, data.ccy, { hide })}</span>
                          {data.summary.compared ? (
                            <span className="ins-change num ins-right quiet">
                              {delta !== null ? formatMoney(delta, data.ccy, { signed: true, hide }) : "—"}
                            </span>
                          ) : null}
                          {hasAdj && data.coverage.through ? (
                            <small className="ins-category-window">
                              Compares {formatMoney(c.matched, data.ccy, { hide })} through{" "}
                              {formatDayShort(data.coverage.through)} with{" "}
                              {formatMoney(c.previous, data.ccy, { hide })}.
                            </small>
                          ) : null}
                        </button>
                      );
                    })}
                  </div>
                )}
                <p className="ins-topline quiet small">
                  Select a category to filter transactions. Refunds reduce their category.
                </p>
              </section>

              <section className="ins-panel">
                <div className="ins-head">
                  <div>
                    <h2>Subscriptions</h2>
                    <p>
                      {data.subscriptions.state === "need_history"
                        ? "More bank history needed to identify subscriptions"
                        : data.subscriptions.items.length > 0
                          ? `${formatMoney(data.subscriptions.monthly_total, data.ccy, { hide })} per month · estimated next charges`
                          : "No recurring payments detected"}
                    </p>
                  </div>
                </div>

                {subError ? (
                  <p className="ins-err ins-space-bottom" role="alert">
                    × {subError}
                  </p>
                ) : null}

                {data.subscriptions.items.length > 0 ? (
                  <table className="ins-table" aria-label="Subscriptions">
                    <thead>
                      <tr>
                        <th scope="col">Merchant</th>
                        <th scope="col">Monthly</th>
                        <th scope="col">{isCurrentMonth ? "Next" : "Charged"}</th>
                      </tr>
                    </thead>
                    <tbody>
                      {data.subscriptions.items.map((item) => {
                        const dCents = parseMoneyCents(item.delta);
                        return (
                          <tr key={item.merchant_key}>
                            <td>{hide ? MASK : item.merchant}</td>
                            <td className="num">
                              {formatMoney(item.amount, data.ccy, { hide })}
                              {dCents !== null && dCents !== 0n ? (
                                <small>{formatMoney(dCents, data.ccy, { signed: true, hide })} vs prior</small>
                              ) : null}
                            </td>
                            <td>
                              {isCurrentMonth
                                ? formatDayShort(item.next_expected)
                                : formatDayShort(item.last_charged)}
                            </td>
                          </tr>
                        );
                      })}
                    </tbody>
                  </table>
                ) : null}

                {data.subscriptions.candidate ? (
                  <div className="ins-box ins-space">
                    <strong>
                      Is {hide ? MASK : data.subscriptions.candidate.merchant} recurring?
                    </strong>
                    <p className="quiet small">
                      {candidateNote(
                        data.subscriptions.candidate.charges,
                        formatMoney(data.subscriptions.candidate.amount, data.ccy, { hide }),
                      )}
                    </p>
                    <div className="ins-actions ins-space-sm">
                      <button
                        type="button"
                        className="ins-btn"
                        disabled={subBusy}
                        onClick={() =>
                          void handleSubscriptionDecision(
                            data.subscriptions.candidate!.merchant_key,
                            "confirmed",
                          )
                        }
                      >
                        Confirm
                      </button>
                      <button
                        type="button"
                        className="ins-btn ins-ghost"
                        disabled={subBusy}
                        onClick={() =>
                          void handleSubscriptionDecision(
                            data.subscriptions.candidate!.merchant_key,
                            "dismissed",
                          )
                        }
                      >
                        Dismiss
                      </button>
                    </div>
                  </div>
                ) : null}

                {data.subscriptions.decided ? (
                  <p className="ins-space-sm quiet small">
                    {hide ? MASK : data.subscriptions.decided.merchant} {data.subscriptions.decided.decision}.{" "}
                    <button
                      type="button"
                      className="ins-link"
                      disabled={subBusy}
                      onClick={() =>
                        void handleSubscriptionDecision(data.subscriptions.decided!.merchant_key, "undo")
                      }
                    >
                      Undo
                    </button>
                  </p>
                ) : null}
              </section>
            </div>

            {/* Review panel at bottom when empty */}
            {data.review.total_all_months === 0 ? renderReviewPanel() : null}

            {/* Transactions */}
            <section
              id="ins-transactions"
              ref={txRef}
              className="ins-panel"
              tabIndex={-1}
              aria-label="Transactions"
            >
              <div className="ins-head">
                <div>
                  <h2>Transactions</h2>
                  <p>Select a merchant to edit. Transfers and work charges are excluded from spend.</p>
                </div>
              </div>

              <div className="ins-tools ins-space-bottom">
                <select
                  aria-label="Category filter"
                  value={category}
                  onChange={(e) => updateRouteKeepingSearch({ category: e.target.value, all: false })}
                >
                  <option value="">All categories</option>
                  {data.category_options.map((c) => (
                    <option key={c} value={c}>
                      {c}
                    </option>
                  ))}
                  <option value="Uncategorised">Uncategorised</option>
                  <option value="refund">Refunds</option>
                  <option value="income">Income</option>
                  <option value="transfer">Transfers</option>
                  <option value="work">Work charges</option>
                </select>

                <input
                  type={searchMasked ? "password" : "search"}
                  autoComplete="off"
                  className="ins-grow"
                  aria-describedby={searchMasked ? "ins-search-hidden" : undefined}
                  aria-label="Search transactions"
                  placeholder="Search transactions"
                  value={search}
                  onChange={(e) => {
                    const val = e.target.value;
                    setSearch(val);
                    writeCurrentViewMemory({ search: val || undefined });
                  }}
                />

                {category || search ? (
                  <button
                    type="button"
                    className="ins-link"
                    onClick={() => {
                      clearSearch();
                      updateRoute({ category: "", all: false });
                    }}
                  >
                    Clear
                  </button>
                ) : null}
              </div>

              {searchMasked ? (
                <p id="ins-search-hidden" className="quiet small ins-space-bottom" role="status">
                  Amounts cannot be searched while they are hidden.
                </p>
              ) : null}

              {filteredTxs.length === 0 ? (
                <EmptyState
                  title="No matching transactions"
                  description={
                    searchMasked
                      ? "Search by merchant or category, or show amounts first."
                      : "Try a different category or search term."
                  }
                  action={
                    category || search ? (
                      <button
                        type="button"
                        className="ins-btn"
                        onClick={() => {
                          clearSearch();
                          updateRoute({ category: "", all: false });
                        }}
                      >
                        Clear filters
                      </button>
                    ) : undefined
                  }
                />
              ) : (
                <>
                  <div className="ins-between ins-space-bottom">
                    <p className="quiet small">
                      {filteredTxs.length} {filteredTxs.length === 1 ? "result" : "results"}
                    </p>
                    <p className="quiet small">
                      Spend · {formatMoney(filteredSpendCents ?? 0n, data.ccy, { hide })}
                    </p>
                  </div>

                  <table className="ins-table ins-ledger ins-fold" aria-label="Transactions">
                    <thead>
                      <tr>
                        <th scope="col">Date</th>
                        <th scope="col">Merchant</th>
                        <th scope="col">Category or flow</th>
                        <th scope="col">Amount</th>
                      </tr>
                    </thead>
                    <tbody>
                      {visibleTxs.map((t) => {
                        const isDup = t.duplicate_of !== null;
                        return (
                          <tr key={t.id}>
                            <td className="nowrap">{formatDayShort(t.day)}</td>
                            <td>
                              <button
                                type="button"
                                className="ins-expand"
                                onClick={() => {
                                  if (isDup) setDuplicateTxId(t.id);
                                  else setAddEditState({ open: true, txId: t.id });
                                }}
                              >
                                <Icon name="next" size={13} />
                                <span>{hide ? MASK : t.merchant}</span>
                              </button>
                              {t.note ? <small>{hide ? MASK : t.note}</small> : null}
                            </td>
                            <td>
                              {txFlowLabel(t)}
                              {isDup ? (
                                <small>Possible duplicate · excluded</small>
                              ) : t.provisional ? (
                                <small>Manual · provisional</small>
                              ) : null}
                            </td>
                            <td className="num">
                              {formatMoney(t.amount, t.ccy, { signed: true, hide })}
                            </td>
                          </tr>
                        );
                      })}
                    </tbody>
                  </table>

                  {filteredTxs.length > 12 ? (
                    <button
                      type="button"
                      className="ins-btn ins-space-sm"
                      onClick={() => updateRouteKeepingSearch({ all: !all })}
                    >
                      {all ? "Show fewer" : `Show all ${filteredTxs.length}`}
                    </button>
                  ) : null}
                </>
              )}
            </section>
          </>
        )}
      </div>

      {/* Dialogs */}
      <AddEditTxDialog
        open={addEditState.open}
        token={token}
        tx={editTx}
        defaultDay={defaultAddDay}
        todayLocal={data.today.local}
        categoryOptions={data.category_options}
        merchantsRecent={data.merchants_recent}
        accounts={data.accounts}
        hide={hide}
        onClose={() => setAddEditState({ open: false, txId: null })}
        onReloadNeeded={reloadForDialog}
        onSaved={handleAfterWrite}
      />

      <CategoriseDialog
        open={Boolean(categoriseTxId)}
        token={token}
        tx={categoriseTx}
        categoryOptions={data.category_options}
        hide={hide}
        onClose={() => setCategoriseTxId(null)}
        onReloadNeeded={reloadForDialog}
        onSaved={handleAfterWrite}
      />

      <DuplicateCompareDialog
        open={Boolean(duplicateTxId)}
        token={token}
        pair={duplicatePair}
        hide={hide}
        onClose={() => setDuplicateTxId(null)}
        onReloadNeeded={reloadForDialog}
        onSaved={handleAfterWrite}
      />

      <ImportCsvDialog
        open={importOpen}
        token={token}
        accounts={data.accounts}
        todayLocal={data.today.local}
        offsetMinutes={offset}
        hide={hide}
        onClose={() => setImportOpen(false)}
        onImported={async (msg, rejectedRowsWarning, outcome) => {
          if (rejectedRowsWarning && mountedRef.current && window.location.hash === outcome.initiatedHash) {
            setImportNotice(msg);
          }
          await handleAfterWrite(msg, outcome);
        }}
      />
    </div>
  );
}
