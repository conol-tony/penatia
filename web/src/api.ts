// The gateway's HTTP API, as the web UI uses it. Same origin, bearer token.

import type { Catalog, LocationChange, LocationEvent } from "./locations";
import type {
  DeviceMeasurementsResponse,
  PlaceManyEntry,
  PlaceManyResponse,
  PlacePlacementsResponse,
  PlaceTelemetryBucketsResponse,
  PlaceTelemetryPointsResponse,
} from "./places/placeModel";
import { type ExpectedTelemetry, decodeTelemetry } from "./telemetry";

export type Scalar = boolean | number | string | null;

export interface Capability {
  id: string;
  type: "bool" | "int" | "float" | "text";
  unit: string | null;
  min: number | null;
  max: number | null;
  writable: boolean;
  can_set: boolean;
  nullable: boolean;
  label: string | null;
  choices: { value: Scalar; label: string; warning?: boolean }[];
  /** `reported`: the device said so. `assumed`: the last command sent. */
  fidelity: "reported" | "assumed";
  value: Scalar;
  reported_at: number | null;
  pending: boolean;
}

export interface Endpoint {
  number: number;
  device_type: number | null;
  label: string;
  capabilities: Capability[];
}

export interface Device {
  id: number;
  name: string;
  model: string | null;
  vendor: string | null;
  plugin: string;
  lifecycle: string;
  availability: "unknown" | "available" | "unavailable";
  endpoints: Endpoint[];
}

export interface Point {
  /** Middle of the bucket, Unix milliseconds. */
  t: number;
  /** Average of the readings in the bucket. */
  v: number;
  min: number;
  max: number;
  n: number;
}

export interface Series {
  endpoint: number;
  capability: string;
  unit: string | null;
  fidelity?: "reported" | "assumed";
  points: Point[];
}

export interface Telemetry {
  device?: number;
  from: number;
  to: number;
  bucket_ms: number;
  series: Series[];
}

export interface AuditRecord {
  seq: number;
  at: number;
  kind:
    | "action_requested"
    | "action_denied"
    | "action_rejected"
    | "action_expired"
    | "action_succeeded"
    | "action_failed";
  /** The `action_requested` record this one completes. */
  command: number | null;
  detail: string;
  target: { device: number; endpoint: number; capability: string };
}

export interface CommandResult {
  command: number;
  status: "succeeded" | "failed" | "pending";
  failure: string | null;
}

/** `status` 0: the gateway could not be reached at all. */
export class ApiError extends Error {
  constructor(
    readonly status: number,
    message: string,
    readonly code?: string,
    readonly details?: Record<string, unknown>,
  ) {
    super(message);
  }
}

/** Combine an optional lifecycle abort signal with a bounded per-request deadline. */
function withDeadline(parent: AbortSignal | null | undefined, timeoutMs: number): { signal: AbortSignal; clear: () => void } {
  const controller = new AbortController();
  const onParentAbort = () => controller.abort(parent?.reason);
  if (parent) {
    if (parent.aborted) controller.abort(parent.reason);
    else parent.addEventListener("abort", onParentAbort, { once: true });
  }
  const timer = globalThis.setTimeout(() => {
    controller.abort(new DOMException("Request timed out", "TimeoutError"));
  }, timeoutMs);
  return {
    signal: controller.signal,
    clear: () => {
      globalThis.clearTimeout(timer);
      parent?.removeEventListener("abort", onParentAbort);
    },
  };
}

export async function request<T>(token: string, path: string, init: RequestInit = {}, timeoutMs = 35_000): Promise<T> {
  const deadline = withDeadline(init.signal, timeoutMs);
  let response: Response;
  let rawText = "";
  try {
    response = await fetch(path, {
      ...init,
      headers: { ...init.headers, Authorization: `Bearer ${token}` },
      signal: deadline.signal,
    });
    // Keep cancellation and the per-request deadline active through body consumption.
    rawText = await response.text();
  } catch (cause) {
    if (init.signal?.aborted) throw cause;
    throw new ApiError(0, "The gateway cannot be reached.");
  } finally {
    deadline.clear();
  }
  let body: unknown = null;
  if (rawText) {
    try {
      body = JSON.parse(rawText);
    } catch {
      // A non-JSON body: the status says enough.
    }
  }
  // A command that failed at the device answers 502 with a full result.
  if (response.ok || (body !== null && typeof body === "object" && "status" in body)) {
    return body as T;
  }
  const message =
    body !== null && typeof body === "object" && "error" in body
      ? String((body as { error: unknown }).error)
      : `HTTP ${response.status}`;
  const code =
    body !== null && typeof body === "object" && "code" in body && typeof (body as { code: unknown }).code === "string"
      ? (body as { code: string }).code
      : undefined;
  const details = body && typeof body === "object" ? (body as Record<string, unknown>) : undefined;
  throw new ApiError(response.status, message, code, details);
}

export interface Candidate {
  id: string;
  kind: string;
  model: string;
  firmware: string;
  source?: "lan" | "tcp";
  hostname?: string | null;
}

export interface Pairing {
  id: string;
  instance: string;
  name: string;
}

export type ReleaseStage = "draft" | "canary" | "active" | "withdrawn";
export type UpdatePolicy = "auto" | "canary" | "hold";

export interface AgentRelease {
  id: string;
  version: string;
  platform: string;
  size: number;
  sha256: string;
  manifest: string;
  signature: string;
  key_id: string;
  state: ReleaseStage;
  notes: string;
  created_at: number;
  created_by: string;
}

export interface ReleasesResponse {
  releases: AgentRelease[];
  key_ids: string[];
  targets: string[];
}

export interface ComputerUpdate {
  enrollment: string;
  instance: string;
  device_id: number | null;
  name: string;
  version: string | null;
  platform: string | null;
  key_ids: string[];
  mode: "auto" | "notify" | "off" | "manual" | null;
  policy: UpdatePolicy;
  state: "idle" | "available" | "downloading" | "staged" | "probation" | "applied" | "failed" | "rolled-back" | null;
  subject: string | null;
  code: string | null;
  offered_version: string | null;
  eligible_version: string | null;
  last_check_at: number | null;
  changed_at: number | null;
}

export interface UpdateEvent {
  seq: string;
  at: number;
  principal: string;
  op: string;
  release_id: string | null;
  enrollment: string | null;
  detail: string;
}

export const api = {
  locations: (token: string, signal: AbortSignal) =>
    request<Catalog>(token, "/api/v1/locations", { signal }),

  changeLocation: (token: string, revision: number, change: LocationChange) =>
    request<{ revision: number; changed: boolean; id: number }>(token, "/api/v1/locations", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ revision, ...change }),
    }),

  locationAudit: (token: string, signal: AbortSignal) =>
    request<{ events: LocationEvent[] }>(token, "/api/v1/locations/audit?limit=100", { signal }),

  locationAuditPage: (
    token: string,
    opts: { limit?: number; place?: string; before?: number; after?: number } = {},
    signal?: AbortSignal,
  ) => {
    const q = new URLSearchParams();
    if (opts.limit !== undefined) q.set("limit", String(opts.limit));
    if (opts.place !== undefined) q.set("place", opts.place);
    if (opts.before !== undefined) q.set("before", String(opts.before));
    if (opts.after !== undefined) q.set("after", String(opts.after));
    const qs = q.toString();
    return request<{ events: LocationEvent[]; next_before?: number | null }>(
      token,
      `/api/v1/locations/audit${qs ? `?${qs}` : ""}`,
      { signal },
    );
  },

  locationPlacements: (
    token: string,
    opts: { device_id?: number; place?: string; from?: number; to?: number },
    signal?: AbortSignal,
  ) => {
    const q = new URLSearchParams();
    if (opts.device_id !== undefined) q.set("device_id", String(opts.device_id));
    if (opts.place !== undefined) q.set("place", opts.place);
    if (opts.from !== undefined) q.set("from", String(opts.from));
    if (opts.to !== undefined) q.set("to", String(opts.to));
    return request<PlacePlacementsResponse>(token, `/api/v1/locations/placements?${q.toString()}`, { signal });
  },

  placeTelemetryBuckets: async (
    token: string,
    opts: {
      place: string;
      capabilities?: readonly string[];
      ratios?: readonly string[];
      from: number;
      to: number;
      buckets: number;
      after_device?: number;
    },
    signal?: AbortSignal,
  ): Promise<PlaceTelemetryBucketsResponse> => {
    const fetchPage = (afterDevice?: number) => {
      const q = new URLSearchParams();
      q.set("place", opts.place);
      if (opts.capabilities?.length) q.set("capabilities", opts.capabilities.join(","));
      if (opts.ratios?.length) q.set("ratios", opts.ratios.join(","));
      q.set("from", String(opts.from));
      q.set("to", String(opts.to));
      q.set("buckets", String(opts.buckets));
      if (afterDevice !== undefined) q.set("after_device", String(afterDevice));
      return request<PlaceTelemetryBucketsResponse>(token, `/api/v1/locations/telemetry?${q.toString()}`, { signal });
    };
    const first = await fetchPage(opts.after_device);
    if (opts.after_device !== undefined || first.next_after_device === null) return first;
    const devices = [...first.devices];
    let cursor: number | null = first.next_after_device;
    while (cursor !== null) {
      const next = await fetchPage(cursor);
      devices.push(...next.devices);
      cursor = next.next_after_device;
    }
    return { ...first, devices, next_after_device: null };
  },

  placeTelemetryPoints: async (
    token: string,
    opts: {
      place: string;
      capabilities?: readonly string[];
      ratios?: readonly string[];
      at: readonly number[];
      max_age_ms?: number;
      after_device?: number;
    },
    signal?: AbortSignal,
  ): Promise<PlaceTelemetryPointsResponse> => {
    const fetchPage = (afterDevice?: number) => {
      const q = new URLSearchParams();
      q.set("place", opts.place);
      if (opts.capabilities?.length) q.set("capabilities", opts.capabilities.join(","));
      if (opts.ratios?.length) q.set("ratios", opts.ratios.join(","));
      q.set("at", opts.at.join(","));
      if (opts.max_age_ms !== undefined) q.set("max_age_ms", String(opts.max_age_ms));
      if (afterDevice !== undefined) q.set("after_device", String(afterDevice));
      return request<PlaceTelemetryPointsResponse>(token, `/api/v1/locations/telemetry?${q.toString()}`, { signal });
    };
    const first = await fetchPage(opts.after_device);
    if (opts.after_device !== undefined || first.next_after_device === null) return first;
    const byAt = new Map(first.moments.map((m) => [m.at, { at: m.at, devices: [...m.devices] }]));
    let cursor: number | null = first.next_after_device;
    while (cursor !== null) {
      const next = await fetchPage(cursor);
      for (const m of next.moments) {
        const existing = byAt.get(m.at);
        if (existing) existing.devices.push(...m.devices);
        else byAt.set(m.at, { at: m.at, devices: [...m.devices] });
      }
      cursor = next.next_after_device;
    }
    return { ...first, moments: first.moments.map((m) => byAt.get(m.at) ?? m), next_after_device: null };
  },

  deviceMeasurements: (
    token: string,
    deviceId: number,
    opts: { from?: number; to?: number } = {},
    signal?: AbortSignal,
  ) => {
    const q = new URLSearchParams();
    if (opts.from !== undefined) q.set("from", String(opts.from));
    if (opts.to !== undefined) q.set("to", String(opts.to));
    const qs = q.toString();
    return request<DeviceMeasurementsResponse>(
      token,
      `/api/v1/devices/${deviceId}/measurements${qs ? `?${qs}` : ""}`,
      { signal },
    );
  },

  placeMany: (token: string, revision: number, placements: PlaceManyEntry[]) =>
    request<PlaceManyResponse>(token, "/api/v1/locations", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ op: "place_many", revision, placements }),
    }),

  provisioning: (token: string, signal: AbortSignal) =>
    request<{ discovered: Candidate[]; paired: Pairing[]; agent_updates?: boolean }>(token, "/api/v1/provisioning", { signal }),

  agentReleases: (token: string, signal?: AbortSignal) =>
    request<ReleasesResponse>(token, "/api/v1/agent-releases", { signal }),

  uploadAgentRelease: (token: string, file: File, manifest: string, signature: string, signal?: AbortSignal) =>
    request<{ release: AgentRelease }>(
      token,
      "/api/v1/agent-releases",
      {
        method: "POST",
        headers: {
          "Content-Type": "application/octet-stream",
          "X-Penatia-Manifest": manifest,
          "X-Penatia-Signature": signature,
        },
        body: file,
        signal,
      },
      150_000,
    ),

  patchAgentRelease: (
    token: string,
    id: string,
    body: { expected_state: ReleaseStage; state?: ReleaseStage; notes?: string },
    signal?: AbortSignal,
  ) =>
    request<{ release: AgentRelease }>(token, "/api/v1/agent-releases/" + encodeURIComponent(id), {
      method: "PATCH",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
      signal,
    }),

  deleteAgentRelease: (token: string, id: string, signal?: AbortSignal) =>
    request<{ deleted: string }>(token, "/api/v1/agent-releases/" + encodeURIComponent(id), {
      method: "DELETE",
      signal,
    }),

  agentUpdates: (token: string, signal?: AbortSignal) =>
    request<{ computers: ComputerUpdate[] }>(token, "/api/v1/agent-updates", { signal }).then((r) => r.computers),

  setAgentUpdatePolicy: (
    token: string,
    enrollment: string,
    expected_policy: UpdatePolicy,
    policy: UpdatePolicy,
    signal?: AbortSignal,
  ) =>
    request<{ computer: ComputerUpdate }>(token, "/api/v1/agent-updates/" + encodeURIComponent(enrollment), {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ expected_policy, policy }),
      signal,
    }).then((r) => r.computer),

  agentUpdateAudit: (token: string, limit = 50, signal?: AbortSignal) =>
    request<{ events: UpdateEvent[] }>(token, `/api/v1/agent-updates/audit?limit=${limit}`, { signal }).then(
      (r) => r.events,
    ),

  adopt: (token: string, { id, kind }: Candidate, name: string) =>
    request<{ id: string }>(token, "/api/v1/provisioning", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ id, kind, name }),
    }),

  remove: (token: string, id: string) =>
    request<{ removed: string }>(token, "/api/v1/provisioning/" + encodeURIComponent(id), { method: "DELETE" }),

  devices: (token: string, signal?: AbortSignal) =>
    request<{ devices: Device[] }>(token, "/api/v1/devices", { signal }).then((r) => r.devices),

  telemetry: (
    token: string,
    device: number,
    capabilities: string[],
    from: number,
    to: number,
    buckets: number,
    signal?: AbortSignal,
    timeoutMs?: number,
    expected?: ExpectedTelemetry,
  ) => {
    const query = new URLSearchParams({
      capabilities: capabilities.join(","),
      from: String(from),
      to: String(to),
      buckets: String(buckets),
      format: "compact-v1",
    });
    const check: ExpectedTelemetry | undefined =
      expected ??
      (to > from && buckets > 0
        ? { device, from, to, buckets, bucketMs: (to - from) / buckets }
        : undefined);
    return request<unknown>(token, `/api/v1/devices/${device}/telemetry?${query}`, { signal }, timeoutMs).then(
      (raw) => decodeTelemetry(raw, check),
    );
  },

  audit: (token: string, device: number, signal?: AbortSignal) =>
    request<{ audit: AuditRecord[] }>(token, `/api/v1/audit?device=${device}&limit=40`, { signal }).then(
      (r) => r.audit,
    ),

  set: (token: string, device: number, endpoint: number, capability: string, value: Scalar) =>
    request<CommandResult>(token, "/api/v1/commands", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ device, endpoint, capability, value, wait_ms: 8000 }),
    }),
};
