// Update manual balance dialog (CONTRACT.md §2.3 #17).

import { useEffect, useRef, useState } from "react";
import { insightsApi, isApiError } from "../api";
import { formatDayShort } from "../dates";
import { formatMoney, parseUserMoneyInput } from "../money";
import { insightsStore } from "../store";
import type { Day, WealthResponse } from "../types";
import { Dialog } from "../ui";
import type { SaveOutcome } from "./outcome";

type ManualHoldingOption = WealthResponse["manual_holdings"][number];

export function UpdateBalanceDialog({
  open,
  token,
  manualHoldings,
  initialHoldingId,
  todayLocal,
  hide,
  onClose,
  onSaved,
}: {
  open: boolean;
  token: string;
  manualHoldings: readonly ManualHoldingOption[];
  initialHoldingId: string;
  todayLocal: Day;
  hide: boolean;
  onClose: () => void;
  onSaved: (holdingId: string, message: string, outcome: SaveOutcome) => Promise<void>;
}) {
  const [holdingId, setHoldingId] = useState(initialHoldingId);
  const [amount, setAmount] = useState("");
  const [day, setDay] = useState(todayLocal);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const openSeqRef = useRef(0);
  const wasOpenRef = useRef(false);

  // Initialize form state ONLY on open transition; background refreshes of manualHoldings never reset drafts.
  useEffect(() => {
    if (!open) {
      if (wasOpenRef.current) {
        wasOpenRef.current = false;
        openSeqRef.current += 1;
      }
      return;
    }
    if (wasOpenRef.current) return;
    wasOpenRef.current = true;
    openSeqRef.current += 1;
    const validId = manualHoldings.some((h) => h.holding_id === initialHoldingId)
      ? initialHoldingId
      : manualHoldings[0]?.holding_id ?? "";
    setHoldingId(validId);
    setAmount("");
    setDay(todayLocal);
    setBusy(false);
    setError("");
  }, [open, initialHoldingId, manualHoldings, todayLocal]);

  useEffect(
    () => () => {
      openSeqRef.current += 1;
    },
    [],
  );

  const selected = manualHoldings.find((h) => h.holding_id === holdingId) ?? null;

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!selected) return;
    setError("");

    const parsedAmount = parseUserMoneyInput(amount, { allowZero: true, maxMajor: 99_999_999n });
    if (!parsedAmount) {
      setError("Enter zero or a positive balance up to 99,999,999 with at most two decimals.");
      return;
    }
    if (!day || day < selected.min_day || day > todayLocal) {
      setError(`Choose a date between ${formatDayShort(selected.min_day)} and ${formatDayShort(todayLocal)}.`);
      return;
    }

    const gen = insightsStore.getGeneration();
    const submitSeq = openSeqRef.current;
    const initiatedHash = window.location.hash;
    setBusy(true);
    try {
      await insightsApi.setManualBalance(token, {
        holding_id: selected.holding_id,
        amount: parsedAmount,
        day,
      });
      if (!insightsStore.isCurrent(gen)) return;
      if (openSeqRef.current !== submitSeq || window.location.hash !== initiatedHash) {
        insightsStore.noteLateWrite(gen);
        return;
      }
      await onSaved(selected.holding_id, `${selected.name} saved for ${formatDayShort(day)}`, {
        initiatedHash,
        isActive: () => openSeqRef.current === submitSeq,
      });
      if (openSeqRef.current === submitSeq && insightsStore.isCurrent(gen)) onClose();
    } catch (err) {
      if (insightsStore.handleError(err, gen)) return;
      if (openSeqRef.current !== submitSeq || window.location.hash !== initiatedHash) return;
      setError(isApiError(err) ? err.message : "Could not save balance.");
    } finally {
      if (openSeqRef.current === submitSeq && insightsStore.isCurrent(gen)) setBusy(false);
    }
  };

  return (
    <Dialog open={open && manualHoldings.length > 0} title="Update a balance" saving={busy} onClose={onClose}>
      {selected ? (
        <form className="ins-form" onSubmit={handleSubmit}>
          <label className="ins-field">
            <span>Account</span>
            <select
              name="holding_id"
              value={holdingId}
              onChange={(e) => {
                setHoldingId(e.target.value);
                setError("");
              }}
            >
              {manualHoldings.map((h) => (
                <option key={h.holding_id} value={h.holding_id}>
                  {h.name} · {h.ccy}
                </option>
              ))}
            </select>
          </label>

          <label className="ins-field">
            <span>Balance in {selected.ccy}</span>
            <input
              name="amount"
              inputMode="decimal"
              required
              data-autofocus
              placeholder="0.00"
              value={amount}
              onChange={(e) => setAmount(e.target.value)}
            />
          </label>

          <label className="ins-field">
            <span>Effective date</span>
            <input
              name="day"
              type="date"
              required
              min={selected.min_day}
              max={todayLocal}
              value={day}
              onChange={(e) => setDay(e.target.value)}
            />
          </label>

          <p className="quiet small">
            {selected.latest
              ? `Latest entry · ${formatMoney(selected.latest.amount, selected.ccy, { hide })} on ${formatDayShort(selected.latest.day)}`
              : "No balance entered yet."}
          </p>
          <p className="quiet small">
            Changes apply from this date up to the next entry. An entry on the same date replaces that day’s value.
          </p>

          {error ? (
            <p className="ins-err" role="alert">
              × {error}
            </p>
          ) : null}

          <div className="ins-actions ins-end">
            <button type="button" className="ins-btn" onClick={onClose} disabled={busy}>
              Cancel
            </button>
            <button type="submit" className="ins-btn ins-primary" disabled={busy}>
              {busy ? "Saving…" : "Save balance"}
            </button>
          </div>
        </form>
      ) : null}
    </Dialog>
  );
}
