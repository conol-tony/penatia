import { useCallback, useEffect, useState, type FormEvent } from "react";
import {
  api,
  ApiError,
  type Candidate,
  type ComputerUpdate,
  type Device,
  type Pairing,
  type UpdatePolicy,
} from "./api";
import { MODE_LABELS, POLICY_LABELS, describeAgentUpdate } from "./agentUpdates";
import { type Polled, usePoll } from "./hooks";

interface Actions {
  token: string;
  reload: () => void;
}

function Adoption({ candidate, token, reload }: Actions & { candidate: Candidate }) {
  const host = candidate.kind === "host";
  const platform = candidate.model === "windows" ? "Windows" : "Linux";
  const model = host ? (candidate.model === "macos" ? "macOS" : platform) : "SF32";
  const name = host ? (candidate.model === "macos" ? "Mac" : platform) : "Daikin remote";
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
        <input name="name" maxLength={80} defaultValue={candidate.hostname || name} />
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
          {pairing.id === "legacy" ? "USB provisioned" : "ID " + pairing.id.slice(0, 8)}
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

export type ProvisioningState = Polled<{ discovered: Candidate[]; paired: Pairing[]; agent_updates?: boolean }>;

export function useProvisioning(token: string): ProvisioningState {
  return usePoll("provisioning", 4000, (signal) => api.provisioning(token, signal));
}

const hidden = (state: ProvisioningState) =>
  state.error instanceof ApiError && [401, 403, 404].includes(state.error.status);

function waitingFor(state: ProvisioningState, devices: Device[]) {
  return (state.data?.paired ?? []).filter((p) => {
    if (p.id === "legacy") return false;
    const device = devices.find((d) => d.plugin === p.instance);
    return !device || device.availability === "unknown";
  });
}

/** Something to act on: a candidate, a pairing in progress, an error (while gateway is up), or no devices yet. */
export function discoveryActive(state: ProvisioningState, devices: Device[], connected = true) {
  if (hidden(state) || !state.data) return false;
  return (
    !devices.length ||
    state.data.discovered.length > 0 ||
    waitingFor(state, devices).length > 0 ||
    (connected && state.error !== undefined)
  );
}

function HostUpdateSettings(props: { token: string; enrollment: string; open: boolean }) {
  const { token, enrollment, open } = props;
  const [computer, setComputer] = useState<ComputerUpdate | null>(null);
  const [loaded, setLoaded] = useState(false);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);

  const fetchOne = useCallback(
    async (signal?: AbortSignal) => {
      try {
        const list = await api.agentUpdates(token, signal);
        const found = list.find((c) => c.enrollment === enrollment) ?? null;
        setComputer(found);
        setLoaded(true);
        setError("");
      } catch (e) {
        if (signal?.aborted) return;
        if (e instanceof ApiError && (e.status === 403 || e.status === 404)) {
          setComputer(null);
          setLoaded(true);
          setError("");
          return;
        }
        setLoaded(true);
        setError(e instanceof ApiError ? e.message : "Could not load agent update policy.");
      }
    },
    [token, enrollment],
  );

  useEffect(() => {
    if (!open) return;
    setLoaded(false);
    const controller = new AbortController();
    void fetchOne(controller.signal);
    return () => controller.abort();
  }, [open, fetchOne]);

  async function onPolicyChange(nextPolicy: UpdatePolicy) {
    if (!computer || nextPolicy === computer.policy) return;
    setBusy(true);
    setError("");
    try {
      const updated = await api.setAgentUpdatePolicy(token, enrollment, computer.policy, nextPolicy);
      setComputer(updated);
    } catch (e) {
      setError(e instanceof ApiError ? e.message : "Could not change update policy.");
      void fetchOne();
    } finally {
      setBusy(false);
    }
  }

  if (!open) return null;
  if (!loaded && !computer && !error) return <p className="quiet small">Loading update policy…</p>;
  if (!computer) {
    return error ? (
      <p className="alert-text" role="alert">
        {error}
      </p>
    ) : null;
  }
  const summary = describeAgentUpdate(computer);
  return (
    <div className="enrollment">
      <div>
        <strong>Agent updates</strong>
        <p className="quiet small">
          {computer.version ? `v${computer.version}` : "Unknown version"}
          {computer.platform ? ` · ${computer.platform}` : ""}
          {computer.mode ? ` · ${MODE_LABELS[computer.mode] ?? computer.mode}` : ""}
          {" · "}
          {summary.headline}
        </p>
      </div>
      <label>
        Rollout policy
        <select
          aria-label="Rollout policy"
          value={computer.policy}
          disabled={busy}
          onChange={(e) => void onPolicyChange(e.currentTarget.value as UpdatePolicy)}
        >
          <option value="auto">{POLICY_LABELS.auto}</option>
          <option value="canary">{POLICY_LABELS.canary}</option>
          <option value="hold">{POLICY_LABELS.hold}</option>
        </select>
      </label>
      <a className="button button-quiet" href="#/updates">
        Manage releases
      </a>
      {error && (
        <p className="alert-text" role="alert">
          {error}
        </p>
      )}
    </div>
  );
}

/** Device settings: identifiers and revocation, out of the way of monitoring. */
export function DeviceSettings({ state, device, token, reload }: Actions & { state: ProvisioningState; device: Device }) {
  const [open, setOpen] = useState(false);
  if (hidden(state) || !state.data) return null;
  const pairing = state.data.paired.find((p) => p.instance === device.plugin);
  const isPairedHost = Boolean(pairing && pairing.id !== "legacy" && device.plugin.startsWith("dev.conol.host@"));
  const actions = { token, reload: () => (state.reload(), reload()) };
  return (
    <details className="panel provisioning settings" open={open} onToggle={(e) => setOpen(e.currentTarget.open)}>
      <summary>Device settings</summary>
      <dl className="identifiers figures">
        <div>
          <dt>Device</dt>
          <dd>{device.id}</dd>
        </div>
        {pairing && pairing.id !== "legacy" && (
          <div>
            <dt>{device.plugin.startsWith("dev.conol.host@") ? "Agent ID" : "Pairing ID"}</dt>
            <dd>
              <code>{pairing.id.slice(0, 8)}</code>
            </dd>
          </div>
        )}
        <div>
          <dt>Plugin</dt>
          <dd>
            <code>{device.plugin.split("@")[0]}</code>
          </dd>
        </div>
        {(device.model || device.vendor) && (
          <div>
            <dt>Model</dt>
            <dd>{[device.vendor, device.model].filter(Boolean).join(" ")}</dd>
          </div>
        )}
      </dl>
      {isPairedHost && state.data.agent_updates === true && pairing && (
        <HostUpdateSettings token={token} enrollment={pairing.id} open={open} />
      )}
      {pairing && <Removal key={pairing.id} pairing={pairing} {...actions} />}
    </details>
  );
}

const INSTRUCTIONS =
  "Adopt only devices you recognize. Names are unverified. Check the ID in the agent log or under ESC → ENTER → 5 on the remote.";

export function Provisioning({
  state,
  devices,
  token,
  reload,
  connected = true,
}: Actions & { state: ProvisioningState; devices: Device[]; connected?: boolean }) {
  if (hidden(state) || !state.data) return null;
  const actions = { token, reload: () => (state.reload(), reload()) };
  const { discovered } = state.data;
  const waiting = waitingFor(state, devices);
  if (!discoveryActive(state, devices, connected)) {
    return (
      <details className="discovery-idle">
        <summary>
          Add device{" "}
          <span className="quiet">
            {connected ? `· Listening · ${discovered.length} found` : "· Discovery paused"}
          </span>
        </summary>
        <p className="quiet small">
          {connected
            ? `Start the agent on a computer, or put a remote in pairing mode, and it appears here. ${INSTRUCTIONS}`
            : "Discovery pauses while the gateway is unreachable and resumes automatically once reconnected."}
        </p>
      </details>
    );
  }
  return (
    <section className="panel provisioning">
      <h2>Discovered devices</h2>
      <p className="quiet">{INSTRUCTIONS}</p>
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
