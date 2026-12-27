import { createContext, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { api, ApiError, type Device } from "./api";
import { usePoll } from "./hooks";
import {
  describeEvent, locationIndex, type Catalog, type LocationChange, type LocationEvent, type LocationIndex, type Room, type Site,
} from "./locations";
import "./locations.css";

type Editor =
  | { op: "create_site" }
  | { op: "rename_site" | "delete_site" | "create_room"; site: Site }
  | { op: "rename_room" | "delete_room"; room: Room }
  | { op: "place"; device: Device };

interface LocationsState {
  catalog?: Catalog;
  index: LocationIndex;
  edit: (editor: Editor) => void;
  error: unknown;
  reload: () => void;
}

const Context = createContext<LocationsState | null>(null);
export function useLocations() {
  return useContext(Context)!;
}

function problem(error: unknown) {
  if (!(error instanceof ApiError)) return "Locations could not be loaded.";
  if (error.status === 403) return "You don’t have permission to access these locations.";
  if (error.code === "disabled") return "This gateway has no location service.";
  if (error.code === "not_empty") return "Move the devices and remove any rooms here before deleting.";
  if (error.code === "duplicate_name") return "That name is already in use. Choose another name.";
  if (error.code === "registration_pending") return "This device is still registering. Try again shortly.";
  return error.message;
}

export function LocationProvider({ token, devices, onUnauthorized, children }: {
  token: string; devices: Device[] | undefined; onUnauthorized: () => void; children: ReactNode;
}) {
  const [draft, setDraft] = useState<{ editor: Editor; snapshot: Catalog & { can_manage: true } }>();
  const [notice, setNotice] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  // Avoid repeatedly requesting a forbidden or missing catalog on a timer.
  const blocked = useRef<ApiError | null>(null);
  const membership = devices?.map(d => d.id).join(",") ?? "loading";
  const poll = usePoll(`locations/${membership}`, 30000, async signal => {
    if (!devices) return undefined;
    if (blocked.current) throw blocked.current;
    try {
      return await api.locations(token, signal);
    } catch (e) {
      if (!signal.aborted && e instanceof ApiError && [403, 404].includes(e.status)) blocked.current = e;
      throw e;
    }
  });
  const reload = () => {
    blocked.current = null;
    poll.reload();
  };
  const catalog = poll.error ? undefined : poll.data;
  const index = useMemo<LocationIndex>(() => catalog ? locationIndex(catalog) : new Map(), [catalog]);
  useEffect(() => {
    if (poll.error instanceof ApiError && poll.error.status === 401) onUnauthorized();
  }, [poll.error, onUnauthorized]);
  useEffect(() => {
    if (!catalog?.can_manage) setDraft(undefined);
  }, [catalog]);
  useEffect(() => {
    const close = () => { setDraft(undefined); setNotice(""); };
    window.addEventListener("hashchange", close);
    return () => window.removeEventListener("hashchange", close);
  }, []);

  const edit = (editor: Editor) => {
    if (!catalog?.can_manage || busy) return;
    setNotice("");
    setError("");
    setDraft({ editor, snapshot: catalog });
  };

  async function save(change: LocationChange) {
    if (!draft || busy || !catalog?.can_manage) return;
    setBusy(true);
    setError("");
    try {
      // The revision belongs to the form the user saw, even if a poll
      // completed in the meantime. Never replay a write on a newer revision.
      await api.changeLocation(token, draft.snapshot.revision, change);
      setDraft(undefined);
      reload();
    } catch (e) {
      if (e instanceof ApiError && e.status === 401) onUnauthorized();
      else if (e instanceof ApiError && (e.status === 403 || e.status === 404 || e.code === "stale_revision" || e.status === 0 || e.status >= 500)) {
        setDraft(undefined);
        setNotice(e.status === 403 ? "Administrator access is required to change locations."
          : e.code === "stale_revision" || e.status === 404 ? "Locations changed. Review the refreshed list before trying again."
          : "Could not confirm the change. Check the refreshed locations before retrying.");
        reload();
      } else setError(problem(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <Context.Provider value={{ catalog, index, edit, error: poll.error, reload }}>
      {notice && <div className="notice notice-problem location-notice" role="alert">
        <span>{notice}</span>
        <button className="button button-quiet" onClick={() => setNotice("")}>Dismiss</button>
      </div>}
      {children}
      {draft && catalog?.can_manage && (
        <LocationDialog {...draft} busy={busy} error={error} save={save} close={() => setDraft(undefined)} />
      )}
    </Context.Provider>
  );
}

function LocationDialog({ editor, snapshot, busy, error, save, close }: {
  editor: Editor; snapshot: Catalog; busy: boolean; error: string;
  save: (change: LocationChange) => void; close: () => void;
}) {
  const ref = useRef<HTMLDialogElement>(null);
  useEffect(() => {
    const el = ref.current!;
    el.showModal();
    return () => el.close();
  }, []);
  const placement = editor.op === "place" ? snapshot.placements.find(p => p.device_id === editor.device.id) : undefined;
  const [siteId, setSite] = useState(placement?.site_id ?? null);
  const [roomId, setRoom] = useState(placement?.room_id ?? null);
  const initial = "site" in editor ? editor.site.name : "room" in editor ? editor.room.name : "";
  const [name, setName] = useState(editor.op.startsWith("rename") ? initial : "");
  const normalized = name.replace(/ +/g, " ").replace(/^ | $/g, "");
  const deleting = editor.op === "delete_site" || editor.op === "delete_room";
  const placing = editor.op === "place";
  const title = {
    create_site: "New site", rename_site: "Rename site", delete_site: "Delete site",
    create_room: "New room", rename_room: "Rename room", delete_room: "Delete room", place: "Set location",
  }[editor.op];
  const rooms = snapshot.rooms.filter(r => r.site_id === siteId);
  function submit() {
    switch (editor.op) {
      case "create_site": return save({ op: editor.op, name: normalized });
      case "rename_site":
      case "create_room": return save({ op: editor.op, site_id: editor.site.id, name: normalized });
      case "delete_site": return save({ op: editor.op, site_id: editor.site.id });
      case "rename_room": return save({ op: editor.op, room_id: editor.room.id, name: normalized });
      case "delete_room": return save({ op: editor.op, room_id: editor.room.id });
      case "place": return save({ op: editor.op, device_id: editor.device.id, site_id: siteId, room_id: roomId });
    }
  }
  return (
    <dialog ref={ref} className="panel location-dialog" aria-labelledby="location-title"
      onCancel={e => { e.preventDefault(); if (!busy) close(); }}>
      <form onSubmit={e => { e.preventDefault(); submit(); }}>
        <h2 id="location-title">{title}</h2>
        {placing ? (
          <>
            <p>{editor.device.name}</p>
            <label>Site
              <select autoFocus value={siteId ?? ""} onChange={e => { setSite(Number(e.target.value) || null); setRoom(null); }}>
                <option value="">Unassigned</option>
                {snapshot.sites.map(s => <option value={s.id} key={s.id}>{s.name}</option>)}
              </select>
            </label>
            <label>Room
              <select value={roomId ?? ""} disabled={!rooms.length} onChange={e => setRoom(Number(e.target.value) || null)}>
                <option value="">No room</option>
                {rooms.map(r => <option value={r.id} key={r.id}>{r.name}</option>)}
              </select>
            </label>
          </>
        ) : deleting ? (
          <p>Delete <strong>{initial}</strong>? Only empty locations can be deleted.</p>
        ) : (
          <>
            {editor.op === "create_room" && <p className="quiet">{editor.site.name}</p>}
            <label>{editor.op.endsWith("_site") ? "Site name" : "Room name"}
              <input autoFocus required value={name} onChange={e => setName(e.target.value)} autoComplete="off" />
            </label>
            {Array.from(normalized).length > 64 && <span className="alert-text">Use at most 64 characters.</span>}
          </>
        )}
        {error && <p className="notice notice-problem" role="alert">{error}</p>}
        <div className="location-actions">
          <button type="button" className="button" onClick={close} disabled={busy}>Cancel</button>
          <button type="submit" className={`button ${deleting ? "location-delete" : "button-primary"}`}
            disabled={busy || (!placing && !deleting && (!normalized || Array.from(normalized).length > 64))}>
            {busy ? "Saving…" : deleting ? "Delete" : editor.op.startsWith("create") ? "Create" : "Save"}
          </button>
        </div>
      </form>
    </dialog>
  );
}

export function DeviceLocation({ device, compact = false }: { device: Device; compact?: boolean }) {
  const { catalog, index, edit } = useLocations();
  const location = index.get(device.id);
  if (!catalog || !location) return null;
  if (compact) return <p className="location-path">{location.label}</p>;
  return (
    <div className="device-location">
      <span className="location-path">{location.label}</span>
      {catalog.can_manage && (catalog.sites.length
        ? <button className="button button-quiet" onClick={() => edit({ op: "place", device })}>Set location</button>
        : <a href="#/locations">Create a site</a>)}
    </div>
  );
}

function Audit({ token, devices, onUnauthorized }: { token: string; devices: Device[]; onUnauthorized: () => void }) {
  const [events, setEvents] = useState<LocationEvent[]>();
  const [error, setError] = useState("");
  const [nonce, setNonce] = useState(0);
  useEffect(() => {
    const controller = new AbortController();
    setEvents(undefined);
    setError("");
    api.locationAudit(token, controller.signal).then(data => {
      if (!controller.signal.aborted) setEvents(data.events);
    }).catch(e => {
      if (controller.signal.aborted) return;
      if (e instanceof ApiError && e.status === 401) onUnauthorized();
      else setError(problem(e));
    });
    return () => controller.abort();
  }, [token, nonce, onUnauthorized]);
  return (
    <section className="panel">
      <header className="panel-head">
        <div><h2>Location audit</h2><p className="quiet">Latest 100 changes and denied requests</p></div>
        <button className="button button-quiet" onClick={() => setNonce(n => n + 1)}>Refresh</button>
      </header>
      {error ? <p role="alert">{error}</p> : !events ? <p>Loading activity…</p> : !events.length
        ? <p className="quiet">No location activity yet.</p>
        : events.map(event => (
          <div className="location-row" key={event.seq}>
            <div>
              <p>{describeEvent(event, devices)}</p>
              <p className="quiet small">{event.principal} · {new Date(event.at).toLocaleString()}</p>
            </div>
            <span className="quiet small">{event.revision === null ? "Denied" : `Revision ${event.revision}`}</span>
          </div>
        ))}
    </section>
  );
}

export function LocationsPage({ token, devices, onUnauthorized }: {
  token: string; devices: Device[]; onUnauthorized: () => void;
}) {
  const { catalog, edit, index, error, reload } = useLocations();
  const [audit, setAudit] = useState(false);
  if (!catalog) return (
    <section className="panel">
      <h1>Locations</h1>
      {error ? <><p role="alert">{problem(error)}</p><button className="button" onClick={reload}>Retry</button></> : <p>Loading locations…</p>}
    </section>
  );
  const { sites, rooms, placements, can_manage: manage } = catalog;
  const showAudit = manage && audit;
  const actions = (item: Site | Room) => {
    if (!manage) return null;
    return (
      <div className="location-actions">
        <button className="button button-quiet" aria-label={`Rename ${item.name}`}
          onClick={() => edit("site_id" in item ? { op: "rename_room", room: item } : { op: "rename_site", site: item })}>Rename</button>
        <button className="button button-quiet location-remove" aria-label={`Delete ${item.name}`}
          onClick={() => edit("site_id" in item ? { op: "delete_room", room: item } : { op: "delete_site", site: item })}>Delete</button>
      </div>
    );
  };
  return (
    <>
      <header className="page-title">
        <div>
          <h1>Locations</h1>
          <p className="quiet">{sites.length} {sites.length === 1 ? "site" : "sites"} · {rooms.length} {rooms.length === 1 ? "room" : "rooms"}
            {!manage && " · Read only"}</p>
        </div>
        {manage && <div className="location-actions">
          <button className="button" onClick={() => setAudit(!audit)}>{showAudit ? "Sites and rooms" : "View audit"}</button>
          {!showAudit && <button className="button button-primary" onClick={() => edit({ op: "create_site" })}>New site</button>}
        </div>}
      </header>
      {showAudit ? <Audit token={token} devices={devices} onUnauthorized={onUnauthorized} /> : (
        <div className="stack">
          {!sites.length && <section className="panel">
            <h2>No sites yet</h2>
            <p className="quiet">{manage ? "Create a site, then add rooms or assign devices directly to the site." : "No sites are visible to you."}</p>
          </section>}
          {sites.map(site => {
            const children = rooms.filter(r => r.site_id === site.id);
            const assigned = placements.filter(p => p.site_id === site.id);
            return (
              <section className="panel location-site" key={site.id}>
                <header className="panel-head">
                  <div><h2>{site.name}</h2><p className="quiet">{deviceCount(assigned.length)}</p></div>
                  {actions(site)}
                </header>
                {children.map(room => (
                  <div className="location-row" key={room.id}>
                    <div><strong>{room.name}</strong><p className="quiet small">{deviceCount(assigned.filter(p => p.room_id === room.id).length)}</p></div>
                    {actions(room)}
                  </div>
                ))}
                {manage && <button className="button" aria-label={`Add room to ${site.name}`}
                  onClick={() => edit({ op: "create_room", site })}>Add room</button>}
              </section>
            );
          })}
          <section className="panel">
            <header className="panel-head"><h2>Device locations</h2></header>
            {devices.map(device => (
              <div key={device.id} className="location-row">
                <div>
                  <a href={`#/devices/${device.id}`}>{device.name}</a>
                  <p className="quiet small">{index.get(device.id)?.label ?? "Location pending"}</p>
                </div>
                {manage && sites.length > 0 && index.has(device.id) && (
                  <button className="button button-quiet" aria-label={`Set location for ${device.name}`}
                    onClick={() => edit({ op: "place", device })}>Set location</button>
                )}
              </div>
            ))}
            {!devices.length && <p className="quiet">No devices yet.</p>}
          </section>
        </div>
      )}
    </>
  );
}

function deviceCount(n: number) {
  return `${n} ${n === 1 ? "device" : "devices"}`;
}
