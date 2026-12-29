// Add / Edit manual or bank transaction dialog (CONTRACT.md §2.3 Ledger writes #9 & #10).

import { useEffect, useRef, useState } from "react";
import { insightsApi, isApiError } from "../api";
import { formatDayShort } from "../dates";
import { formatMoney, MASK, parseMoneyCents, parseUserMoneyInput } from "../money";
import { insightsStore } from "../store";
import type { Day, Tx, TxFlow } from "../types";
import { Dialog } from "../ui";

const FLOW_OPTIONS: readonly { value: TxFlow; label: string }[] = [
  { value: "spend", label: "Purchase" },
  { value: "refund", label: "Refund" },
  { value: "income", label: "Income" },
  { value: "transfer", label: "Transfer" },
  { value: "work", label: "Work charge" },
];

function generateClientId(): string {
  if (typeof globalThis.crypto?.randomUUID === "function") {
    return globalThis.crypto.randomUUID();
  }
  const bytes = new Uint8Array(16);
  globalThis.crypto?.getRandomValues(bytes);
  bytes[6] = ((bytes[6] ?? 0) & 0x0f) | 0x40;
  bytes[8] = ((bytes[8] ?? 0) & 0x3f) | 0x80;
  const hex = Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

function initialAmountStr(tx: Tx | null, hide: boolean): string {
  if (!tx || hide) return "";
  const c = parseMoneyCents(tx.amount);
  if (c === null) return "";
  const abs = c < 0n ? -c : c;
  return `${(abs / 100n).toString()}.${(abs % 100n).toString().padStart(2, "0")}`;
}

export function AddEditTxDialog({
  open,
  token,
  tx,
  defaultDay,
  todayLocal,
  categoryOptions,
  merchantsRecent,
  accounts,
  hide,
  onClose,
  onReloadNeeded,
  onSaved,
}: {
  open: boolean;
  token: string;
  tx: Tx | null;
  defaultDay: Day;
  todayLocal: Day;
  categoryOptions: readonly string[];
  merchantsRecent: readonly string[];
  accounts: readonly string[];
  hide: boolean;
  onClose: () => void;
  onReloadNeeded: () => Promise<void>;
  onSaved: (message: string, focusId?: string) => Promise<void>;
}) {
  const isManual = !tx || tx.origin === "manual";
  // Fresh client_id per dialog opening, reused on retry (TASK-20.md §3).
  const clientIdRef = useRef<string>("");

  const [merchant, setMerchant] = useState("");
  const [flow, setFlow] = useState<TxFlow>("spend");
  const [category, setCategory] = useState("");
  const [amount, setAmount] = useState("");
  const [day, setDay] = useState(defaultDay);
  const [account, setAccount] = useState("");
  const [note, setNote] = useState("");
  const [expectedVersion, setExpectedVersion] = useState<number>(1);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [flowError, setFlowError] = useState("");
  const [conflictNote, setConflictNote] = useState("");

  // Reset form state only when the dialog opens or switches to a different transaction id.
  const prevOpenKeyRef = useRef<string>("");
  useEffect(() => {
    if (!open) {
      prevOpenKeyRef.current = "";
      return;
    }
    const key = tx ? `edit:${tx.id}` : "add";
    if (prevOpenKeyRef.current === key) {
      // Same transaction reloaded after conflict: update expectedVersion only, preserve user draft!
      if (tx && tx.version !== expectedVersion) {
        setExpectedVersion(tx.version);
      }
      return;
    }
    prevOpenKeyRef.current = key;
    clientIdRef.current = generateClientId();
    setMerchant(tx?.merchant ?? "");
    setFlow(tx?.flow ?? "spend");
    setCategory(tx?.category ?? "");
    setAmount(initialAmountStr(tx, hide));
    setDay(tx?.day ?? defaultDay);
    setAccount(tx?.account ?? accounts[0] ?? "personal");
    setNote(tx?.note ?? "");
    setExpectedVersion(tx?.version ?? 1);
    setError("");
    setFlowError("");
    setConflictNote("");
    setBusy(false);
  }, [open, tx, defaultDay, accounts, hide, expectedVersion]);

  const categoryDisabled = flow !== "spend" && flow !== "refund";

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    setError("");
    setFlowError("");
    setConflictNote("");

    const gen = insightsStore.getGeneration();
    const trimmedNote = note.trim();
    if (trimmedNote.length > 200) {
      setError("Note must be at most 200 characters.");
      return;
    }

    if (!tx) {
      const trimmedMerchant = merchant.trim();
      if (!trimmedMerchant || trimmedMerchant.length > 80) {
        setError("Enter a merchant name (1–80 characters).");
        return;
      }
      const parsedAmount = parseUserMoneyInput(amount, { allowZero: false, maxMajor: 9_999_999n });
      if (!parsedAmount) {
        setError("Enter a positive amount up to 9,999,999 with at most two decimals.");
        return;
      }
      if (!day || day > todayLocal) {
        setError(`Choose a date on or before ${formatDayShort(todayLocal)}.`);
        return;
      }

      setBusy(true);
      try {
        const res = await insightsApi.addTransaction(token, {
          client_id: clientIdRef.current,
          merchant: trimmedMerchant,
          amount: parsedAmount,
          day,
          flow,
          category: categoryDisabled ? null : category || null,
          note: trimmedNote,
          ...(account ? { account } : {}),
        });
        if (!insightsStore.isCurrent(gen)) return;
        await onSaved(
          res.possible_duplicate ? "Possible duplicate · counted once" : "Transaction added",
          res.possible_duplicate ? "ins-review" : "ins-transactions",
        );
        onClose();
      } catch (err) {
        if (insightsStore.handleError(err, gen)) return;
        if (isApiError(err)) {
          if (err.code === "invalid_transition") setFlowError(err.message);
          else setError(err.message);
        } else {
          setError("Could not save transaction.");
        }
      } finally {
        if (insightsStore.isCurrent(gen)) setBusy(false);
      }
      return;
    }

    // Edit existing transaction (PATCH)
    const body: {
      expected_version: number;
      flow?: TxFlow;
      category?: string | null;
      note?: string;
      merchant?: string;
      amount?: string;
      day?: Day;
    } = { expected_version: expectedVersion };

    if (flow !== tx.flow) body.flow = flow;
    const nextCat = categoryDisabled ? null : category || null;
    if (nextCat !== tx.category) body.category = nextCat;
    if (trimmedNote !== tx.note) body.note = trimmedNote;

    if (isManual) {
      const trimmedMerchant = merchant.trim();
      if (!trimmedMerchant || trimmedMerchant.length > 80) {
        setError("Enter a merchant name (1–80 characters).");
        return;
      }
      if (trimmedMerchant !== tx.merchant) body.merchant = trimmedMerchant;

      if (!(hide && amount.trim() === "")) {
        const parsedAmount = parseUserMoneyInput(amount, { allowZero: false, maxMajor: 9_999_999n });
        if (!parsedAmount) {
          setError("Enter a positive amount up to 9,999,999 with at most two decimals.");
          return;
        }
        const prevCents = parseMoneyCents(tx.amount);
        const absPrev = prevCents !== null ? (prevCents < 0n ? -prevCents : prevCents) : null;
        if (parseMoneyCents(parsedAmount) !== absPrev) body.amount = parsedAmount;
      }

      if (!day || day > todayLocal) {
        setError(`Choose a date on or before ${formatDayShort(todayLocal)}.`);
        return;
      }
      if (day !== tx.day) body.day = day;
    }

    setBusy(true);
    try {
      const res = await insightsApi.patchTransaction(token, tx.id, body);
      if (!insightsStore.isCurrent(gen)) return;
      await onSaved(
        res.possible_duplicate ? "Possible duplicate · counted once" : "Transaction updated",
        res.possible_duplicate ? "ins-review" : "ins-transactions",
      );
      onClose();
    } catch (err) {
      if (insightsStore.handleError(err, gen)) return;
      if (isApiError(err)) {
        if (err.status === 409 && err.code === "conflict") {
          setConflictNote(
            "This transaction changed elsewhere. The latest version has been loaded; your draft is kept so you can save again.",
          );
          await onReloadNeeded();
        } else if (err.status === 422 && err.code === "invalid_transition") {
          setFlowError(err.message);
        } else {
          setError(err.message);
        }
      } else {
        setError("Could not update transaction.");
      }
    } finally {
      if (insightsStore.isCurrent(gen)) setBusy(false);
    }
  };

  return (
    <Dialog open={open} title={tx ? "Edit transaction" : "Add transaction"} onClose={onClose}>
      <form className="ins-form" onSubmit={handleSubmit}>
        {conflictNote ? (
          <div className="ins-box ins-warn" role="alert">
            {conflictNote}
          </div>
        ) : null}

        {isManual ? (
          <label className="ins-field">
            <span>Merchant</span>
            <input
              name="merchant"
              maxLength={80}
              list="ins-recent-merchants"
              required
              data-autofocus
              value={merchant}
              onChange={(e) => setMerchant(e.target.value)}
            />
            <datalist id="ins-recent-merchants">
              {merchantsRecent.map((m) => (
                <option key={m} value={m} />
              ))}
            </datalist>
          </label>
        ) : (
          <div className="ins-box">
            <strong>{hide ? MASK : tx.merchant}</strong>
            <p className="quiet small">
              {formatDayShort(tx.day)} · {formatMoney(tx.amount, tx.ccy, { signed: true, hide })} · DBS CSV
            </p>
          </div>
        )}

        <div className="ins-pair ins-pair-keep">
          <label className="ins-field">
            <span>Flow</span>
            <select
              name="flow"
              value={flow}
              aria-invalid={flowError ? "true" : undefined}
              onChange={(e) => {
                setFlow(e.target.value as TxFlow);
                setFlowError("");
              }}
            >
              {FLOW_OPTIONS.map((opt) => (
                <option key={opt.value} value={opt.value}>
                  {opt.label}
                </option>
              ))}
            </select>
            {flowError ? (
              <span className="ins-err" role="alert">
                {flowError}
              </span>
            ) : null}
          </label>

          <label className="ins-field">
            <span>Category</span>
            <select
              name="category"
              disabled={categoryDisabled}
              value={categoryDisabled ? "" : category}
              onChange={(e) => setCategory(e.target.value)}
            >
              <option value="">Decide later</option>
              {categoryOptions.map((c) => (
                <option key={c} value={c}>
                  {c}
                </option>
              ))}
            </select>
          </label>
        </div>

        {isManual ? (
          <>
            <label className="ins-field">
              <span>Amount, SGD</span>
              <input
                name="amount"
                inputMode="decimal"
                placeholder={tx && hide ? "Keep hidden amount" : "0.00"}
                required={!(tx && hide)}
                value={amount}
                onChange={(e) => setAmount(e.target.value)}
              />
            </label>
            <label className="ins-field">
              <span>Date</span>
              <input
                type="date"
                name="day"
                required
                max={todayLocal}
                value={day}
                onChange={(e) => setDay(e.target.value)}
              />
            </label>
            {!tx && accounts.length > 0 ? (
              <label className="ins-field">
                <span>Account</span>
                <select name="account" value={account} onChange={(e) => setAccount(e.target.value)}>
                  {accounts.map((a) => (
                    <option key={a} value={a}>
                      {a}
                    </option>
                  ))}
                </select>
              </label>
            ) : null}
          </>
        ) : null}

        <label className="ins-field">
          <span>Note</span>
          <input
            name="note"
            maxLength={200}
            value={note}
            placeholder={hide && tx?.note ? MASK : ""}
            onChange={(e) => setNote(e.target.value)}
          />
        </label>

        <p className="quiet small">
          {isManual
            ? "Manual entries remain provisional until matched to a bank row. Enter a positive amount."
            : "DBS CSV · Posted amount, merchant and date are fixed."}
          {tx?.category_source
            ? ` Category source · ${
                tx.category_source.by === "rule"
                  ? `contains “${tx.category_source.pattern}”`
                  : tx.category_source.by
              }.`
            : ""}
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
            {busy ? "Saving…" : tx ? "Save changes" : "Save transaction"}
          </button>
        </div>
      </form>
    </Dialog>
  );
}
