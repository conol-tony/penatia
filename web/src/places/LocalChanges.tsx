import { useEffect, useState } from "react";
import { api, ApiError, type Device } from "../api";
import { describeEvent, formatLocationProblem, type LocationEvent } from "../locations";
import { auditLocationsHash } from "./routes";
import { formatAuditTime, PlaceIcon, StatusBadge } from "./ui";

export function LocalChanges({
  token,
  placePath,
  devices,
  refreshKey,
  onUnauthorized,
  onAuditForbidden,
}: {
  token: string;
  placePath: string;
  devices: readonly Device[];
  refreshKey: number;
  onUnauthorized: () => void;
  onAuditForbidden: () => void;
}) {
  const [events, setEvents] = useState<LocationEvent[] | undefined>(undefined);
  const [error, setError] = useState<string>("");

  useEffect(() => {
    const controller = new AbortController();
    setEvents(undefined);
    setError("");
    api
      .locationAuditPage(token, { limit: 4, place: placePath }, controller.signal)
      .then((res) => {
        if (!controller.signal.aborted) setEvents(res.events);
      })
      .catch((e) => {
        if (controller.signal.aborted) return;
        if (e instanceof ApiError && e.status === 401) onUnauthorized();
        else if (e instanceof ApiError && e.status === 403) onAuditForbidden();
        else {
          setError(
            formatLocationProblem(
              e instanceof ApiError
                ? { status: e.status, code: e.code, message: e.message, details: e.details }
                : { status: 0, message: e instanceof Error ? e.message : "Could not load changes." },
            ),
          );
        }
      });
    return () => controller.abort();
  }, [token, placePath, refreshKey, onUnauthorized, onAuditForbidden]);

  return (
    <section className="panel plc-local-changes">
      <header className="panel-head">
        <div>
          <h2>Changes here</h2>
          <p className="quiet">Recent location activity</p>
        </div>
        <a className="plc-link" href={auditLocationsHash()}>
          View audit
          <PlaceIcon name="arrow" size={14} />
        </a>
      </header>
      {error ? (
        <p className="plc-err" role="alert">
          {error}
        </p>
      ) : events === undefined ? (
        <p className="quiet small">Loading recent changes…</p>
      ) : events.length === 0 ? (
        <p className="quiet small">No recent changes recorded.</p>
      ) : (
        <ul className="location-list">
          {events.map((event) => (
            <li className="location-row" key={event.seq}>
              <div>
                <p>
                  <strong>{describeEvent(event, devices as Device[])}</strong>
                </p>
                <p className="quiet small">
                  {event.principal} ·{" "}
                  <time dateTime={new Date(event.at).toISOString()}>{formatAuditTime(event.at)}</time>
                </p>
              </div>
              {event.revision === null ? (
                <StatusBadge tone="crit" label="Denied" />
              ) : (
                <span className="plc-count">Revision {event.revision}</span>
              )}
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}
