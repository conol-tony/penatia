// CSV bank statement import dialog: file + account + optional period -> preview -> confirm (CONTRACT.md §2.3 #14 & #15).

import { useEffect, useRef, useState } from "react";
import { insightsApi, isApiError } from "../api";
import { formatDayInOffset, formatDayRange, formatDayShort, formatMonthYear } from "../dates";
import { formatMoney, MASK } from "../money";
import { insightsStore } from "../store";
import type { Day, ImportPreview, TxFlow } from "../types";
import { Dialog, StatusPill } from "../ui";
import type { SaveOutcome } from "./outcome";

function flowDisplayLabel(flow: TxFlow | null): string {
  if (!flow) return "—";
  if (flow === "spend") return "Purchase";
  if (flow === "refund") return "Refund";
  if (flow === "income") return "Income";
  if (flow === "transfer") return "Transfer · excluded";
  return "Work · excluded";
}

/** The exact bytes and query a preview was made from; a confirmation may only send these. */
interface BoundInput {
  bytes: Uint8Array;
  query: {
    account: string;
    name: string;
    period_from?: string;
    period_to?: string;
  };
}

interface BoundPreview extends BoundInput {
  data: ImportPreview;
}

export function ImportCsvDialog({
  open,
  token,
  accounts,
  todayLocal,
  offsetMinutes,
  hide,
  onClose,
  onImported,
}: {
  open: boolean;
  token: string;
  accounts: readonly string[];
  todayLocal: Day;
  offsetMinutes: number;
  hide: boolean;
  onClose: () => void;
  onImported: (message: string, rejectedRowsWarning: boolean, outcome: SaveOutcome) => Promise<void>;
}) {
  const openSeqRef = useRef(0);
  const wasOpenRef = useRef(false);
  const previewSeqRef = useRef(0);
  const previewAbortRef = useRef<AbortController | null>(null);
  const fileSeqRef = useRef(0);
  const formRef = useRef<HTMLFormElement | null>(null);
  const confirmRef = useRef<HTMLButtonElement | null>(null);

  // Start blank when no real account alias exists (never hardcode fixture aliases in production!).
  const [account, setAccount] = useState(accounts[0] ?? "");
  const [includePeriod, setIncludePeriod] = useState(true);
  const [periodFrom, setPeriodFrom] = useState("");
  const [periodTo, setPeriodTo] = useState("");
  // Name and bytes are one value: a name can never travel with another file's bytes.
  const [selection, setSelection] = useState<{ name: string; bytes: Uint8Array } | null>(null);
  const [readingName, setReadingName] = useState<string | null>(null);
  const [boundPreview, setBoundPreview] = useState<BoundPreview | null>(null);
  const [unknownLayout, setUnknownLayout] = useState<{ found: string[]; required: string[] } | null>(null);
  const [busy, setBusy] = useState<false | "loading" | "saving">(false);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");

  // Initialize draft ONLY on open transition; background refreshes of `accounts` never reset active forms.
  useEffect(() => {
    if (!open) {
      if (wasOpenRef.current) {
        wasOpenRef.current = false;
        openSeqRef.current += 1;
        previewSeqRef.current += 1;
        fileSeqRef.current += 1;
        previewAbortRef.current?.abort();
      }
      return;
    }
    if (wasOpenRef.current) return;
    wasOpenRef.current = true;
    openSeqRef.current += 1;
    previewSeqRef.current += 1;
    setAccount(accounts[0] ?? "");
    setIncludePeriod(true);
    setPeriodFrom("");
    setPeriodTo("");
    fileSeqRef.current += 1;
    setSelection(null);
    setReadingName(null);
    setBoundPreview(null);
    setUnknownLayout(null);
    setBusy(false);
    setError("");
    setNotice("");
  }, [open, accounts]);

  useEffect(
    () => () => {
      openSeqRef.current += 1;
      previewSeqRef.current += 1;
      fileSeqRef.current += 1;
      previewAbortRef.current?.abort();
    },
    [],
  );

  // The dialog swaps between form and preview; keep keyboard focus inside whichever is shown.
  const previewShown = boundPreview !== null;
  const hadPreviewRef = useRef(false);
  useEffect(() => {
    if (open && previewShown) confirmRef.current?.focus({ preventScroll: true });
    else if (open && hadPreviewRef.current) formRef.current?.querySelector("input")?.focus({ preventScroll: true });
    hadPreviewRef.current = previewShown;
  }, [open, previewShown]);

  /** Any edit drops results that belong to the earlier inputs, including a preview still in flight. */
  const discardPreview = () => {
    previewSeqRef.current += 1;
    previewAbortRef.current?.abort();
    previewAbortRef.current = null;
    setBoundPreview(null);
    setUnknownLayout(null);
    setBusy(false);
    setError("");
    setNotice("");
  };

  const handleFileChange = async (file: File | null) => {
    const fileSeq = ++fileSeqRef.current;
    discardPreview();
    setSelection(null);
    setReadingName(file ? file.name : null);
    if (!file) return;
    try {
      const buf = await file.arrayBuffer();
      if (fileSeqRef.current !== fileSeq) return;
      setSelection({ name: file.name, bytes: new Uint8Array(buf) });
    } catch {
      if (fileSeqRef.current !== fileSeq) return;
      setError(`${file.name} could not be read. Choose the file again.`);
    }
    setReadingName(null);
  };

  const runPreview = async (override?: BoundInput & { preserveNotice?: boolean }) => {
    const bytes = override?.bytes ?? selection?.bytes;
    const query =
      override?.query ??
      (() => {
        const cleanAccount = account.trim();
        return {
          account: cleanAccount,
          name: selection?.name ?? "",
          ...(includePeriod ? { period_from: periodFrom, period_to: periodTo } : {}),
        };
      })();

    if (!bytes || !query.name) {
      setError("Choose a CSV file first.");
      return;
    }
    if (!/^[a-z0-9-]{1,40}$/.test(query.account)) {
      setError("Account alias must be 1–40 lowercase letters, digits or hyphens.");
      return;
    }
    if (!override && includePeriod) {
      if (!periodFrom || !periodTo) {
        setError("Enter both statement start and end dates, or switch to rows only.");
        return;
      }
      if (periodTo < periodFrom) {
        setError("Statement end date must be on or after the start date.");
        return;
      }
    }

    const gen = insightsStore.getGeneration();
    const submitSeq = openSeqRef.current;
    const pSeq = ++previewSeqRef.current;
    const initiatedHash = window.location.hash;
    // Invalidate any prior preview before re-previewing so a failed reload can never confirm obsolete state.
    setBoundPreview(null);
    setBusy("loading");
    setError("");
    if (!override?.preserveNotice) setNotice("");
    setUnknownLayout(null);
    previewAbortRef.current?.abort();
    const ctrl = new AbortController();
    previewAbortRef.current = ctrl;

    try {
      const res = await insightsApi.previewImport(token, query, bytes, ctrl.signal);
      if (!insightsStore.isCurrent(gen) || openSeqRef.current !== submitSeq || previewSeqRef.current !== pSeq) return;
      if (window.location.hash !== initiatedHash) return;
      setBoundPreview({ bytes, query, data: res });
    } catch (err) {
      if (openSeqRef.current !== submitSeq || previewSeqRef.current !== pSeq) return;
      if (insightsStore.handleError(err, gen)) return;
      if (isApiError(err) && err.status === 422 && err.code === "unknown_layout") {
        const found = Array.isArray(err.details?.columns_found)
          ? (err.details.columns_found as unknown[]).map(String)
          : [];
        const required = Array.isArray(err.details?.columns_required)
          ? (err.details.columns_required as unknown[]).map(String)
          : [];
        setUnknownLayout({ found, required });
      } else {
        setError(isApiError(err) ? err.message : "Could not preview CSV file.");
      }
    } finally {
      if (openSeqRef.current === submitSeq && previewSeqRef.current === pSeq && insightsStore.isCurrent(gen)) {
        setBusy(false);
      }
    }
  };

  const confirmImport = async () => {
    if (!boundPreview) return;
    const snap = boundPreview;
    const gen = insightsStore.getGeneration();
    const submitSeq = openSeqRef.current;
    const initiatedHash = window.location.hash;
    setBusy("saving");
    setError("");
    setNotice("");

    try {
      const res = await insightsApi.confirmImport(
        token,
        {
          account: snap.query.account,
          name: snap.query.name,
          ...(snap.query.period_from && snap.query.period_to
            ? { period_from: snap.query.period_from, period_to: snap.query.period_to }
            : {}),
          sha256: snap.data.sha256,
          preview: snap.data.preview,
        },
        snap.bytes,
      );
      if (!insightsStore.isCurrent(gen)) return;
      if (openSeqRef.current !== submitSeq || window.location.hash !== initiatedHash) {
        insightsStore.noteLateWrite(gen);
        return;
      }
      const summary =
        res.warning === "rejected_rows"
          ? `${res.rows_new} ${res.rows_new === 1 ? "row" : "rows"} imported · ${res.rows_rejected} rejected — statement period was not recorded because a row could not be read.`
          : `${res.rows_new} ${res.rows_new === 1 ? "transaction" : "transactions"} imported`;
      await onImported(summary, res.warning === "rejected_rows", {
        initiatedHash,
        isActive: () => openSeqRef.current === submitSeq,
        focusId: "ins-transactions",
      });
      if (openSeqRef.current === submitSeq && insightsStore.isCurrent(gen)) onClose();
    } catch (err) {
      if (insightsStore.handleError(err, gen)) return;
      if (openSeqRef.current !== submitSeq || window.location.hash !== initiatedHash) return;
      if (isApiError(err) && err.status === 409) {
        if (err.code === "preview_changed") {
          setNotice("Ledger rules or rows changed since preview. Review the updated preview below before confirming.");
          // Invalidate old confirmation and re-preview using the exact immutable bytes and query.
          await runPreview({ bytes: snap.bytes, query: snap.query, preserveNotice: true });
        } else if (err.code === "already_imported") {
          const atMs = typeof err.details?.imported_at === "number" ? err.details.imported_at : null;
          setError(
            atMs
              ? `This CSV file was already imported for this account on ${formatDayShort(formatDayInOffset(atMs, offsetMinutes))}.`
              : "This CSV file has already been imported for this account.",
          );
        } else {
          setError(err.message);
        }
      } else {
        setError(isApiError(err) ? err.message : "Could not import CSV.");
      }
    } finally {
      if (openSeqRef.current === submitSeq && insightsStore.isCurrent(gen)) setBusy(false);
    }
  };

  const preview = boundPreview?.data ?? null;

  return (
    <Dialog
      open={open}
      title={unknownLayout ? "Format not recognised" : preview ? "Check before importing" : "Import CSV"}
      wide={Boolean(preview)}
      saving={busy === "saving"}
      onClose={onClose}
    >
      {unknownLayout ? (
        <div className="ins-form">
          <StatusPill tone="crit">No rows imported</StatusPill>
          <p>
            Found columns: <strong>{unknownLayout.found.join(", ") || "none"}</strong>.
          </p>
          <p className="quiet small">
            Required columns: {unknownLayout.required.join(", ")}.
          </p>
          <div className="ins-actions ins-end">
            <button
              type="button"
              className="ins-btn"
              data-autofocus
              onClick={() => void handleFileChange(null)}
            >
              Choose another file
            </button>
          </div>
        </div>
      ) : preview ? (
        <div className="ins-form">
          {notice ? (
            <div className="ins-box ins-warn" role="alert">
              {notice}
            </div>
          ) : null}

          <p>
            <strong>{preview.file_name}</strong> → Account <strong>{preview.account}</strong> · {preview.rows} rows ·{" "}
            {preview.new} new · {preview.duplicate} duplicates · {preview.rejected} rejected
          </p>

          {preview.warning === "rejected_rows" ? (
            <div className="ins-box ins-warn" role="alert">
              <StatusPill tone="warn">
                Statement period will not be recorded because {preview.rejected}{" "}
                {preview.rejected === 1 ? "row could" : "rows could"} not be read.
              </StatusPill>
            </div>
          ) : preview.period && preview.period_certified ? (
            <p className="quiet small">
              Verified statement period: {formatDayRange(preview.period.from, preview.period.to)}.
            </p>
          ) : (
            <p className="quiet small">Rows only · no statement coverage period will be certified.</p>
          )}

          {preview.coverage_after.length > 0 ? (
            <p className="quiet small">
              Resulting coverage:{" "}
              {preview.coverage_after
                .map((c) => `${formatMonthYear(c.month)} through ${c.through ? formatDayShort(c.through) : "not certified"}`)
                .join(" · ")}
            </p>
          ) : null}

          <div className="ins-table-region" tabIndex={0} role="region" aria-label="CSV import preview">
            <table className="ins-table ins-fold" aria-label="CSV import preview">
              <thead>
                <tr>
                  <th scope="col">Result</th>
                  <th scope="col">Date</th>
                  <th scope="col">Merchant</th>
                  <th scope="col">Flow &amp; rule</th>
                  <th scope="col">Amount</th>
                </tr>
              </thead>
              <tbody>
                {preview.items.map((item) => (
                  <tr key={item.line}>
                    <td>
                      {item.result === "new" ? (
                        <StatusPill tone="ok">New</StatusPill>
                      ) : item.result === "new_manual_match" ? (
                        <StatusPill tone="warn">New · manual match</StatusPill>
                      ) : item.result === "duplicate" ? (
                        <StatusPill tone="info">Duplicate</StatusPill>
                      ) : (
                        <StatusPill tone="crit">Rejected</StatusPill>
                      )}
                    </td>
                    <td className="nowrap">{item.day ? formatDayShort(item.day) : "—"}</td>
                    <td>
                      {item.result === "rejected"
                        ? item.reason || "Invalid row"
                        : hide
                          ? MASK
                          : item.merchant ?? "—"}
                      {item.manual_match ? (
                        <small>Matches manual entry #{item.manual_match}</small>
                      ) : null}
                    </td>
                    <td>
                      {item.result === "rejected" ? (
                        "—"
                      ) : (
                        <>
                          <span>
                            {flowDisplayLabel(item.flow)}
                            {item.category ? ` · ${item.category}` : ""}
                          </span>
                          {item.rule ? (
                            <small>Rule: {hide ? MASK : `contains “${item.rule.pattern}”`}</small>
                          ) : null}
                        </>
                      )}
                    </td>
                    <td className="num">
                      {item.amount !== null ? formatMoney(item.amount, "SGD", { signed: true, hide }) : "—"}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>

          {error ? (
            <p className="ins-err" role="alert">
              × {error}
            </p>
          ) : null}

          <div className="ins-actions ins-end">
            <button
              type="button"
              className="ins-btn"
              disabled={busy !== false}
              onClick={() => {
                setBoundPreview(null);
                setError("");
                setNotice("");
              }}
            >
              Back
            </button>
            <button type="button" className="ins-btn" disabled={busy !== false} onClick={onClose}>
              Cancel
            </button>
            <button
              type="button"
              className="ins-btn ins-primary"
              ref={confirmRef}
              disabled={busy !== false}
              onClick={() => void confirmImport()}
            >
              {busy
                ? "Importing…"
                : preview.new > 0
                  ? `Import ${preview.new} new ${preview.new === 1 ? "row" : "rows"}`
                  : "Confirm import"}
            </button>
          </div>
        </div>
      ) : (
        <form
          ref={formRef}
          className="ins-form"
          onSubmit={(e) => {
            e.preventDefault();
            void runPreview();
          }}
        >
          {notice ? (
            <div className="ins-box ins-warn" role="alert">
              {notice}
            </div>
          ) : null}

          <label className="ins-field">
            <span>CSV file</span>
            <input
              type="file"
              name="csvFile"
              accept=".csv,text/csv"
              data-autofocus
              // Without this, picking the same file again (after a failed read, or edited on disk) sends no change.
              onClick={(e) => {
                e.currentTarget.value = "";
              }}
              onChange={(e) => void handleFileChange(e.target.files?.[0] ?? null)}
            />
            <small className="quiet" role="status">
              {readingName ? `Reading ${readingName}…` : selection ? `Selected file · ${selection.name}` : ""}
            </small>
          </label>

          <label className="ins-field">
            <span>Account alias</span>
            <input
              name="account"
              list="ins-import-accounts"
              required
              pattern={"[a-z0-9\\-]{1,40}"}
              placeholder="e.g. bank-savings"
              value={account}
              onChange={(e) => {
                discardPreview();
                setAccount(e.target.value);
              }}
            />
            <datalist id="ins-import-accounts">
              {accounts.map((a) => (
                <option key={a} value={a} />
              ))}
            </datalist>
          </label>

          <label className="ins-check">
            <input
              type="checkbox"
              checked={includePeriod}
              onChange={(e) => {
                discardPreview();
                setIncludePeriod(e.target.checked);
              }}
            />
            <span>Certify statement period (uncheck for rows only)</span>
          </label>

          {includePeriod ? (
            <div className="ins-pair ins-pair-keep">
              <label className="ins-field">
                <span>Period from</span>
                <input
                  type="date"
                  name="period_from"
                  max={todayLocal}
                  value={periodFrom}
                  onChange={(e) => {
                    discardPreview();
                    setPeriodFrom(e.target.value);
                  }}
                />
              </label>
              <label className="ins-field">
                <span>Period to</span>
                <input
                  type="date"
                  name="period_to"
                  max={todayLocal}
                  value={periodTo}
                  onChange={(e) => {
                    discardPreview();
                    setPeriodTo(e.target.value);
                  }}
                />
              </label>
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
            <button type="submit" className="ins-btn ins-primary" disabled={busy !== false || !selection}>
              {busy ? "Checking…" : "Preview import"}
            </button>
          </div>
        </form>
      )}
    </Dialog>
  );
}
