import { useState, type FormEvent } from "react";
import { api, ApiError, type Candidate, type Device, type Pairing } from "./api";
import { usePoll } from "./hooks";

interface Actions {
  token: string;
  reload: () => void;
}

function Approval({ remote, token, reload }: Actions & { remote: Candidate }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  async function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const form = event.currentTarget;
    const fields = new FormData(form);
    const code = String(fields.get("code")).replace(/[\s-]/g, "").toLowerCase();
    if (!/^[0-9a-f]{32}$/.test(code)) return setError("Enter all eight groups of four hex digits.");
    setBusy(true);
    setError("");
    try {
      await api.approve(token, remote, String(fields.get("name")).trim(), code);
      form.reset();
      reload();
    } catch (e) {
      setError(e instanceof ApiError ? e.message : "Unable to approve this remote.");
    } finally {
      setBusy(false);
    }
  }
  return (
    <form className="enrollment" autoComplete="off" onSubmit={submit}>
      <div>
        <strong>
          Remote <code>{remote.id.slice(0, 8)}</code>
        </strong>
        <p className="quiet small">
          {remote.model} · Firmware {remote.firmware} · Daikin remote plugin
        </p>
      </div>
      <label>
        Device name
        <input name="name" required maxLength={80} placeholder="Living room" />
      </label>
      <label>
        Setup code
        <input name="code" type="password" autoComplete="off" required placeholder="8 groups of 4" />
      </label>
      <button className="button button-primary" disabled={busy}>
        {busy ? "Checking…" : "Approve"}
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
          {pairing.id === "legacy" ? "USB provisioned" : "Remote " + pairing.id.slice(0, 8)}
        </p>
      </div>
      {confirm ? (
        <>
          <p>Revoke access now? The remote returns to setup when reachable. Pair again to restore access.</p>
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
  const waiting = paired.filter((p) => !devices.some((d) => d.plugin === p.instance));
  return (
    <section className="panel provisioning">
      <h2>Discovered devices</h2>
      <p className="quiet">
        On the remote, press ESC → ENTER → 5. Match the ID and enter the code shown on screen.
      </p>
      {state.error ? (
        <p role="alert">Discovery unavailable. Retrying…</p>
      ) : (
        !discovered.length && (
          <p className="quiet small" role="status">
            Listening for remotes on this network…
          </p>
        )
      )}
      {discovered.map((remote) => (
        <Approval key={remote.id} remote={remote} {...actions} />
      ))}
      {waiting.length > 0 && <h2>Awaiting registration</h2>}
      {waiting.map((pairing) => (
        <Removal key={pairing.id} pairing={pairing} {...actions} />
      ))}
    </section>
  );
}
