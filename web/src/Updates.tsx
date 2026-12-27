import { type FormEvent, useCallback, useEffect, useRef, useState } from "react";
import {
  type AgentRelease,
  ApiError,
  type ComputerUpdate,
  type ReleaseStage,
  type ReleasesResponse,
  type UpdateEvent,
  type UpdatePolicy,
  api,
} from "./api";
import {
  MAX_SIDECAR_BYTES,
  MODE_LABELS,
  POLICY_LABELS,
  type ParsedSidecar,
  STAGE_LABELS,
  describeAgentUpdate,
  groupReleasesByVersion,
  parseSidecar,
} from "./agentUpdates";
import { ago, bytes, timeWithSeconds } from "./format";
import { usePoll } from "./hooks";
import "./updates.css";

interface UpdatesData {
  releases: ReleasesResponse;
  computers: ComputerUpdate[];
  events: UpdateEvent[];
}

type PendingAction =
  | { kind: "promote"; release: AgentRelease; targetState: ReleaseStage }
  | { kind: "withdraw"; release: AgentRelease }
  | { kind: "delete"; release: AgentRelease };

export function UpdatesPage(props: {
  token: string;
  now: number;
  onUnauthorized: () => void;
  onUnavailable: () => void;
}) {
  const { token, now, onUnauthorized, onUnavailable } = props;
  const [denied, setDenied] = useState(false);

  const load = useCallback(
    async (signal: AbortSignal): Promise<UpdatesData> => {
      const [releases, computers, events] = await Promise.all([
        api.agentReleases(token, signal),
        api.agentUpdates(token, signal),
        api.agentUpdateAudit(token, 50, signal),
      ]);
      return { releases, computers, events };
    },
    [token],
  );

  const polled = usePoll<UpdatesData>(denied ? "updates-stopped" : "agent-updates", 4000, (signal) => {
    if (denied) return new Promise(() => {});
    return load(signal);
  });

  useEffect(() => {
    const err = polled.error;
    if (!(err instanceof ApiError)) return;
    if (err.status === 401) {
      onUnauthorized();
    } else if (err.status === 403 || err.status === 404) {
      setDenied(true);
      onUnavailable();
    }
  }, [polled.error, onUnauthorized, onUnavailable]);

  const [binaryFile, setBinaryFile] = useState<File | null>(null);
  const [sidecarPreview, setSidecarPreview] = useState<ParsedSidecar | null>(null);
  const [sidecarError, setSidecarError] = useState<string>("");
  const [uploading, setUploading] = useState(false);
  const [uploadStatus, setUploadStatus] = useState<string>("");
  const [uploadError, setUploadError] = useState<string>("");

  const [pendingAction, setPendingAction] = useState<PendingAction | null>(null);
  const [editingNotesId, setEditingNotesId] = useState<string | null>(null);
  const [notesDraft, setNotesDraft] = useState<string>("");
  const [busyKeys, setBusyKeys] = useState<Set<string>>(() => new Set());
  const [actionStatus, setActionStatus] = useState<string>("");
  const [actionError, setActionError] = useState<string>("");

  const mountedRef = useRef(true);
  const activeControllersRef = useRef<Set<AbortController>>(new Set());
  const dialogTriggerRef = useRef<HTMLElement | null>(null);
  const dialogCancelRef = useRef<HTMLButtonElement | null>(null);

  useEffect(() => {
    mountedRef.current = true;
    const controllers = activeControllersRef.current;
    return () => {
      mountedRef.current = false;
      for (const c of controllers) c.abort();
      controllers.clear();
    };
  }, []);

  function startRequest(): { controller: AbortController; release: () => void } {
    const controller = new AbortController();
    activeControllersRef.current.add(controller);
    return {
      controller,
      release: () => {
        activeControllersRef.current.delete(controller);
      },
    };
  }

  function markBusy(key: string, active: boolean) {
    setBusyKeys((prev) => {
      const next = new Set(prev);
      if (active) next.add(key);
      else next.delete(key);
      return next;
    });
  }

  // Move focus into the confirmation alertdialog when opened, close on Escape,
  // and restore focus to the triggering button when closed.
  useEffect(() => {
    if (!pendingAction) return;
    dialogCancelRef.current?.focus();
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        setPendingAction(null);
        dialogTriggerRef.current?.focus();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [pendingAction]);

  function openConfirm(action: PendingAction, trigger: HTMLElement) {
    dialogTriggerRef.current = trigger;
    setPendingAction(action);
  }

  function closeConfirm() {
    setPendingAction(null);
    dialogTriggerRef.current?.focus();
  }

  function handleAccessRevoked() {
    setBinaryFile(null);
    setSidecarPreview(null);
    setPendingAction(null);
    setEditingNotesId(null);
    setDenied(true);
    onUnavailable();
  }

  if (denied) {
    return (
      <section className="empty panel">
        <h1>Agent updates unavailable</h1>
        <p className="quiet">Global owner access is required to manage agent releases and rollout policies.</p>
        <a href="#/">Return to overview</a>
      </section>
    );
  }

  const data = polled.data;
  const stale = polled.error !== undefined && data !== undefined;
  const loading = !data && !polled.error;

  async function onSidecarChange(file: File | null) {
    setSidecarPreview(null);
    setSidecarError("");
    if (!file) return;
    if (file.size === 0 || file.size > MAX_SIDECAR_BYTES) {
      setSidecarError("Release sidecar must be 1–512 bytes.");
      return;
    }
    try {
      const text = await file.text();
      const parsed = parseSidecar(text);
      setSidecarPreview(parsed);
    } catch (err) {
      setSidecarError(err instanceof Error ? err.message : "Could not parse .release sidecar.");
    }
  }

  async function onUpload(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!binaryFile || !sidecarPreview) return;
    // Capture the form element synchronously BEFORE awaiting (React clears event.currentTarget after yield).
    const form = event.currentTarget;
    const { controller, release } = startRequest();
    setUploading(true);
    setUploadError("");
    setUploadStatus("");
    try {
      const res = await api.uploadAgentRelease(
        token,
        binaryFile,
        sidecarPreview.manifest,
        sidecarPreview.signature,
        controller.signal,
      );
      if (!mountedRef.current) return;
      setUploadStatus(`Uploaded ${res.release.version} (${res.release.platform}) as draft.`);
      setBinaryFile(null);
      setSidecarPreview(null);
      form.reset();
      polled.reload();
    } catch (err) {
      if (!mountedRef.current || controller.signal.aborted) return;
      if (err instanceof ApiError && err.status === 401) {
        onUnauthorized();
        return;
      }
      if (err instanceof ApiError && (err.status === 403 || err.status === 404)) {
        handleAccessRevoked();
        return;
      }
      setUploadError(err instanceof ApiError ? err.message : "Release upload failed.");
    } finally {
      release();
      if (mountedRef.current) setUploading(false);
    }
  }

  async function runConfirmedAction() {
    if (!pendingAction) return;
    const act = pendingAction;
    const key = `rel:${act.release.id}`;
    const { controller, release } = startRequest();
    markBusy(key, true);
    setActionError("");
    setActionStatus("");
    try {
      if (act.kind === "delete") {
        await api.deleteAgentRelease(token, act.release.id, controller.signal);
        if (!mountedRef.current) return;
        setActionStatus(`Deleted artifact for ${act.release.version} (${act.release.platform}). Version remains reserved.`);
      } else {
        const nextState: ReleaseStage = act.kind === "withdraw" ? "withdrawn" : act.targetState;
        const res = await api.patchAgentRelease(
          token,
          act.release.id,
          {
            expected_state: act.release.state,
            state: nextState,
          },
          controller.signal,
        );
        if (!mountedRef.current) return;
        setActionStatus(`Updated ${res.release.version} (${res.release.platform}) to ${STAGE_LABELS[res.release.state]}.`);
      }
      closeConfirm();
      polled.reload();
    } catch (err) {
      if (!mountedRef.current || controller.signal.aborted) return;
      if (err instanceof ApiError && err.status === 401) {
        onUnauthorized();
        return;
      }
      if (err instanceof ApiError && (err.status === 403 || err.status === 404)) {
        handleAccessRevoked();
        return;
      }
      if (err instanceof ApiError && err.status === 409) {
        setActionError(`${err.message} Refreshing latest state…`);
        closeConfirm();
        polled.reload();
      } else {
        setActionError(err instanceof ApiError ? err.message : "Release update failed.");
      }
    } finally {
      release();
      if (mountedRef.current) markBusy(key, false);
    }
  }

  async function saveNotes(release: AgentRelease) {
    const key = `notes:${release.id}`;
    const { controller, release: releaseCtrl } = startRequest();
    markBusy(key, true);
    setActionError("");
    setActionStatus("");
    try {
      await api.patchAgentRelease(
        token,
        release.id,
        {
          expected_state: release.state,
          notes: notesDraft,
        },
        controller.signal,
      );
      if (!mountedRef.current) return;
      setEditingNotesId(null);
      setActionStatus(`Saved notes for ${release.version} (${release.platform}).`);
      polled.reload();
    } catch (err) {
      if (!mountedRef.current || controller.signal.aborted) return;
      if (err instanceof ApiError && err.status === 401) {
        onUnauthorized();
        return;
      }
      if (err instanceof ApiError && (err.status === 403 || err.status === 404)) {
        handleAccessRevoked();
        return;
      }
      if (err instanceof ApiError && err.status === 409) {
        setActionError(`${err.message} Refreshing…`);
        polled.reload();
      } else {
        setActionError(err instanceof ApiError ? err.message : "Could not save notes.");
      }
    } finally {
      releaseCtrl();
      if (mountedRef.current) markBusy(key, false);
    }
  }

  async function changePolicy(computer: ComputerUpdate, nextPolicy: UpdatePolicy) {
    if (nextPolicy === computer.policy) return;
    const key = `pol:${computer.enrollment}`;
    const { controller, release } = startRequest();
    markBusy(key, true);
    setActionError("");
    setActionStatus("");
    try {
      await api.setAgentUpdatePolicy(token, computer.enrollment, computer.policy, nextPolicy, controller.signal);
      if (!mountedRef.current) return;
      setActionStatus(`Set ${computer.name} rollout policy to ${POLICY_LABELS[nextPolicy]}.`);
      polled.reload();
    } catch (err) {
      if (!mountedRef.current || controller.signal.aborted) return;
      if (err instanceof ApiError && err.status === 401) {
        onUnauthorized();
        return;
      }
      if (err instanceof ApiError && (err.status === 403 || err.status === 404)) {
        handleAccessRevoked();
        return;
      }
      if (err instanceof ApiError && err.status === 409) {
        setActionError(`${err.message} Refreshing…`);
        polled.reload();
      } else {
        setActionError(err instanceof ApiError ? err.message : "Could not change policy.");
      }
    } finally {
      release();
      if (mountedRef.current) markBusy(key, false);
    }
  }

  const versionGroups = data ? groupReleasesByVersion(data.releases.releases, data.releases.targets) : [];

  return (
    <div className="updates-page">
      <header className="page-title updates-head">
        <div>
          <h1>Agent updates</h1>
          <p className="quiet">
            Signed <code>penatia-agent</code> releases, per-computer rollout policy, and audit history.
          </p>
        </div>
        <a className="button button-quiet" href="#/">
          Back to overview
        </a>
      </header>

      {stale && (
        <p className="notice notice-problem" role="alert">
          Showing last loaded update snapshot{polled.at ? ` from ${ago(polled.at, now)}` : ""}. Live refresh failed;
          destructive actions are disabled until reconnected.
        </p>
      )}
      {!data && polled.error !== undefined && (
        <p className="notice notice-problem" role="alert">
          Could not load agent updates. Retrying automatically.
        </p>
      )}
      {actionStatus && (
        <p className="notice" role="status" aria-live="polite">
          {actionStatus}
        </p>
      )}
      {actionError && (
        <p className="notice notice-problem" role="alert" aria-live="assertive">
          {actionError}
        </p>
      )}

      {loading && <p className="quiet">Loading agent updates…</p>}

      {data && (
        <>
          <section className="panel" aria-labelledby="upload-heading">
            <div className="updates-head">
              <h2 id="upload-heading">Upload signed release</h2>
              <div className="updates-meta quiet">
                <span>
                  Trusted key IDs:{" "}
                  {data.releases.key_ids.length ? (
                    data.releases.key_ids.map((id) => (
                      <code key={id} style={{ marginRight: "0.35rem" }}>
                        {id}
                      </code>
                    ))
                  ) : (
                    <strong>none configured (uploads disabled)</strong>
                  )}
                </span>
              </div>
            </div>
            <p className="quiet small">
              Select a verified binary and its two-line <code>.release</code> sidecar signed offline with{" "}
              <code>penatia agent-release sign</code>. Never load private keys into the browser.
            </p>
            <form className="updates-upload-form" onSubmit={onUpload}>
              <div className="updates-upload-grid">
                <label>
                  Release binary
                  <input
                    type="file"
                    aria-label="Release binary"
                    disabled={uploading || stale}
                    onChange={(e) => setBinaryFile(e.currentTarget.files?.[0] ?? null)}
                  />
                </label>
                <label>
                  Signed sidecar (.release)
                  <input
                    type="file"
                    accept=".release,text/plain"
                    aria-label="Signed sidecar"
                    disabled={uploading || stale}
                    onChange={(e) => void onSidecarChange(e.currentTarget.files?.[0] ?? null)}
                  />
                </label>
              </div>
              {sidecarError && (
                <p className="alert-text" role="alert">
                  {sidecarError}
                </p>
              )}
              {sidecarPreview && (
                <div className="updates-preview" role="status">
                  <div>
                    <strong>{sidecarPreview.version}</strong> · <code>{sidecarPreview.platform}</code> ·{" "}
                    {bytes(sidecarPreview.size)}
                    {binaryFile && binaryFile.size !== sidecarPreview.size && (
                      <span className="alert-text">
                        {" "}
                        · Selected file size ({binaryFile.size} B) differs from manifest ({sidecarPreview.size} B)
                      </span>
                    )}
                  </div>
                  <div className="updates-digest">sha256: {sidecarPreview.sha256}</div>
                </div>
              )}
              <div className="updates-actions">
                <button
                  type="submit"
                  className="button button-primary"
                  disabled={uploading || stale || !binaryFile || !sidecarPreview || data.releases.key_ids.length === 0}
                >
                  {uploading ? "Uploading…" : "Upload as draft"}
                </button>
              </div>
              {uploadStatus && (
                <p className="small" role="status" aria-live="polite">
                  {uploadStatus}
                </p>
              )}
              {uploadError && (
                <p className="alert-text" role="alert" aria-live="assertive">
                  {uploadError}
                </p>
              )}
            </form>
          </section>

          <section className="panel" aria-labelledby="releases-heading">
            <h2 id="releases-heading">Releases</h2>
            {versionGroups.length === 0 ? (
              <p className="quiet">No signed agent releases uploaded yet.</p>
            ) : (
              versionGroups.map((group) => (
                <div key={group.version} className="updates-version-group">
                  <div className="updates-version-head">
                    <h3>Version {group.version}</h3>
                    {group.missingTargets.length > 0 && (
                      <span className="updates-badge updates-badge-warn" role="status">
                        Missing targets: {group.missingTargets.join(", ")}
                      </span>
                    )}
                  </div>
                  <div className="updates-table-wrap">
                    <table className="updates-table">
                      <thead>
                        <tr>
                          <th>Target</th>
                          <th>Stage</th>
                          <th>Size &amp; signer</th>
                          <th>SHA-256 &amp; notes</th>
                          <th>Actions</th>
                        </tr>
                      </thead>
                      <tbody>
                        {group.rows.map((rel) => {
                          const rowBusy = busyKeys.has(`rel:${rel.id}`) || busyKeys.has(`notes:${rel.id}`);
                          const confirming = pendingAction?.release.id === rel.id ? pendingAction : null;
                          return (
                            <tr key={rel.id} data-release-id={rel.id}>
                              <td>
                                <code>{rel.platform}</code>
                              </td>
                              <td>
                                <span className={`updates-badge updates-badge-${rel.state}`}>
                                  {STAGE_LABELS[rel.state]}
                                </span>
                              </td>
                              <td className="figures">
                                <div>{bytes(rel.size)}</div>
                                <div className="quiet small">
                                  key <code>{rel.key_id}</code>
                                </div>
                                <div className="quiet small">{rel.created_by}</div>
                              </td>
                              <td>
                                <div className="updates-digest">{rel.sha256}</div>
                                {editingNotesId === rel.id ? (
                                  <div className="updates-notes-form">
                                    <input
                                      type="text"
                                      maxLength={2000}
                                      aria-label={`Notes for ${rel.version} ${rel.platform}`}
                                      value={notesDraft}
                                      onChange={(e) => setNotesDraft(e.currentTarget.value)}
                                    />
                                    <button
                                      type="button"
                                      className="button button-primary"
                                      disabled={rowBusy || stale}
                                      onClick={() => void saveNotes(rel)}
                                    >
                                      Save
                                    </button>
                                    <button
                                      type="button"
                                      className="button"
                                      onClick={() => setEditingNotesId(null)}
                                    >
                                      Cancel
                                    </button>
                                  </div>
                                ) : (
                                  <div className="small quiet">
                                    {rel.notes || "No notes"}{" "}
                                    <button
                                      type="button"
                                      className="button button-quiet"
                                      disabled={stale}
                                      onClick={() => {
                                        setEditingNotesId(rel.id);
                                        setNotesDraft(rel.notes);
                                      }}
                                    >
                                      Edit notes
                                    </button>
                                  </div>
                                )}
                              </td>
                              <td>
                                <div className="updates-actions">
                                  {rel.state === "draft" && (
                                    <button
                                      type="button"
                                      className="button"
                                      disabled={rowBusy || stale}
                                      onClick={(e) =>
                                        openConfirm(
                                          { kind: "promote", release: rel, targetState: "canary" },
                                          e.currentTarget,
                                        )
                                      }
                                    >
                                      Promote to canary
                                    </button>
                                  )}
                                  {(rel.state === "draft" || rel.state === "canary") && (
                                    <button
                                      type="button"
                                      className="button button-primary"
                                      disabled={rowBusy || stale}
                                      onClick={(e) =>
                                        openConfirm(
                                          { kind: "promote", release: rel, targetState: "active" },
                                          e.currentTarget,
                                        )
                                      }
                                    >
                                      Promote to active
                                    </button>
                                  )}
                                  {rel.state !== "withdrawn" && (
                                    <button
                                      type="button"
                                      className="button revoke"
                                      disabled={rowBusy || stale}
                                      onClick={(e) => openConfirm({ kind: "withdraw", release: rel }, e.currentTarget)}
                                    >
                                      Withdraw
                                    </button>
                                  )}
                                  {(rel.state === "draft" || rel.state === "withdrawn") && (
                                    <button
                                      type="button"
                                      className="button revoke"
                                      disabled={rowBusy || stale}
                                      onClick={(e) => openConfirm({ kind: "delete", release: rel }, e.currentTarget)}
                                    >
                                      Delete artifact
                                    </button>
                                  )}
                                </div>
                                {confirming && (
                                  <div className="updates-confirm" role="alertdialog" aria-label="Confirm release action">
                                    {confirming.kind === "promote" && confirming.targetState === "canary" && (
                                      <p>
                                        Promote <strong>{rel.version}</strong> (<code>{rel.platform}</code>) to{" "}
                                        <strong>Canary</strong>? Only computers with rollout policy{" "}
                                        <strong>Canary</strong> will be offered this build.
                                      </p>
                                    )}
                                    {confirming.kind === "promote" && confirming.targetState === "active" && (
                                      <p>
                                        Promote <strong>{rel.version}</strong> (<code>{rel.platform}</code>) to{" "}
                                        <strong>Active</strong>? All eligible <strong>Auto</strong> and{" "}
                                        <strong>Canary</strong> computers on this target will be offered it.
                                      </p>
                                    )}
                                    {confirming.kind === "withdraw" && (
                                      <p>
                                        Withdraw <strong>{rel.version}</strong> (<code>{rel.platform}</code>)? New
                                        offers stop immediately; computers that already committed this version will
                                        not automatically downgrade. Withdrawal is permanent.
                                      </p>
                                    )}
                                    {confirming.kind === "delete" && (
                                      <p>
                                        Delete stored binary bytes for <strong>{rel.version}</strong> (
                                        <code>{rel.platform}</code>)? Version identity stays permanently reserved and
                                        cannot be reused.
                                      </p>
                                    )}
                                    <div className="updates-actions">
                                      <button
                                        ref={dialogCancelRef}
                                        type="button"
                                        className="button"
                                        disabled={rowBusy}
                                        onClick={() => closeConfirm()}
                                      >
                                        Cancel
                                      </button>
                                      <button
                                        type="button"
                                        className={confirming.kind === "promote" ? "button button-primary" : "button revoke"}
                                        disabled={rowBusy || stale}
                                        onClick={() => void runConfirmedAction()}
                                      >
                                        Confirm
                                      </button>
                                    </div>
                                  </div>
                                )}
                              </td>
                            </tr>
                          );
                        })}
                      </tbody>
                    </table>
                  </div>
                </div>
              ))
            )}
          </section>

          <section className="panel" aria-labelledby="computers-heading">
            <h2 id="computers-heading">Computers</h2>
            {data.computers.length === 0 ? (
              <p className="quiet">No enrolled host computers yet.</p>
            ) : (
              <div className="updates-table-wrap">
                <table className="updates-table">
                  <thead>
                    <tr>
                      <th>Computer</th>
                      <th>Platform &amp; version</th>
                      <th>Local mode</th>
                      <th>Rollout policy</th>
                      <th>Reported status</th>
                      <th>Offered / eligible</th>
                      <th>Last check</th>
                    </tr>
                  </thead>
                  <tbody>
                    {data.computers.map((c) => {
                      const summary = describeAgentUpdate(c);
                      const busy = busyKeys.has(`pol:${c.enrollment}`);
                      return (
                        <tr key={c.enrollment} data-enrollment={c.enrollment}>
                          <td>
                            {c.device_id !== null ? (
                              <a href={`#/devices/${c.device_id}`}>{c.name}</a>
                            ) : (
                              <span>{c.name}</span>
                            )}
                            <div className="quiet small">
                              <code>{c.enrollment.slice(0, 8)}</code>
                            </div>
                          </td>
                          <td>
                            <div>{c.version ? <strong>{c.version}</strong> : <span className="quiet">Unknown</span>}</div>
                            <div className="quiet small">
                              {c.platform ? <code>{c.platform}</code> : "No check yet"}
                            </div>
                            <div className="quiet small" title="Trusted release key IDs advertised by this agent">
                              Keys:{" "}
                              {c.key_ids.length > 0 ? (
                                c.key_ids.map((id) => (
                                  <code key={id} style={{ marginRight: "0.25rem" }}>
                                    {id}
                                  </code>
                                ))
                              ) : (
                                "—"
                              )}
                            </div>
                          </td>
                          <td>{c.mode ? (MODE_LABELS[c.mode] ?? c.mode) : <span className="quiet">—</span>}</td>
                          <td>
                            <select
                              aria-label={`Rollout policy for ${c.name}`}
                              className="updates-policy-select"
                              value={c.policy}
                              disabled={busy || stale}
                              onChange={(e) => void changePolicy(c, e.currentTarget.value as UpdatePolicy)}
                            >
                              <option value="auto">{POLICY_LABELS.auto}</option>
                              <option value="canary">{POLICY_LABELS.canary}</option>
                              <option value="hold">{POLICY_LABELS.hold}</option>
                            </select>
                          </td>
                          <td>
                            <div className={summary.isWarning ? "alert-text" : undefined}>{summary.headline}</div>
                            {summary.detail && <div className="quiet small">{summary.detail}</div>}
                          </td>
                          <td className="figures small">
                            <div>Offered: {c.offered_version ?? "—"}</div>
                            <div>Eligible: {c.eligible_version ?? "—"}</div>
                          </td>
                          <td className="figures small quiet">
                            {c.last_check_at ? (
                              <span title={new Date(c.last_check_at).toLocaleString()}>
                                {ago(c.last_check_at, now)}
                              </span>
                            ) : (
                              "Never"
                            )}
                          </td>
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
              </div>
            )}
          </section>

          <section className="panel" aria-labelledby="activity-heading">
            <h2 id="activity-heading">Activity</h2>
            {data.events.length === 0 ? (
              <p className="quiet">No update activity recorded yet.</p>
            ) : (
              <div className="updates-table-wrap">
                <table className="updates-table">
                  <thead>
                    <tr>
                      <th>Time</th>
                      <th>Actor</th>
                      <th>Operation</th>
                      <th>Target</th>
                      <th>Detail</th>
                    </tr>
                  </thead>
                  <tbody>
                    {data.events.map((ev) => (
                      <tr key={ev.seq}>
                        <td className="figures small" title={new Date(ev.at).toLocaleString()}>
                          {timeWithSeconds(ev.at)}
                        </td>
                        <td className="small">
                          <code>{ev.principal}</code>
                        </td>
                        <td className="small">
                          <code>{ev.op}</code>
                        </td>
                        <td className="small">
                          {ev.release_id && <span>release #{ev.release_id} </span>}
                          {ev.enrollment && <code>{ev.enrollment.slice(0, 8)}</code>}
                          {!ev.release_id && !ev.enrollment && "—"}
                        </td>
                        <td className="small">{ev.detail || "—"}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
          </section>
        </>
      )}
    </div>
  );
}
