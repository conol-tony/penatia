// Categorise transaction with optional rule preview (CONTRACT.md §2.3 #8 & #11).

import { useCallback, useEffect, useRef, useState } from "react";
import { insightsApi, isApiError } from "../api";
import { formatDayShort } from "../dates";
import { formatMoney, MASK } from "../money";
import { insightsStore } from "../store";
import type { PersonalResponse, RulePreviewResponse, Tx } from "../types";
import { Dialog } from "../ui";

export function CategoriseDialog({
  open,
  token,
  tx,
  categoryOptions,
  hide,
  onClose,
  onReloadNeeded,
  onSaved,
}: {
  open: boolean;
  token: string;
  tx: Tx | null;
  categoryOptions: readonly string[];
  hide: boolean;
  onClose: () => void;
  onReloadNeeded: () => Promise<PersonalResponse | null | void>;
  onSaved: (message: string, focusId?: string, initiatedHash?: string) => Promise<void>;
}) {
  const openSeqRef = useRef(0);
  const wasOpenRef = useRef(false);
  const previewSeqRef = useRef(0);

  const [openingTx, setOpeningTx] = useState<Tx | null>(null);
  const [expectedVersion, setExpectedVersion] = useState(1);
  const [category, setCategory] = useState("");
  const [makeRule, setMakeRule] = useState(false);
  const [previewState, setPreviewState] = useState<{
    key: string;
    data: RulePreviewResponse;
  } | null>(null);
  const [previewLoading, setPreviewLoading] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");
  const [ruleConflict, setRuleConflict] = useState<string | null>(null);
  const [conflictLatest, setConflictLatest] = useState<Tx | null | undefined>(undefined);

  // Freeze opening row & version on open transition; background refreshes never silently advance expectedVersion.
  useEffect(() => {
    if (!open) {
      if (wasOpenRef.current) {
        wasOpenRef.current = false;
        openSeqRef.current += 1;
        previewSeqRef.current += 1;
      }
      return;
    }
    if (wasOpenRef.current || !tx) return;
    wasOpenRef.current = true;
    openSeqRef.current += 1;
    previewSeqRef.current += 1;
    setOpeningTx(tx);
    setExpectedVersion(tx.version);
    setCategory(tx.category ?? "");
    setMakeRule(false);
    setPreviewState(null);
    setPreviewLoading(false);
    setError("");
    setNotice("");
    setRuleConflict(null);
    setConflictLatest(undefined);
    setBusy(false);
  }, [open, tx]);

  const activePreviewKey = openingTx && makeRule && category ? `${openingTx.id}|${category}` : "";
  const preview = previewState && previewState.key === activePreviewKey ? previewState.data : null;
  const rowMissing = Boolean(open && openingTx && tx === null);

  const loadPreview = useCallback(
    async (txId: string, cat: string, opts?: { preserveNotice?: boolean; signal?: AbortSignal }) => {
      const gen = insightsStore.getGeneration();
      const seq = ++previewSeqRef.current;
      const key = `${txId}|${cat}`;
      setPreviewState(null);
      setPreviewLoading(true);
      setError("");
      if (!opts?.preserveNotice) setNotice("");
      try {
        const res = await insightsApi.rulePreview(token, { transaction_id: txId, category: cat }, opts?.signal);
        if (opts?.signal?.aborted || !insightsStore.isCurrent(gen) || previewSeqRef.current !== seq) return;
        setPreviewState({ key, data: res });
        setPreviewLoading(false);
      } catch (err) {
        if (opts?.signal?.aborted || previewSeqRef.current !== seq) return;
        if (insightsStore.handleError(err, gen)) return;
        setPreviewState(null);
        setPreviewLoading(false);
        setError(isApiError(err) ? err.message : "Could not load rule preview.");
      }
    },
    [token],
  );

  useEffect(() => {
    if (!open || !openingTx || !makeRule || !category) {
      previewSeqRef.current += 1;
      setPreviewState(null);
      setPreviewLoading(false);
      return;
    }
    const ctrl = new AbortController();
    void loadPreview(openingTx.id, category, { signal: ctrl.signal });
    return () => ctrl.abort();
  }, [open, openingTx?.id, makeRule, category, loadPreview]);

  const submit = async (withRule: boolean) => {
    if (!openingTx) return;
    if (rowMissing) {
      setError("This transaction is no longer present in the loaded month.");
      return;
    }
    if (conflictLatest !== undefined) {
      setError("Confirm updating the latest version before saving.");
      return;
    }
    if (!category) {
      setError("Select a category.");
      return;
    }
    if (withRule && !preview) {
      setError("Wait for the rule preview before saving.");
      return;
    }

    const gen = insightsStore.getGeneration();
    const submitSeq = openSeqRef.current;
    const initiatedHash = window.location.hash;
    setBusy(true);
    setError("");
    setNotice("");
    setRuleConflict(null);

    try {
      const res = await insightsApi.setCategory(token, openingTx.id, {
        category,
        rule: withRule,
        expected_version: expectedVersion,
        ...(withRule && preview ? { preview: preview.preview } : {}),
      });
      if (!insightsStore.isCurrent(gen)) return;
      if (openSeqRef.current !== submitSeq || window.location.hash !== initiatedHash) {
        insightsStore.invalidateTodayCache(gen);
        void insightsStore.refreshSources();
        return;
      }
      await onSaved(`Category saved · ${res.review_total} left to review`, "ins-review", initiatedHash);
      if (openSeqRef.current === submitSeq && insightsStore.isCurrent(gen)) onClose();
    } catch (err) {
      if (insightsStore.handleError(err, gen)) return;
      if (openSeqRef.current !== submitSeq || window.location.hash !== initiatedHash) return;
      if (isApiError(err) && err.status === 409) {
        if (err.code === "preview_changed") {
          setNotice("Matching transactions changed since preview. Review the updated preview below before saving.");
          await loadPreview(openingTx.id, category, { preserveNotice: true });
        } else if (err.code === "rule_exists") {
          const existingCat = typeof err.details?.category === "string" ? err.details.category : null;
          const existingFlow = typeof err.details?.flow === "string" ? err.details.flow : null;
          const target = existingCat
            ? `category “${existingCat}”`
            : existingFlow
              ? `flow “${existingFlow}”`
              : "another target";
          setRuleConflict(`A rule for this pattern already exists for ${target}.`);
        } else if (err.code === "conflict") {
          try {
            const fresh = await onReloadNeeded();
            if (openSeqRef.current !== submitSeq || !insightsStore.isCurrent(gen)) return;
            const latestRow =
              fresh && "transactions" in fresh
                ? fresh.transactions.find((t) => t.id === openingTx.id) ?? null
                : null;
            setConflictLatest(latestRow);
            setNotice(
              latestRow
                ? `This transaction changed elsewhere (version ${openingTx.version} → ${latestRow.version}, now ${latestRow.category ?? "Uncategorised"}). Your category choice is kept.`
                : "This transaction changed elsewhere and is no longer present in the loaded month.",
            );
          } catch {
            if (openSeqRef.current !== submitSeq || !insightsStore.isCurrent(gen)) return;
            setConflictLatest(null);
            setNotice("This transaction changed elsewhere and the latest version could not be loaded.");
          }
        } else {
          setError(err.message);
        }
      } else {
        setError(isApiError(err) ? err.message : "Could not save category.");
      }
    } finally {
      if (openSeqRef.current === submitSeq && insightsStore.isCurrent(gen)) setBusy(false);
    }
  };

  return (
    <Dialog open={open && Boolean(openingTx)} title="Choose category" onClose={onClose}>
      {openingTx ? (
        <form
          className="ins-form"
          onSubmit={(e) => {
            e.preventDefault();
            void submit(makeRule);
          }}
        >
          <div>
            <strong>{hide ? MASK : openingTx.merchant}</strong>
            <p className="quiet small">
              {formatDayShort(openingTx.day)} · {formatMoney(openingTx.amount, openingTx.ccy, { signed: true, hide })}
            </p>
          </div>

          {rowMissing ? (
            <div className="ins-box ins-warn" role="alert">
              This transaction is no longer present in the loaded month.
            </div>
          ) : null}

          {notice ? (
            <div className="ins-box ins-warn" role="alert">
              <p>{notice}</p>
              {conflictLatest ? (
                <div className="ins-actions ins-space-sm">
                  <button
                    type="button"
                    className="ins-btn ins-primary"
                    onClick={() => {
                      setOpeningTx(conflictLatest);
                      setExpectedVersion(conflictLatest.version);
                      setConflictLatest(undefined);
                      setNotice("");
                    }}
                  >
                    Apply choice to latest (v{conflictLatest.version})
                  </button>
                </div>
              ) : null}
            </div>
          ) : null}

          {ruleConflict ? (
            <div className="ins-box ins-warn" role="alert">
              <p>{ruleConflict}</p>
              <div className="ins-actions ins-space-sm">
                <button
                  type="button"
                  className="ins-btn ins-primary"
                  disabled={busy}
                  onClick={() => void submit(false)}
                >
                  Save category without a rule
                </button>
              </div>
            </div>
          ) : null}

          <label className="ins-field">
            <span>Category</span>
            <select
              name="category"
              data-autofocus
              value={category}
              onChange={(e) => {
                setCategory(e.target.value);
                setRuleConflict(null);
              }}
            >
              <option value="">Decide later</option>
              {categoryOptions.map((c) => (
                <option key={c} value={c}>
                  {c}
                </option>
              ))}
            </select>
          </label>

          <label className="ins-check">
            <input
              type="checkbox"
              checked={makeRule}
              onChange={(e) => {
                setMakeRule(e.target.checked);
                setRuleConflict(null);
              }}
            />
            <span>Apply to future matches</span>
          </label>

          {makeRule ? (
            <div className="ins-box">
              {!category ? (
                <p className="quiet small">Select a category to preview matching transactions.</p>
              ) : previewLoading ? (
                <p className="quiet small">Checking matching transactions…</p>
              ) : preview ? (
                <>
                  <strong>
                    Contains “{hide ? MASK : preview.pattern}” → {category}
                  </strong>
                  <p className="quiet small">
                    {preview.matches.length > 0
                      ? `Also changes ${preview.matches.length} existing ${preview.matches.length === 1 ? "transaction" : "transactions"}`
                      : "No other existing entries change."}
                  </p>
                  {preview.matches.length > 0 ? (
                    <div className="ins-rows ins-space-sm">
                      {preview.matches.map((m) => (
                        <div key={m.id} className="ins-row">
                          <div className="ins-grow">
                            <span>{hide ? MASK : m.merchant}</span>
                            <small>{formatDayShort(m.day)}</small>
                          </div>
                          <span className="num">{formatMoney(m.amount, m.ccy, { signed: true, hide })}</span>
                        </div>
                      ))}
                    </div>
                  ) : null}
                  <p className="quiet small ins-space-sm">
                    Only uncategorised purchases and refunds match. Manual categories stay as entered.
                  </p>
                </>
              ) : null}
            </div>
          ) : null}

          {error ? (
            <p className="ins-err" role="alert">
              × {error}
            </p>
          ) : null}

          <div className="ins-actions ins-end">
            <button type="button" className="ins-btn" onClick={onClose} disabled={busy}>
              Cancel
            </button>
            <button
              type="submit"
              className="ins-btn ins-primary"
              disabled={busy || rowMissing || conflictLatest !== undefined || (makeRule && (!preview || previewLoading))}
            >
              {busy ? "Saving…" : makeRule ? "Save category and rule" : "Save category"}
            </button>
          </div>
        </form>
      ) : null}
    </Dialog>
  );
}
