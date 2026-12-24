import type { AuditRecord, Device } from "./api";
import { ago, dayAndTime, time, timeWithSeconds } from "./format";
import { describeCommand, findCapability } from "./model";

interface Row {
  seq: number;
  at: number;
  what: string;
  outcome: "sent" | "failed" | "waiting" | "refused";
  note: string;
}

/** One row per request: the audit log has a record for the ask and one for how it ended. */
function rows(device: Device, records: AuditRecord[]): Row[] {
  const outcomes = new Map<number, AuditRecord>();
  for (const record of records) {
    if (record.command !== null) outcomes.set(record.command, record);
  }
  const result: Row[] = [];
  for (const record of records) {
    const endpoint = device.endpoints.find((e) => e.number === record.target.endpoint);
    const what = describeCommand(findCapability(endpoint, record.target.capability), record.detail);
    if (record.kind === "action_requested") {
      const end = outcomes.get(record.seq);
      result.push({
        seq: record.seq,
        at: record.at,
        what,
        outcome: !end ? "waiting" : end.kind === "action_succeeded" ? "sent" : "failed",
        note: !end
          ? "No answer from the device"
          : end.kind === "action_expired"
            ? "Expired before delivery"
            : end.detail,
      });
    } else if (record.kind === "action_denied" || record.kind === "action_rejected") {
      result.push({
        seq: record.seq,
        at: record.at,
        what: record.kind === "action_denied" ? what : "Command",
        outcome: "refused",
        note: record.kind === "action_denied" ? "Not permitted" : record.detail,
      });
    }
  }
  return result.slice(0, 6);
}

const OUTCOME_LABEL: Record<Row["outcome"], string> = {
  // "Sent", not "done": the infrared frame left the remote. Nothing more is known.
  sent: "Sent",
  failed: "Failed",
  waiting: "Waiting",
  refused: "Refused",
};

export function Activity({
  device,
  records,
  failed,
  loadedAt,
  now,
}: {
  device: Device;
  records: AuditRecord[] | undefined;
  failed: boolean;
  /** When the audit log was last fetched, tracked separately from telemetry. */
  loadedAt: number | undefined;
  now: number;
}) {
  const list = records ? rows(device, records) : [];
  const stale = failed && records !== undefined;
  return (
    <section className={`panel activity${stale ? " paused-audit" : ""}`} aria-labelledby="activity-title">
      <header className="panel-head">
        <div>
          <h2 id="activity-title">Recent commands</h2>
          <p className="quiet figures">
            The last six from the audit log, independent of time range.
            {!failed && loadedAt !== undefined && ` Checked ${ago(loadedAt, now)}.`}
          </p>
        </div>
      </header>
      {stale && (
        <p className="paused small figures activity-status" role="status">
          Command log paused · updated {loadedAt ? timeWithSeconds(loadedAt) : "earlier"} · retrying
        </p>
      )}
      {records === undefined && !failed && (
        <div aria-hidden="true">
          <div className="skeleton skeleton-line" />
          <div className="skeleton skeleton-line" style={{ width: "70%" }} />
        </div>
      )}
      {records === undefined && failed && (
        <p className="paused small" role="status">
          Command log unavailable · retrying
        </p>
      )}
      {records !== undefined && list.length === 0 && <p className="quiet">No commands yet.</p>}
      {list.length > 0 && (
        <ol className="events">
          {list.map((row) => (
            <li key={row.seq} className="event">
              <span className={`event-outcome event-${row.outcome}`}>{OUTCOME_LABEL[row.outcome]}</span>
              <span className="event-what">
                {row.what}
                {row.note && row.outcome !== "sent" && <span className="quiet"> {row.note}</span>}
              </span>
              <time className="event-time figures" dateTime={new Date(row.at).toISOString()} title={dayAndTime(row.at)}>
                {now - row.at >= 24 * 3_600_000 ? dayAndTime(row.at) : `${time(row.at)} · ${ago(row.at, now)}`}
              </time>
            </li>
          ))}
        </ol>
      )}
    </section>
  );
}
