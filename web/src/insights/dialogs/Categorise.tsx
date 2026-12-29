// Categorise transaction with optional rule preview (CONTRACT.md §2.3 #8 & #11).

import { useCallback, useEffect, useRef, useState } from "react";
import { insightsApi, isApiError } from "../api";
import { formatDayShort } from "../dates";
import { formatMoney, MASK } from "../money";
import { insightsStore } from "../store";
import type { RulePreviewResponse, Tx } from "../types";
import { Dialog } from "../ui";
import { findTransaction, type LatestPersonal, type SaveOutcome } from "./outcome";

/** A preview belongs to one draft: the row, the chosen category and the version it was opened or reconciled at. */
function previewKey(txId: string, category: string, version: number): string {
  return `${txId}|${category}|${version}`;
}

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
  onReloadNeeded: () => Promise<LatestPersonal>;
  onSaved: (message: string, outcome: SaveOutcome) => Promise<void>;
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
  const [busy, setBusy] = useState<false | "loading" | "saving">(false);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");
  const [ruleConflict, setRuleConflict] = useState<string | null>(null);
  /** The changed row to reconcile with, or why it cannot be shown. */
  const [conflict, setConflict] = useState<Tx | "gone" | "failed" | null>(null);
  const [previewNonce, setPreviewNonce] = useState(0);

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
    setConflict(null);
    setBusy(false);
  }, [open, tx]);

  const activePreviewKey = openingTx && makeRule && category ? previewKey(openingTx.id, category, expectedVersion) : "";
  const preview = previewState && previewState.key === activePreviewKey ? previewState.data : null;
  const rowMissing = Boolean(open && openingTx && tx === null);

  const loadPreview = useCallback(
    async (txId: string, cat: string, version: number, opts?: { preserveNotice?: boolean; signal?: AbortSignal }) => {
      const gen = insightsStore.getGeneration();
      const seq = ++previewSeqRef.current;
      const key = previewKey(txId, cat, version);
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
    void loadPreview(openingTx.id, category, expectedVersion, { signal: ctrl.signal });
    return () => ctrl.abort();
  }, [open, openingTx?.id, makeRule, category, expectedVersion, previewNonce, loadPreview]);

  useEffect(
    () => () => {
      openSeqRef.current += 1;
      previewSeqRef.current += 1;
    },
    [],
  );

  const loadLatest = async (base: Tx, submitSeq: number, gen: number) => {
    const latest = await onReloadNeeded();
    if (openSeqRef.current !== submitSeq || !insightsStore.isCurrent(gen)) return;
    setConflict(latest.status === "failed" ? "failed" : findTransaction(latest.data, base.id) ?? "gone");
  };

  const retryLatest = async () => {
    if (!openingTx) return;
    const submitSeq = openSeqRef.current;
    const gen = insightsStore.getGeneration();
    setBusy("loading");
    await loadLatest(openingTx, submitSeq, gen);
    if (openSeqRef.current === submitSeq && insightsStore.isCurrent(gen)) setBusy(false);
  };

  const submit = async (withRule: boolean) => {
    if (!openingTx) return;
    if (rowMissing) {
      setError("This transaction is no longer present in the loaded month.");
      return;
    }
    if (conflict) {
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
    setBusy("saving");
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
        insightsStore.noteLateWrite(gen);
        return;
      }
      await onSaved(`Category saved · ${res.review_total} left to review`, {
        focusId: "ins-review",
        initiatedHash,
        isActive: () => openSeqRef.current === submitSeq,
      });
      if (openSeqRef.current === submitSeq && insightsStore.isCurrent(gen)) onClose();
    } catch (err) {
      if (insightsStore.handleError(err, gen)) return;
      if (openSeqRef.current !== submitSeq || window.location.hash !== initiatedHash) return;
      if (isApiError(err) && err.status === 409) {
        if (err.code === "preview_changed") {
          setNotice("Matching transactions changed since preview. Review the updated preview below before saving.");
          await loadPreview(openingTx.id, category, expectedVersion, { preserveNotice: true });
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
          await loadLatest(openingTx, submitSeq, gen);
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
    <Dialog open={open && Boolean(openingTx)} title="Choose category" saving={busy === "saving"} onClose={onClose}>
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

          {rowMissing && conflict !== "gone" ? (
            <div className="ins-box ins-warn" role="alert">
              This transaction is no longer present in the loaded month.
            </div>
          ) : null}

          {notice ? (
            <div className="ins-box ins-warn" role="alert">
              <p>{notice}</p>
            </div>
          ) : null}

          {/* Rendered from the conflict itself, so editing the draft can never take the way out away. */}
          {conflict ? (
            <div className="ins-box ins-warn" role="alert">
              <p>
                {conflict === "failed"
                  ? "This transaction changed elsewhere, and the latest version could not be loaded. Your category choice is kept."
                  : conflict === "gone"
                    ? "This transaction changed elsewhere and is no longer present in the loaded month."
                    : `This transaction changed elsewhere (version ${openingTx.version} → ${conflict.version}, now ${conflict.category ?? "Uncategorised"}). Your category choice is kept.`}
              </p>
              {conflict === "failed" ? (
                <div className="ins-actions ins-space-sm">
                  <button type="button" className="ins-btn" disabled={busy !== false} onClick={() => void retryLatest()}>
                    {busy ? "Loading…" : "Retry"}
                  </button>
                </div>
              ) : conflict !== "gone" ? (
                <div className="ins-actions ins-space-sm">
                  <button
                    type="button"
                    className="ins-btn ins-primary"
                    onClick={() => {
                      setOpeningTx(conflict);
                      setExpectedVersion(conflict.version);
                      setConflict(null);
                    }}
                  >
                    Apply choice to latest (v{conflict.version})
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
                  disabled={busy !== false}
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
              disabled={busy !== false}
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
              disabled={busy !== false}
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
              ) : (
                <button type="button" className="ins-link" onClick={() => setPreviewNonce((n) => n + 1)}>
                  Retry preview
                </button>
              )}
            </div>
          ) : null}

          {error ? (
            <p className="ins-err" role="alert">
              × {error}
            </p>
          ) : null}

          <div className="ins-actions ins-end">
            <button type="button" className="ins-btn" onClick={onClose} disabled={busy !== false}>
              Cancel
            </button>
            <button
              type="submit"
              className="ins-btn ins-primary"
              disabled={busy !== false || rowMissing || conflict !== null || (makeRule && (!preview || previewLoading))}
            >
              {busy ? "Saving…" : makeRule ? "Save category and rule" : "Save category"}
            </button>
          </div>
        </form>
      ) : null}
    </Dialog>
  );
}
