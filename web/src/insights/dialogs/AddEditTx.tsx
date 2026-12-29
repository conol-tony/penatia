// Add / Edit manual or bank transaction dialog (CONTRACT.md §2.3 Ledger writes #9 & #10).

import { useEffect, useRef, useState } from "react";
import { insightsApi, isApiError } from "../api";
import { formatDayShort } from "../dates";
import { formatMoney, MASK, parseMoneyCents, parseUserMoneyInput } from "../money";
import { insightsStore } from "../store";
import type { Day, Tx, TxFlow } from "../types";
import { Dialog } from "../ui";
import { findTransaction, type LatestPersonal, type SaveOutcome } from "./outcome";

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

function describeTxChanges(before: Tx, after: Tx, hide: boolean): string[] {
  const diffs: string[] = [];
  if (before.flow !== after.flow) diffs.push(`flow: ${before.flow} → ${after.flow}`);
  if (before.category !== after.category) {
    diffs.push(`category: ${before.category ?? "Uncategorised"} → ${after.category ?? "Uncategorised"}`);
  }
  if (before.note !== after.note) {
    diffs.push(hide ? "note changed (hidden)" : `note: “${before.note || "(empty)"}” → “${after.note || "(empty)"}”`);
  }
  if (before.merchant !== after.merchant) {
    diffs.push(hide ? "merchant changed (hidden)" : `merchant: ${before.merchant} → ${after.merchant}`);
  }
  if (before.amount !== after.amount) {
    diffs.push(
      `amount: ${formatMoney(before.amount, before.ccy, { hide })} → ${formatMoney(after.amount, after.ccy, { hide })}`,
    );
  }
  if (before.day !== after.day) {
    diffs.push(`date: ${formatDayShort(before.day)} → ${formatDayShort(after.day)}`);
  }
  if (diffs.length === 0) diffs.push(`version ${before.version} → ${after.version}`);
  return diffs;
}

interface DirtyFlags {
  merchant: boolean;
  flow: boolean;
  category: boolean;
  amount: boolean;
  day: boolean;
  note: boolean;
}

const CLEAN_DIRTY: DirtyFlags = {
  merchant: false,
  flow: false,
  category: false,
  amount: false,
  day: false,
  note: false,
};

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
  onReloadNeeded: () => Promise<LatestPersonal>;
  onSaved: (message: string, outcome: SaveOutcome) => Promise<void>;
}) {
  // Fresh client_id per dialog opening, reused on retry (TASK-20.md §3).
  const clientIdRef = useRef<string>("");
  const openSeqRef = useRef(0);
  const wasOpenRef = useRef(false);

  // Frozen opening snapshot: never silently adopts refreshed versions or turns Edit into Add!
  const [mode, setMode] = useState<"add" | "edit">("add");
  const [openingTx, setOpeningTx] = useState<Tx | null>(null);
  const [expectedVersion, setExpectedVersion] = useState<number>(1);
  const [dirty, setDirty] = useState<DirtyFlags>(CLEAN_DIRTY);

  // Explicit opt-in for replacing hidden stored merchant/note while Hide amounts is active.
  const [replaceMerchant, setReplaceMerchant] = useState(false);
  const [replaceNote, setReplaceNote] = useState(false);

  const [merchant, setMerchant] = useState("");
  const [flow, setFlow] = useState<TxFlow>("spend");
  const [category, setCategory] = useState("");
  const [amount, setAmount] = useState("");
  const [day, setDay] = useState(defaultDay);
  const [account, setAccount] = useState("");
  const [note, setNote] = useState("");
  const [busy, setBusy] = useState<false | "loading" | "saving">(false);
  const [error, setError] = useState("");
  const [flowError, setFlowError] = useState("");
  const [conflictState, setConflictState] = useState<{
    message: string;
    latest: Tx | null;
    changes: string[];
    loadFailed: boolean;
  } | null>(null);

  // Initialize form state ONLY on open transition; background refreshes never mutate drafts or expectedVersion.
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
    clientIdRef.current = generateClientId();

    const nextMode: "add" | "edit" = tx ? "edit" : "add";
    setMode(nextMode);
    setOpeningTx(tx);
    setExpectedVersion(tx?.version ?? 1);
    setDirty(CLEAN_DIRTY);
    setReplaceMerchant(false);
    setReplaceNote(false);
    setMerchant(tx ? (hide ? "" : tx.merchant) : "");
    setFlow(tx?.flow ?? "spend");
    setCategory(tx?.category ?? "");
    setAmount(initialAmountStr(tx, hide));
    setDay(tx?.day ?? defaultDay);
    setAccount(tx?.account ?? accounts[0] ?? "");
    setNote(tx ? (hide ? "" : tx.note) : "");
    setError("");
    setFlowError("");
    setConflictState(null);
    setBusy(false);
  }, [open, tx, defaultDay, accounts, hide]);

  // If Hide amounts is toggled ON while dialog is open, scrub untouched stored text from inputs immediately.
  useEffect(() => {
    if (!open || !hide || mode !== "edit") return;
    if (!dirty.note) {
      setNote("");
      setReplaceNote(false);
    }
    if (!dirty.merchant) {
      setMerchant("");
      setReplaceMerchant(false);
    }
    if (!dirty.amount) {
      setAmount("");
    }
  }, [open, hide, mode, dirty.note, dirty.merchant, dirty.amount]);

  useEffect(
    () => () => {
      openSeqRef.current += 1;
    },
    [],
  );

  const isEdit = mode === "edit";
  const isManual = !isEdit || openingTx?.origin === "manual";
  const rowMissingOnRefresh = isEdit && openingTx !== null && tx === null;
  const categoryDisabled = flow !== "spend" && flow !== "refund";
  const noteConcealed = isEdit && hide && Boolean(openingTx?.note) && !replaceNote;
  const merchantConcealed = isEdit && isManual && hide && Boolean(openingTx?.merchant) && !replaceMerchant;

  /** Read the row again after a conflict. A failed read keeps the draft, blocks saving and offers Retry. */
  const loadLatest = async (base: Tx, submitSeq: number, gen: number) => {
    const latest = await onReloadNeeded();
    if (openSeqRef.current !== submitSeq || !insightsStore.isCurrent(gen)) return;
    if (latest.status === "failed") {
      setConflictState({
        message: "This transaction changed elsewhere, and the latest version could not be loaded. Your draft is kept.",
        latest: null,
        changes: [],
        loadFailed: true,
      });
      return;
    }
    const row = findTransaction(latest.data, base.id);
    setConflictState(
      row
        ? {
            message: `This transaction changed elsewhere (version ${base.version} → ${row.version}). Your draft is kept.`,
            latest: row,
            changes: describeTxChanges(base, row, hide),
            loadFailed: false,
          }
        : {
            message: "This transaction changed elsewhere and is no longer in the loaded month.",
            latest: null,
            changes: [],
            loadFailed: false,
          },
    );
  };

  const retryLatest = async () => {
    if (!openingTx) return;
    const submitSeq = openSeqRef.current;
    const gen = insightsStore.getGeneration();
    setBusy("loading");
    await loadLatest(openingTx, submitSeq, gen);
    if (openSeqRef.current === submitSeq && insightsStore.isCurrent(gen)) setBusy(false);
  };

  const reconcileConflict = () => {
    if (!conflictState?.latest) return;
    const latest = conflictState.latest;
    setOpeningTx(latest);
    setExpectedVersion(latest.version);
    // Keep user's explicitly edited fields; adopt latest values for fields the user did NOT edit.
    if (!dirty.flow) setFlow(latest.flow);
    if (!dirty.category) setCategory(latest.category ?? "");
    if (!dirty.note) setNote(hide ? "" : latest.note);
    if (!dirty.merchant) setMerchant(hide ? "" : latest.merchant);
    if (!dirty.amount) setAmount(initialAmountStr(latest, hide));
    if (!dirty.day) setDay(latest.day);
    setConflictState(null);
    setError("");
  };

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    setError("");
    setFlowError("");

    if (rowMissingOnRefresh) {
      setError("This transaction is no longer present in the loaded month and cannot be updated.");
      return;
    }
    if (conflictState) {
      setError("Review the changes above and confirm updating the latest version before saving.");
      return;
    }

    const gen = insightsStore.getGeneration();
    const submitSeq = openSeqRef.current;
    const initiatedHash = window.location.hash;

    if (!isEdit) {
      const trimmedNote = note.trim();
      if (trimmedNote.length > 200) {
        setError("Note must be at most 200 characters.");
        return;
      }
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

      setBusy("saving");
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
        if (openSeqRef.current !== submitSeq || window.location.hash !== initiatedHash) {
          insightsStore.noteLateWrite(gen);
          return;
        }
        await onSaved(
          res.possible_duplicate ? "Possible duplicate · counted once" : "Transaction added",
          {
            focusId: res.possible_duplicate ? "ins-review" : "ins-transactions",
            initiatedHash,
            targetMonth: res.tx?.day?.slice(0, 7) ?? day.slice(0, 7),
            isActive: () => openSeqRef.current === submitSeq,
          },
        );
        if (openSeqRef.current === submitSeq && insightsStore.isCurrent(gen)) onClose();
      } catch (err) {
        if (insightsStore.handleError(err, gen)) return;
        if (openSeqRef.current !== submitSeq || window.location.hash !== initiatedHash) return;
        if (isApiError(err)) {
          if (err.code === "invalid_transition") setFlowError(err.message);
          else setError(err.message);
        } else {
          setError("Could not save transaction.");
        }
      } finally {
        if (openSeqRef.current === submitSeq && insightsStore.isCurrent(gen)) setBusy(false);
      }
      return;
    }

    // Edit existing transaction (PATCH) — validate and send ONLY explicitly edited fields!
    if (!openingTx) return;
    const body: {
      expected_version: number;
      flow?: TxFlow;
      category?: string | null;
      note?: string;
      merchant?: string;
      amount?: string;
      day?: Day;
    } = { expected_version: expectedVersion };

    if (dirty.flow && flow !== openingTx.flow) {
      body.flow = flow;
    }
    const nextCat = categoryDisabled ? null : category || null;
    if ((dirty.category || (dirty.flow && categoryDisabled)) && nextCat !== openingTx.category) {
      body.category = nextCat;
    }
    if (dirty.note) {
      const trimmedNote = note.trim();
      if (trimmedNote.length > 200) {
        setError("Note must be at most 200 characters.");
        return;
      }
      if (trimmedNote !== openingTx.note) {
        body.note = trimmedNote;
      }
    }

    if (isManual) {
      if (dirty.merchant) {
        const trimmedMerchant = merchant.trim();
        if (!trimmedMerchant || trimmedMerchant.length > 80) {
          setError("Enter a merchant name (1–80 characters).");
          return;
        }
        if (trimmedMerchant !== openingTx.merchant) body.merchant = trimmedMerchant;
      }
      if (dirty.amount && !(hide && amount.trim() === "")) {
        const parsedAmount = parseUserMoneyInput(amount, { allowZero: false, maxMajor: 9_999_999n });
        if (!parsedAmount) {
          setError("Enter a positive amount up to 9,999,999 with at most two decimals.");
          return;
        }
        const prevCents = parseMoneyCents(openingTx.amount);
        const absPrev = prevCents !== null ? (prevCents < 0n ? -prevCents : prevCents) : null;
        if (parseMoneyCents(parsedAmount) !== absPrev) body.amount = parsedAmount;
      }
      if (dirty.day) {
        if (!day || day > todayLocal) {
          setError(`Choose a date on or before ${formatDayShort(todayLocal)}.`);
          return;
        }
        if (day !== openingTx.day) body.day = day;
      }
    }

    setBusy("saving");
    try {
      const res = await insightsApi.patchTransaction(token, openingTx.id, body);
      if (!insightsStore.isCurrent(gen)) return;
      if (openSeqRef.current !== submitSeq || window.location.hash !== initiatedHash) {
        insightsStore.noteLateWrite(gen);
        return;
      }
      await onSaved(
        res.possible_duplicate ? "Possible duplicate · counted once" : "Transaction updated",
        {
          focusId: res.possible_duplicate ? "ins-review" : "ins-transactions",
          initiatedHash,
          targetMonth: res.tx?.day?.slice(0, 7),
          isActive: () => openSeqRef.current === submitSeq,
        },
      );
      if (openSeqRef.current === submitSeq && insightsStore.isCurrent(gen)) onClose();
    } catch (err) {
      if (insightsStore.handleError(err, gen)) return;
      if (openSeqRef.current !== submitSeq || window.location.hash !== initiatedHash) return;
      if (isApiError(err)) {
        if (err.status === 409 && err.code === "conflict") {
          await loadLatest(openingTx, submitSeq, gen);
        } else if (err.status === 422 && err.code === "invalid_transition") {
          setFlowError(err.message);
        } else {
          setError(err.message);
        }
      } else {
        setError("Could not update transaction.");
      }
    } finally {
      if (openSeqRef.current === submitSeq && insightsStore.isCurrent(gen)) setBusy(false);
    }
  };

  return (
    <Dialog open={open} title={isEdit ? "Edit transaction" : "Add transaction"} saving={busy === "saving"} onClose={onClose}>
      <form className="ins-form" onSubmit={handleSubmit}>
        {rowMissingOnRefresh ? (
          <div className="ins-box ins-warn" role="alert">
            This transaction is no longer present in the loaded month. Close this dialog or reload the month before editing.
          </div>
        ) : null}

        {conflictState ? (
          <div className="ins-box ins-warn" role="alert">
            <p>{conflictState.message}</p>
            {conflictState.changes.length > 0 ? (
              <p className="quiet small ins-space-sm">Changed: {conflictState.changes.join(" · ")}</p>
            ) : null}
            {conflictState.latest ? (
              <div className="ins-actions ins-space-sm">
                <button type="button" className="ins-btn ins-primary" onClick={reconcileConflict}>
                  Apply my draft to latest (v{conflictState.latest.version})
                </button>
              </div>
            ) : conflictState.loadFailed ? (
              <div className="ins-actions ins-space-sm">
                <button type="button" className="ins-btn" disabled={busy !== false} onClick={() => void retryLatest()}>
                  {busy ? "Loading…" : "Retry"}
                </button>
              </div>
            ) : null}
          </div>
        ) : null}

        {isManual ? (
          <label className="ins-field">
            <span>Merchant</span>
            {merchantConcealed ? (
              <div className="ins-between ins-box">
                <span className="quiet small">Saved merchant hidden while amounts are hidden</span>
                <button
                  type="button"
                  className="ins-link"
                  onClick={() => {
                    setReplaceMerchant(true);
                    setMerchant("");
                    setDirty((d) => ({ ...d, merchant: true }));
                  }}
                >
                  Replace merchant
                </button>
              </div>
            ) : (
              <>
                <input
                  name="merchant"
                  maxLength={80}
                  list={hide ? undefined : "ins-recent-merchants"}
                  required={!merchantConcealed}
                  data-autofocus
                  placeholder={hide ? "Enter replacement merchant" : ""}
                  value={merchant}
                  onChange={(e) => {
                    setMerchant(e.target.value);
                    setDirty((d) => ({ ...d, merchant: true }));
                  }}
                />
                {!hide ? (
                  <datalist id="ins-recent-merchants">
                    {merchantsRecent.map((m) => (
                      <option key={m} value={m} />
                    ))}
                  </datalist>
                ) : null}
              </>
            )}
          </label>
        ) : openingTx ? (
          <div className="ins-box">
            <strong>{hide ? MASK : openingTx.merchant}</strong>
            <p className="quiet small">
              {formatDayShort(openingTx.day)} · {formatMoney(openingTx.amount, openingTx.ccy, { signed: true, hide })} · DBS CSV
            </p>
          </div>
        ) : null}

        <div className="ins-pair ins-pair-keep">
          <label className="ins-field">
            <span>Flow</span>
            <select
              name="flow"
              value={flow}
              aria-invalid={flowError ? "true" : undefined}
              onChange={(e) => {
                setFlow(e.target.value as TxFlow);
                setDirty((d) => ({ ...d, flow: true }));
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
              onChange={(e) => {
                setCategory(e.target.value);
                setDirty((d) => ({ ...d, category: true }));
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
        </div>

        {isManual ? (
          <>
            <label className="ins-field">
              <span>Amount, SGD</span>
              <input
                name="amount"
                inputMode="decimal"
                placeholder={isEdit && hide ? "Keep hidden amount" : "0.00"}
                required={!(isEdit && hide)}
                value={amount}
                onChange={(e) => {
                  setAmount(e.target.value);
                  setDirty((d) => ({ ...d, amount: true }));
                }}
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
                onChange={(e) => {
                  setDay(e.target.value);
                  setDirty((d) => ({ ...d, day: true }));
                }}
              />
            </label>
            {!isEdit && accounts.length > 0 ? (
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
          {noteConcealed ? (
            <div className="ins-between ins-box">
              <span className="quiet small">Saved note hidden while amounts are hidden</span>
              <button
                type="button"
                className="ins-link"
                onClick={() => {
                  setReplaceNote(true);
                  setNote("");
                  setDirty((d) => ({ ...d, note: true }));
                }}
              >
                Replace note
              </button>
            </div>
          ) : (
            <input
              name="note"
              maxLength={dirty.note || !isEdit ? 200 : undefined}
              value={note}
              placeholder={hide ? "Enter replacement note" : ""}
              onChange={(e) => {
                setNote(e.target.value);
                setDirty((d) => ({ ...d, note: true }));
              }}
            />
          )}
        </label>

        <p className="quiet small">
          {isManual
            ? "Manual entries remain provisional until matched to a bank row. Enter a positive amount; choose Refund for a credit."
            : "DBS CSV · Posted amount, merchant and date are fixed."}
          {openingTx?.category_source
            ? ` Category source · ${
                openingTx.category_source.by === "rule"
                  ? hide
                    ? "rule (hidden)"
                    : `contains “${openingTx.category_source.pattern}”`
                  : openingTx.category_source.by
              }.`
            : ""}
        </p>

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
            disabled={busy !== false || rowMissingOnRefresh || Boolean(conflictState)}
          >
            {busy ? "Saving…" : isEdit ? "Save changes" : "Save transaction"}
          </button>
        </div>
      </form>
    </Dialog>
  );
}
