// Possible duplicate resolution dialog (CONTRACT.md §2.3 #12).

import { useEffect, useRef, useState } from "react";
import { insightsApi, isApiError } from "../api";
import { formatDayShort } from "../dates";
import { formatMoney, MASK } from "../money";
import { insightsStore } from "../store";
import type { PersonalResponse, Tx } from "../types";
import { Dialog } from "../ui";

export function DuplicateCompareDialog({
  open,
  token,
  pair,
  hide,
  onClose,
  onReloadNeeded,
  onSaved,
}: {
  open: boolean;
  token: string;
  pair: { tx: Tx; original: Tx } | null;
  hide: boolean;
  onClose: () => void;
  onReloadNeeded: () => Promise<PersonalResponse | null | void>;
  onSaved: (message: string, focusId?: string, initiatedHash?: string) => Promise<void>;
}) {
  const openSeqRef = useRef(0);
  const wasOpenRef = useRef(false);

  // Freeze BOTH rows (IDs and opening versions) when opening so background refreshes never silently advance versions.
  const [openingPair, setOpeningPair] = useState<{ tx: Tx; original: Tx } | null>(null);
  const [conflictPair, setConflictPair] = useState<{ tx: Tx; original: Tx } | null | undefined>(undefined);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");

  useEffect(() => {
    if (!open) {
      if (wasOpenRef.current) {
        wasOpenRef.current = false;
        openSeqRef.current += 1;
      }
      return;
    }
    if (wasOpenRef.current || !pair) return;
    wasOpenRef.current = true;
    openSeqRef.current += 1;
    setOpeningPair(pair);
    setConflictPair(undefined);
    setBusy(false);
    setError("");
  }, [open, pair]);

  const missingOnRefresh = Boolean(open && openingPair && !pair);

  const resolve = async (resolution: "same" | "both") => {
    if (!openingPair || missingOnRefresh || conflictPair !== undefined) return;
    const gen = insightsStore.getGeneration();
    const submitSeq = openSeqRef.current;
    const initiatedHash = window.location.hash;
    setBusy(true);
    setError("");
    try {
      await insightsApi.resolveDuplicate(token, openingPair.tx.id, {
        resolution,
        expected_version: openingPair.tx.version,
        original_expected_version: openingPair.original.version,
      });
      if (!insightsStore.isCurrent(gen)) return;
      if (openSeqRef.current !== submitSeq || window.location.hash !== initiatedHash) {
        insightsStore.invalidateTodayCache(gen);
        void insightsStore.refreshSources();
        return;
      }
      await onSaved(
        resolution === "same" ? "Purchase matched" : "Both purchases counted",
        "ins-review",
        initiatedHash,
      );
      if (openSeqRef.current === submitSeq && insightsStore.isCurrent(gen)) onClose();
    } catch (err) {
      if (insightsStore.handleError(err, gen)) return;
      if (openSeqRef.current !== submitSeq || window.location.hash !== initiatedHash) return;
      if (isApiError(err) && err.status === 409 && err.code === "conflict") {
        try {
          const fresh = await onReloadNeeded();
          if (openSeqRef.current !== submitSeq || !insightsStore.isCurrent(gen)) return;
          const freshTx =
            fresh && "transactions" in fresh
              ? fresh.transactions.find((t) => t.id === openingPair.tx.id && t.duplicate_of === openingPair.original.id) ?? null
              : null;
          const freshOrig =
            fresh && "transactions" in fresh
              ? fresh.transactions.find((t) => t.id === openingPair.original.id) ?? null
              : null;
          if (freshTx && freshOrig) {
            setConflictPair({ tx: freshTx, original: freshOrig });
            setError(
              `One of these entries changed (versions ${openingPair.tx.version}/${openingPair.original.version} → ${freshTx.version}/${freshOrig.version}). Review and confirm before retrying.`,
            );
          } else {
            setConflictPair(null);
            setError("One of these entries was already resolved or removed.");
          }
        } catch {
          if (openSeqRef.current !== submitSeq || !insightsStore.isCurrent(gen)) return;
          setConflictPair(null);
          setError("One of these entries changed and the latest list could not be loaded.");
        }
      } else {
        setError(isApiError(err) ? err.message : "Could not resolve duplicate.");
      }
    } finally {
      if (openSeqRef.current === submitSeq && insightsStore.isCurrent(gen)) setBusy(false);
    }
  };

  return (
    <Dialog open={open && Boolean(openingPair)} title="Possible duplicate" onClose={onClose}>
      {openingPair ? (
        <div className="ins-form">
          <p>These entries count once until you decide.</p>

          {missingOnRefresh ? (
            <div className="ins-box ins-warn" role="alert">
              This duplicate pair is no longer present in the loaded month.
            </div>
          ) : null}

          {[openingPair.original, openingPair.tx].map((entry) => (
            <div key={entry.id} className="ins-box">
              <div className="ins-between">
                <div>
                  <strong>{hide ? MASK : entry.merchant}</strong>
                  <small>
                    {formatDayShort(entry.day)} · {entry.origin === "csv" ? "DBS CSV" : "Manual"}
                  </small>
                </div>
                <b className="num">{formatMoney(entry.amount, entry.ccy, { signed: true, hide })}</b>
              </div>
              {entry.note ? <p className="ins-space-sm">{hide ? MASK : entry.note}</p> : null}
            </div>
          ))}

          <p className="quiet small">
            Same purchase keeps the bank entry and your notes. Keep both counts each entry separately.
          </p>

          {error ? (
            <div className="ins-box ins-warn" role="alert">
              <p>{error}</p>
              {conflictPair ? (
                <div className="ins-actions ins-space-sm">
                  <button
                    type="button"
                    className="ins-btn ins-primary"
                    onClick={() => {
                      setOpeningPair(conflictPair);
                      setConflictPair(undefined);
                      setError("");
                    }}
                  >
                    Use latest versions (v{conflictPair.tx.version} / v{conflictPair.original.version})
                  </button>
                </div>
              ) : null}
            </div>
          ) : null}

          <div className="ins-actions ins-end">
            <button
              type="button"
              className="ins-btn"
              disabled={busy || missingOnRefresh || conflictPair !== undefined}
              onClick={() => void resolve("both")}
            >
              Keep both
            </button>
            <button
              type="button"
              className="ins-btn ins-primary"
              data-autofocus
              disabled={busy || missingOnRefresh || conflictPair !== undefined}
              onClick={() => void resolve("same")}
            >
              {busy ? "Saving…" : "Same purchase"}
            </button>
          </div>
        </div>
      ) : null}
    </Dialog>
  );
}
