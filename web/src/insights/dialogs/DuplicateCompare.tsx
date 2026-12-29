// Possible duplicate resolution dialog (CONTRACT.md §2.3 #12).

import { useEffect, useRef, useState } from "react";
import { insightsApi, isApiError } from "../api";
import { formatDayShort } from "../dates";
import { formatMoney, MASK } from "../money";
import { insightsStore } from "../store";
import type { Tx } from "../types";
import { Dialog } from "../ui";
import { findDuplicatePair, type LatestPersonal, type SaveOutcome } from "./outcome";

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
  onReloadNeeded: () => Promise<LatestPersonal>;
  onSaved: (message: string, outcome: SaveOutcome) => Promise<void>;
}) {
  const openSeqRef = useRef(0);
  const wasOpenRef = useRef(false);

  // Freeze BOTH rows (IDs and opening versions) when opening so background refreshes never silently advance versions.
  const [openingPair, setOpeningPair] = useState<{ tx: Tx; original: Tx } | null>(null);
  const [conflictPair, setConflictPair] = useState<{ tx: Tx; original: Tx } | "gone" | "failed" | null>(null);
  const [busy, setBusy] = useState<false | "loading" | "saving">(false);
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
    setConflictPair(null);
    setBusy(false);
    setError("");
  }, [open, pair]);

  useEffect(
    () => () => {
      openSeqRef.current += 1;
    },
    [],
  );

  const missingOnRefresh = Boolean(open && openingPair && !pair);

  /** Read both rows again after a conflict. A failed read is not a resolved pair: it blocks saving and offers Retry. */
  const loadLatest = async (base: { tx: Tx; original: Tx }, submitSeq: number, gen: number) => {
    const latest = await onReloadNeeded();
    if (openSeqRef.current !== submitSeq || !insightsStore.isCurrent(gen)) return;
    if (latest.status === "failed") {
      setConflictPair("failed");
      setError("One of these entries changed, and the latest versions could not be loaded.");
      return;
    }
    const fresh = findDuplicatePair(latest.data, base.tx.id);
    if (fresh && fresh.original.id === base.original.id) {
      setConflictPair(fresh);
      setError(
        `One of these entries changed (versions ${base.tx.version}/${base.original.version} → ${fresh.tx.version}/${fresh.original.version}). Review and confirm before retrying.`,
      );
    } else {
      setConflictPair("gone");
      setError("One of these entries was already resolved or removed.");
    }
  };

  const retryLatest = async () => {
    if (!openingPair) return;
    const submitSeq = openSeqRef.current;
    const gen = insightsStore.getGeneration();
    setBusy("loading");
    await loadLatest(openingPair, submitSeq, gen);
    if (openSeqRef.current === submitSeq && insightsStore.isCurrent(gen)) setBusy(false);
  };

  const resolve = async (resolution: "same" | "both") => {
    if (!openingPair || missingOnRefresh || conflictPair !== null) return;
    const gen = insightsStore.getGeneration();
    const submitSeq = openSeqRef.current;
    const initiatedHash = window.location.hash;
    setBusy("saving");
    setError("");
    try {
      await insightsApi.resolveDuplicate(token, openingPair.tx.id, {
        resolution,
        expected_version: openingPair.tx.version,
        original_expected_version: openingPair.original.version,
      });
      if (!insightsStore.isCurrent(gen)) return;
      if (openSeqRef.current !== submitSeq || window.location.hash !== initiatedHash) {
        insightsStore.noteLateWrite(gen);
        return;
      }
      await onSaved(
        resolution === "same" ? "Purchase matched" : "Both purchases counted",
        { focusId: "ins-review", initiatedHash, isActive: () => openSeqRef.current === submitSeq },
      );
      if (openSeqRef.current === submitSeq && insightsStore.isCurrent(gen)) onClose();
    } catch (err) {
      if (insightsStore.handleError(err, gen)) return;
      if (openSeqRef.current !== submitSeq || window.location.hash !== initiatedHash) return;
      if (isApiError(err) && err.status === 409 && err.code === "conflict") {
        await loadLatest(openingPair, submitSeq, gen);
      } else {
        setError(isApiError(err) ? err.message : "Could not resolve duplicate.");
      }
    } finally {
      if (openSeqRef.current === submitSeq && insightsStore.isCurrent(gen)) setBusy(false);
    }
  };

  return (
    <Dialog open={open && Boolean(openingPair)} title="Possible duplicate" saving={busy === "saving"} onClose={onClose}>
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
              {conflictPair !== null && typeof conflictPair === "object" ? (
                <div className="ins-actions ins-space-sm">
                  <button
                    type="button"
                    className="ins-btn ins-primary"
                    onClick={() => {
                      setOpeningPair(conflictPair);
                      setConflictPair(null);
                      setError("");
                    }}
                  >
                    Use latest versions (v{conflictPair.tx.version} / v{conflictPair.original.version})
                  </button>
                </div>
              ) : conflictPair === "failed" ? (
                <div className="ins-actions ins-space-sm">
                  <button type="button" className="ins-btn" disabled={busy !== false} onClick={() => void retryLatest()}>
                    {busy ? "Loading…" : "Retry"}
                  </button>
                </div>
              ) : null}
            </div>
          ) : null}

          <div className="ins-actions ins-end">
            <button
              type="button"
              className="ins-btn"
              disabled={busy !== false || missingOnRefresh || conflictPair !== null}
              onClick={() => void resolve("both")}
            >
              Keep both
            </button>
            <button
              type="button"
              className="ins-btn ins-primary"
              data-autofocus
              disabled={busy !== false || missingOnRefresh || conflictPair !== null}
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
