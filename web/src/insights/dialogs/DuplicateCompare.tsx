// Possible duplicate resolution dialog (CONTRACT.md §2.3 #12).

import { useState } from "react";
import { insightsApi, isApiError } from "../api";
import { formatDayShort } from "../dates";
import { formatMoney, MASK } from "../money";
import { insightsStore } from "../store";
import type { Tx } from "../types";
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
  onReloadNeeded: () => Promise<void>;
  onSaved: (message: string, focusId?: string) => Promise<void>;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");

  const resolve = async (resolution: "same" | "both") => {
    if (!pair) return;
    const gen = insightsStore.getGeneration();
    setBusy(true);
    setError("");
    try {
      await insightsApi.resolveDuplicate(token, pair.tx.id, {
        resolution,
        expected_version: pair.tx.version,
        original_expected_version: pair.original.version,
      });
      if (!insightsStore.isCurrent(gen)) return;
      await onSaved(
        resolution === "same" ? "Purchase matched" : "Both purchases counted",
        "ins-review",
      );
      onClose();
    } catch (err) {
      if (insightsStore.handleError(err, gen)) return;
      if (isApiError(err) && err.status === 409 && err.code === "conflict") {
        setError("One of these entries changed or was already resolved. Reloaded the latest list.");
        await onReloadNeeded();
      } else {
        setError(isApiError(err) ? err.message : "Could not resolve duplicate.");
      }
    } finally {
      if (insightsStore.isCurrent(gen)) setBusy(false);
    }
  };

  return (
    <Dialog open={open && Boolean(pair)} title="Possible duplicate" onClose={onClose}>
      {pair ? (
        <div className="ins-form">
          <p>These entries count once until you decide.</p>

          {[pair.original, pair.tx].map((entry) => (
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
            <p className="ins-err" role="alert">
              × {error}
            </p>
          ) : null}

          <div className="ins-actions ins-end">
            <button type="button" className="ins-btn" disabled={busy} onClick={() => void resolve("both")}>
              Keep both
            </button>
            <button
              type="button"
              className="ins-btn ins-primary"
              data-autofocus
              disabled={busy}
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
