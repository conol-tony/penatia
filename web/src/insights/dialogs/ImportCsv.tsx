// CSV import preview and confirmation dialog (CONTRACT.md §2.3 #14 & #15).

import { useEffect, useState } from "react";
import { insightsApi, isApiError } from "../api";
import { formatDayRange, formatDayShort } from "../dates";
import { formatMoney, MASK } from "../money";
import { insightsStore } from "../store";
import type { Day, ImportPreview } from "../types";
import { Dialog, StatusPill } from "../ui";

export function ImportCsvDialog({
  open,
  token,
  accounts,
  todayLocal,
  hide,
  onClose,
  onImported,
}: {
  open: boolean;
  token: string;
  accounts: readonly string[];
  todayLocal: Day;
  hide: boolean;
  onClose: () => void;
  onImported: (message: string) => Promise<void>;
}) {
  const [account, setAccount] = useState(accounts[0] ?? "dbs-savings");
  const [includePeriod, setIncludePeriod] = useState(true);
  const [periodFrom, setPeriodFrom] = useState("");
  const [periodTo, setPeriodTo] = useState("");
  const [fileName, setFileName] = useState("");
  const [csvBytes, setCsvBytes] = useState<Uint8Array | null>(null);
  const [preview, setPreview] = useState<ImportPreview | null>(null);
  const [unknownLayout, setUnknownLayout] = useState<{ found: string[]; required: string[] } | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");

  useEffect(() => {
    if (!open) return;
    setAccount(accounts[0] ?? "dbs-savings");
    setIncludePeriod(true);
    setPeriodFrom("");
    setPeriodTo("");
    setFileName("");
    setCsvBytes(null);
    setPreview(null);
    setUnknownLayout(null);
    setBusy(false);
    setError("");
    setNotice("");
  }, [open, accounts]);

  const handleFileChange = async (file: File | null) => {
    setPreview(null);
    setUnknownLayout(null);
    setError("");
    setNotice("");
    if (!file) {
      setFileName("");
      setCsvBytes(null);
      return;
    }
    setFileName(file.name);
    const buf = await file.arrayBuffer();
    setCsvBytes(new Uint8Array(buf));
  };

  const runPreview = async () => {
    if (!csvBytes || !fileName) {
      setError("Choose a CSV file first.");
      return;
    }
    const cleanAccount = account.trim();
    if (!/^[a-z0-9-]{1,40}$/.test(cleanAccount)) {
      setError("Account alias must be 1–40 lowercase letters, digits or hyphens.");
      return;
    }
    if (includePeriod) {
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
    setBusy(true);
    setError("");
    setNotice("");
    setUnknownLayout(null);

    try {
      const res = await insightsApi.previewImport(
        token,
        {
          account: cleanAccount,
          name: fileName,
          ...(includePeriod ? { period_from: periodFrom, period_to: periodTo } : {}),
        },
        csvBytes,
      );
      if (!insightsStore.isCurrent(gen)) return;
      setPreview(res);
    } catch (err) {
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
      if (insightsStore.isCurrent(gen)) setBusy(false);
    }
  };

  const confirmImport = async () => {
    if (!preview || !csvBytes) return;
    const gen = insightsStore.getGeneration();
    setBusy(true);
    setError("");
    setNotice("");

    try {
      const res = await insightsApi.confirmImport(
        token,
        {
          account: preview.account,
          name: preview.file_name,
          ...(preview.period ? { period_from: preview.period.from, period_to: preview.period.to } : {}),
          sha256: preview.sha256,
          preview: preview.preview,
        },
        csvBytes,
      );
      if (!insightsStore.isCurrent(gen)) return;
      const summary =
        res.warning === "rejected_rows"
          ? `${res.rows_new} ${res.rows_new === 1 ? "row" : "rows"} imported · ${res.rows_rejected} rejected — statement period was not recorded because a row could not be read.`
          : `${res.rows_new} ${res.rows_new === 1 ? "transaction" : "transactions"} imported`;
      await onImported(summary);
      onClose();
    } catch (err) {
      if (insightsStore.handleError(err, gen)) return;
      if (isApiError(err) && err.status === 409) {
        if (err.code === "preview_changed") {
          setNotice("Ledger rules or rows changed since preview. Review the updated preview below.");
          await runPreview();
        } else if (err.code === "already_imported") {
          setError("This CSV file has already been imported for this account.");
        } else {
          setError(err.message);
        }
      } else {
        setError(isApiError(err) ? err.message : "Could not import CSV.");
      }
    } finally {
      if (insightsStore.isCurrent(gen)) setBusy(false);
    }
  };

  return (
    <Dialog
      open={open}
      title={unknownLayout ? "Format not recognised" : preview ? "Check before importing" : "Import CSV"}
      wide={Boolean(preview)}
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
              onClick={() => {
                setUnknownLayout(null);
                setPreview(null);
              }}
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
            <strong>{preview.file_name}</strong> · {preview.rows} rows · {preview.new} new · {preview.duplicate}{" "}
            duplicates · {preview.rejected} rejected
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

          <div className="ins-table-region" tabIndex={0} role="region" aria-label="CSV import preview">
            <table className="ins-table ins-fold" aria-label="CSV import preview">
              <thead>
                <tr>
                  <th scope="col">Result</th>
                  <th scope="col">Date</th>
                  <th scope="col">Merchant</th>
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
                      {item.category ? <small>{item.category}</small> : null}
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
              disabled={busy}
              onClick={() => {
                setPreview(null);
                setError("");
                setNotice("");
              }}
            >
              Back
            </button>
            <button type="button" className="ins-btn" disabled={busy} onClick={onClose}>
              Cancel
            </button>
            <button
              type="button"
              className="ins-btn ins-primary"
              data-autofocus
              disabled={busy}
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
          className="ins-form"
          onSubmit={(e) => {
            e.preventDefault();
            void runPreview();
          }}
        >
          <p className="quiet small">
            Choose a DBS CSV export to preview. Nothing is saved until you confirm.
          </p>

          <label className="ins-field">
            <span>CSV file</span>
            <input
              type="file"
              name="csvFile"
              accept=".csv,text/csv"
              data-autofocus
              onChange={(e) => void handleFileChange(e.target.files?.[0] ?? null)}
            />
          </label>

          <label className="ins-field">
            <span>Account alias</span>
            <input
              name="account"
              value={account}
              list="ins-import-accounts"
              maxLength={40}
              required
              onChange={(e) => setAccount(e.target.value)}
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
              onChange={(e) => setIncludePeriod(e.target.checked)}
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
                  onChange={(e) => setPeriodFrom(e.target.value)}
                />
              </label>
              <label className="ins-field">
                <span>Period to</span>
                <input
                  type="date"
                  name="period_to"
                  max={todayLocal}
                  value={periodTo}
                  onChange={(e) => setPeriodTo(e.target.value)}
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
            <button type="button" className="ins-btn" onClick={onClose} disabled={busy}>
              Cancel
            </button>
            <button type="submit" className="ins-btn ins-primary" disabled={busy || !csvBytes}>
              {busy ? "Checking…" : "Preview import"}
            </button>
          </div>
        </form>
      )}
    </Dialog>
  );
}
