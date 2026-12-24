import { useState, type FormEvent } from "react";
import { api, ApiError, type Candidate, type Device, type Pairing } from "./api";
import { usePoll } from "./hooks";

interface Actions {
  token: string;
  reload: () => void;
}

function Adoption({ candidate, token, reload }: Actions & { candidate: Candidate }) {
  const host = candidate.kind === "host";
  const model = host ? (candidate.model === "macos" ? "macOS" : "Linux") : "SF32";
  const name = host ? (candidate.model === "macos" ? "Mac" : "Linux") : "Daikin remote";
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  async function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const form = event.currentTarget;
    const fields = new FormData(form);
    setBusy(true);
    setError("");
    try {
      await api.adopt(token, candidate, String(fields.get("name")).trim());
      form.reset();
      reload();
    } catch (e) {
      setError(e instanceof ApiError ? e.message : "Unable to adopt this device.");
    } finally {
      setBusy(false);
    }
  }
  return (
    <form className="enrollment" autoComplete="off" onSubmit={submit}>
      <div>
        <strong>
          {host ? "Computer" : "Remote"} <code>{candidate.id.slice(0, 8)}</code>
        </strong>
        <p className="quiet small">
          {candidate.source === "tcp" ? "Remote TCP" : "LAN"} · {model} · {host ? "Host plugin" : "Daikin remote plugin"} · Protocol {candidate.firmware}
        </p>
      </div>
      <label>
        Device name
        <input name="name" maxLength={80} defaultValue={candidate.hostname || name + " " + candidate.id.slice(0, 8)} />
      </label>
      <button className="button button-primary" disabled={busy}>
        {busy ? "Adopting…" : "Adopt"}
      </button>
      {error && (
        <p className="alert-text" role="alert">
          {error}
        </p>
      )}
    </form>
  );
}

function Removal({ pairing, token, reload }: Actions & { pairing: Pairing }) {
  const [confirm, setConfirm] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  async function remove() {
    setBusy(true);
    try {
      await api.remove(token, pairing.id);
      window.location.hash = "#/";
      reload();
    } catch (e) {
      setError(e instanceof ApiError ? e.message : "Removal failed. Try again.");
      setBusy(false);
    }
  }
  return (
    <div className="enrollment">
      <div>
        <strong>{pairing.name}</strong>
        <p className="quiet small">
          {pairing.id === "legacy" ? "USB provisioned" : "Device " + pairing.id.slice(0, 8)}
        </p>
      </div>
      {confirm ? (
        <>
          <p>Revoke access now? The device returns to setup when reachable. Adopt again to restore access.</p>
          <button className="button" disabled={busy} onClick={() => setConfirm(false)}>
            Cancel
          </button>
          <button className="button revoke" disabled={busy} onClick={remove}>
            Confirm removal
          </button>
        </>
      ) : (
        <button className="button revoke" onClick={() => setConfirm(true)}>
          Remove device
        </button>
      )}
      {error && (
        <p className="alert-text" role="alert">
          {error}
        </p>
      )}
    </div>
  );
}

export function Provisioning({
  token,
  devices,
  selected,
  reload,
}: Actions & { devices: Device[]; selected?: Device }) {
  const state = usePoll("provisioning", 4000, (signal) => api.provisioning(token, signal));
  if (state.error instanceof ApiError && [401, 403, 404].includes(state.error.status)) return null;
  if (!state.data) return null;
  const actions = {
    token,
    reload: () => {
      state.reload();
      reload();
    },
  };
  const { paired, discovered } = state.data;
  if (selected) {
    const pairing = paired.find((p) => p.instance === selected.plugin);
    return (
      pairing && (
        <section className="panel provisioning">
          <h2>Gateway access</h2>
          <Removal key={pairing.id} pairing={pairing} {...actions} />
        </section>
      )
    );
  }
  const waiting = paired.filter((p) => {
    if (p.id === "legacy") return false;
    const device = devices.find((d) => d.plugin === p.instance);
    return !device || device.availability === "unknown";
  });
  return (
    <section className="panel provisioning">
      <h2>Discovered devices</h2>
      <p className="quiet">
        Adopt only devices you recognize. Names are unverified. Check the ID in the agent log or under ESC → ENTER → 5 on the remote.
      </p>
      {state.error ? (
        <p role="alert">Discovery unavailable. Retrying…</p>
      ) : (
        !discovered.length && !waiting.length && (
          <p className="quiet small" role="status">
            Listening for LAN announcements and remote claims…
          </p>
        )
      )}
      {discovered.map((candidate) => (
        <Adoption key={candidate.id} candidate={candidate} {...actions} />
      ))}
      {waiting.length > 0 && <h2>Adopting…</h2>}
      {waiting.map((pairing) => (
        <Removal key={pairing.id} pairing={pairing} {...actions} />
      ))}
    </section>
  );
}
