// Set manual market price dialog (CONTRACT.md §2.3 #18 & §3.3).

import { useEffect, useRef, useState } from "react";
import { insightsApi, isApiError } from "../api";
import { formatDayShort } from "../dates";
import { formatUnitPrice, parseUserPriceInput } from "../money";
import { insightsStore } from "../store";
import type { Day, Holding } from "../types";
import { Dialog } from "../ui";
import type { SaveOutcome } from "./outcome";

export function SetPriceDialog({
  open,
  token,
  holding,
  todayLocal,
  hide,
  onClose,
  onSaved,
}: {
  open: boolean;
  token: string;
  holding: Holding | null;
  todayLocal: Day;
  hide: boolean;
  onClose: () => void;
  onSaved: (holdingId: string, message: string, outcome: SaveOutcome) => Promise<void>;
}) {
  const [price, setPrice] = useState("");
  const [day, setDay] = useState(todayLocal);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const openSeqRef = useRef(0);
  const wasOpenKeyRef = useRef("");

  useEffect(() => {
    if (!open || !holding) {
      if (wasOpenKeyRef.current) {
        wasOpenKeyRef.current = "";
        openSeqRef.current += 1;
      }
      return;
    }
    if (wasOpenKeyRef.current === holding.id) return;
    wasOpenKeyRef.current = holding.id;
    openSeqRef.current += 1;
    setPrice("");
    setDay(todayLocal);
    setBusy(false);
    setError("");
  }, [open, holding?.id, todayLocal]);

  useEffect(
    () => () => {
      openSeqRef.current += 1;
    },
    [],
  );

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!holding) return;
    setError("");

    const parsedPrice = parseUserPriceInput(price);
    if (!parsedPrice) {
      setError("Enter a positive price up to 99,999,999 with at most eight decimal places.");
      return;
    }
    if (!day || day < holding.opened_on || day > todayLocal) {
      setError(`Choose a date between ${formatDayShort(holding.opened_on)} and ${formatDayShort(todayLocal)}.`);
      return;
    }

    const gen = insightsStore.getGeneration();
    const submitSeq = openSeqRef.current;
    const initiatedHash = window.location.hash;
    setBusy(true);
    try {
      await insightsApi.setManualPrice(token, {
        holding_id: holding.id,
        price: parsedPrice,
        day,
      });
      if (!insightsStore.isCurrent(gen)) return;
      if (openSeqRef.current !== submitSeq || window.location.hash !== initiatedHash) {
        insightsStore.noteLateWrite(gen);
        return;
      }
      await onSaved(holding.id, `${holding.name} price saved for ${formatDayShort(day)}`, {
        initiatedHash,
        isActive: () => openSeqRef.current === submitSeq,
      });
      if (openSeqRef.current === submitSeq && insightsStore.isCurrent(gen)) onClose();
    } catch (err) {
      if (insightsStore.handleError(err, gen)) return;
      if (openSeqRef.current !== submitSeq || window.location.hash !== initiatedHash) return;
      setError(isApiError(err) ? err.message : "Could not save price.");
    } finally {
      if (openSeqRef.current === submitSeq && insightsStore.isCurrent(gen)) setBusy(false);
    }
  };

  return (
    <Dialog open={open && Boolean(holding)} title="Set price" saving={busy} onClose={onClose}>
      {holding ? (
        <form className="ins-form" onSubmit={handleSubmit}>
          <div>
            <strong>{holding.name}</strong>
            <p className="quiet small">
              Currency: {holding.ccy}
              {holding.price_source && holding.price_day
                ? ` · Current source: ${holding.price_source} (${formatDayShort(holding.price_day)})`
                : holding.last_good
                  ? ` · Last good price: ${formatUnitPrice(holding.last_good.unit_price, holding.ccy, hide)} on ${formatDayShort(holding.last_good.day)}`
                  : " · No current price"}
            </p>
          </div>

          <label className="ins-field">
            <span>Unit price ({holding.ccy})</span>
            <input
              name="price"
              inputMode="decimal"
              required
              data-autofocus
              placeholder="0.00"
              value={price}
              onChange={(e) => setPrice(e.target.value)}
            />
          </label>

          <label className="ins-field">
            <span>Price date</span>
            <input
              name="day"
              type="date"
              required
              min={holding.opened_on}
              max={todayLocal}
              value={day}
              onChange={(e) => setDay(e.target.value)}
            />
          </label>

          <p className="quiet small">
            A manual price applies to every holding with this symbol and currency and wins over a fetched price on the
            same day.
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
              {busy ? "Saving…" : "Save price"}
            </button>
          </div>
        </form>
      ) : null}
    </Dialog>
  );
}
