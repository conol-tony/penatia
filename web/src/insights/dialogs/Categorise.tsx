// Categorise transaction with optional rule preview (CONTRACT.md §2.3 #8 & #11).

import { useCallback, useEffect, useState } from "react";
import { insightsApi, isApiError } from "../api";
import { formatDayShort } from "../dates";
import { formatMoney, MASK } from "../money";
import { insightsStore } from "../store";
import type { RulePreviewResponse, Tx } from "../types";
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
  onReloadNeeded: () => Promise<void>;
  onSaved: (message: string, focusId?: string) => Promise<void>;
}) {
  const [category, setCategory] = useState("");
  const [makeRule, setMakeRule] = useState(false);
  const [preview, setPreview] = useState<RulePreviewResponse | null>(null);
  const [previewLoading, setPreviewLoading] = useState(false);
  const [expectedVersion, setExpectedVersion] = useState(1);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");
  const [ruleConflict, setRuleConflict] = useState<string | null>(null);

  useEffect(() => {
    if (!open || !tx) return;
    setCategory(tx.category ?? "");
    setMakeRule(false);
    setPreview(null);
    setExpectedVersion(tx.version);
    setError("");
    setNotice("");
    setRuleConflict(null);
    setBusy(false);
  }, [open, tx?.id]);

  useEffect(() => {
    if (tx && tx.version !== expectedVersion) {
      setExpectedVersion(tx.version);
    }
  }, [tx?.version, expectedVersion]);

  const loadPreview = useCallback(
    async (txId: string, cat: string, signal?: AbortSignal) => {
      const gen = insightsStore.getGeneration();
      setPreviewLoading(true);
      setError("");
      try {
        const res = await insightsApi.rulePreview(token, { transaction_id: txId, category: cat }, signal);
        if (signal?.aborted || !insightsStore.isCurrent(gen)) return;
        setPreview(res);
        setPreviewLoading(false);
      } catch (err) {
        if (signal?.aborted) return;
        if (insightsStore.handleError(err, gen)) return;
        setPreview(null);
        setPreviewLoading(false);
        setError(isApiError(err) ? err.message : "Could not load rule preview.");
      }
    },
    [token],
  );

  useEffect(() => {
    if (!open || !tx || !makeRule || !category) {
      setPreview(null);
      return;
    }
    const ctrl = new AbortController();
    void loadPreview(tx.id, category, ctrl.signal);
    return () => ctrl.abort();
  }, [open, tx, makeRule, category, loadPreview]);

  const submit = async (withRule: boolean) => {
    if (!tx) return;
    if (!category) {
      setError("Select a category.");
      return;
    }
    if (withRule && !preview) {
      setError("Wait for the rule preview before saving.");
      return;
    }

    const gen = insightsStore.getGeneration();
    setBusy(true);
    setError("");
    setNotice("");
    setRuleConflict(null);

    try {
      const res = await insightsApi.setCategory(token, tx.id, {
        category,
        rule: withRule,
        expected_version: expectedVersion,
        ...(withRule && preview ? { preview: preview.preview } : {}),
      });
      if (!insightsStore.isCurrent(gen)) return;
      await onSaved(
        `Category saved · ${res.review_total} left to review`,
        "ins-review",
      );
      onClose();
    } catch (err) {
      if (insightsStore.handleError(err, gen)) return;
      if (isApiError(err) && err.status === 409) {
        if (err.code === "preview_changed") {
          setNotice("Matching transactions changed since preview. Review the updated preview below.");
          await loadPreview(tx.id, category);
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
          setNotice("This transaction changed elsewhere. Reloaded the latest version; your category choice is kept.");
          await onReloadNeeded();
        } else {
          setError(err.message);
        }
      } else {
        setError(isApiError(err) ? err.message : "Could not save category.");
      }
    } finally {
      if (insightsStore.isCurrent(gen)) setBusy(false);
    }
  };

  return (
    <Dialog open={open && Boolean(tx)} title="Choose category" onClose={onClose}>
      {tx ? (
        <form
          className="ins-form"
          onSubmit={(e) => {
            e.preventDefault();
            void submit(makeRule);
          }}
        >
          <div>
            <strong>{hide ? MASK : tx.merchant}</strong>
            <p className="quiet small">
              {formatDayShort(tx.day)} · {formatMoney(tx.amount, tx.ccy, { signed: true, hide })}
            </p>
          </div>

          {notice ? (
            <div className="ins-box ins-warn" role="alert">
              {notice}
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
                    Contains “{preview.pattern}” → {category}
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
              disabled={busy || (makeRule && (!preview || previewLoading))}
            >
              {busy ? "Saving…" : makeRule ? "Save category and rule" : "Save category"}
            </button>
          </div>
        </form>
      ) : null}
    </Dialog>
  );
}
