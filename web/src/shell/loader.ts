// Generic module discovery, validation, asset loading and generation-safe disposal.
// Pure erasable TypeScript so unit tests can exercise every discovery and race case directly.

import { firstHashSegment, pendingClaimsHash } from "./routes.ts";
import type { ModuleDescriptor, ShellModule, ShellModuleState } from "./types.ts";

export const DISCOVERY_PATH = "/api/v1/modules";
/** Longer than the 4 s after which the gateway answers 503 for a database that hangs. */
export const DISCOVERY_TIMEOUT_MS = 8_000;
export const ASSET_TIMEOUT_MS = 10_000;

const SCRIPT_PATH_RE = /^\/api\/v1\/modules\/a\/([0-9a-f]{64})\/module\.js$/;

/** Validate a same-origin M1 module descriptor strictly per CONTRACT.md §5.1. */
export function parseModuleDescriptor(body: unknown, baseOrigin: string): ModuleDescriptor | null {
  if (!body || typeof body !== "object" || Array.isArray(body)) return null;
  const modules = (body as { modules?: unknown }).modules;
  if (!Array.isArray(modules) || modules.length === 0) return null;
  const first = modules[0];
  if (!first || typeof first !== "object" || Array.isArray(first)) return null;

  const id = (first as { id?: unknown }).id;
  const script = (first as { script?: unknown }).script;
  const style = (first as { style?: unknown }).style;

  if (typeof id !== "string" || id.trim().length === 0) return null;
  if (typeof script !== "string") return null;

  const scriptMatch = SCRIPT_PATH_RE.exec(script);
  if (!scriptMatch) return null;
  const ticket = scriptMatch[1]!;

  try {
    const resolved = new URL(script, baseOrigin);
    if (resolved.origin !== baseOrigin || resolved.pathname !== script || resolved.search !== "" || resolved.hash !== "") {
      return null;
    }
  } catch {
    return null;
  }

  let validStyle: string | null = null;
  if (style === null || style === undefined) {
    if (style === undefined) return null;
    validStyle = null;
  } else if (typeof style === "string") {
    const expectedStyle = `/api/v1/modules/a/${ticket}/module.css`;
    if (style !== expectedStyle) return null;
    try {
      const resolvedStyle = new URL(style, baseOrigin);
      if (
        resolvedStyle.origin !== baseOrigin ||
        resolvedStyle.pathname !== style ||
        resolvedStyle.search !== "" ||
        resolvedStyle.hash !== ""
      ) {
        return null;
      }
    } catch {
      return null;
    }
    validStyle = style;
  } else {
    return null;
  }

  return { id, script, style: validStyle };
}

/** Only this body says that there is no module for the login. Any other body without a valid module is a failure. */
export function isEmptyModuleList(body: unknown): boolean {
  const modules = body && typeof body === "object" ? (body as { modules?: unknown }).modules : undefined;
  return Array.isArray(modules) && modules.length === 0;
}

/** Validate the loaded ES module's default export contract, including optional slots. */
export function isValidShellModule(candidate: unknown): candidate is ShellModule {
  if (!candidate || typeof candidate !== "object") return false;
  const m = candidate as Partial<ShellModule>;
  if (
    typeof m.id !== "string" ||
    m.id.length === 0 ||
    typeof m.home !== "string" ||
    !m.home.startsWith("#/") ||
    typeof m.claims !== "function" ||
    typeof m.dispose !== "function" ||
    !m.slots ||
    typeof m.slots !== "object" ||
    typeof m.slots.page !== "function"
  ) {
    return false;
  }
  const slots = m.slots as unknown as Record<string, unknown>;
  for (const opt of ["topBar", "rail", "tabs"]) {
    if (slots[opt] !== undefined && typeof slots[opt] !== "function") {
      return false;
    }
  }
  return true;
}

/** Pause before attempt `count + 1` that nobody asked for, after `count` further attempts failed. */
export function retryDelayMs(count: number): number {
  return Math.min(60_000, 15_000 * 2 ** count);
}

/** Compute whether a hash is claimed in a given loader state. */
export function claimsForState(state: ShellModuleState, mod: ShellModule | null, hash: string): boolean {
  if (state === "loaded" && mod) {
    try {
      return Boolean(mod.claims(hash));
    } catch {
      return false;
    }
  }
  if (state === "pending") return pendingClaimsHash(hash);
  // Without a hash the person asked for no particular page: the shell shows its own first page.
  if (state === "unavailable") return firstHashSegment(hash) !== "" && pendingClaimsHash(hash);
  return false;
}

export interface LoaderEnv {
  origin: string;
  fetchImpl: typeof fetch;
  importModule: (scriptUrl: string) => Promise<{ default?: unknown }>;
  loadStyle: (styleUrl: string, signal: AbortSignal) => Promise<() => void>;
  publishHost: () => void;
  clearPrivateHistory?: () => void;
  discoveryTimeoutMs?: number;
  assetTimeoutMs?: number;
}

export interface LoaderSnapshot {
  state: ShellModuleState;
  module: ShellModule | null;
  generation: number;
}

export type SnapshotListener = (snapshot: LoaderSnapshot) => void;

let nextGenerationId = 1;

/**
 * Manages one token generation's module discovery, asset loading and disposal.
 * Every async completion checks `alive` before mutating state or mounting;
 * late JS imports are disposed immediately and never mounted.
 */
export class ModuleSession {
  readonly generation: number;
  private readonly token: string;
  private readonly onUnauthorized: () => void;
  private readonly env: LoaderEnv;
  private state: ShellModuleState = "pending";
  private mod: ShellModule | null = null;
  private disposed = false;
  private modDisposed = false;
  private discoveryAbort = new AbortController();
  private assetAbort = new AbortController();
  private removeStyle: (() => void) | null = null;
  private timers: ReturnType<typeof setTimeout>[] = [];
  private listeners = new Set<SnapshotListener>();

  constructor(token: string, onUnauthorized: () => void, env: LoaderEnv) {
    this.token = token;
    this.onUnauthorized = onUnauthorized;
    this.env = env;
    this.generation = nextGenerationId++;
  }

  snapshot(): LoaderSnapshot {
    return { state: this.state, module: this.mod, generation: this.generation };
  }

  subscribe(listener: SnapshotListener): () => void {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  private emit() {
    const snap = this.snapshot();
    for (const listener of this.listeners) listener(snap);
  }

  private clearTimers() {
    for (const t of this.timers) clearTimeout(t);
    this.timers = [];
  }

  private safeDisposeModule(m: ShellModule | null) {
    if (!m) return;
    if (m === this.mod) {
      if (this.modDisposed) return;
      this.modDisposed = true;
    }
    try {
      m.dispose();
    } catch {
      // Disposal must never throw into the shell.
    }
  }

  private cleanupAssets() {
    this.clearTimers();
    this.discoveryAbort.abort();
    this.assetAbort.abort();
    if (this.removeStyle) {
      const fn = this.removeStyle;
      this.removeStyle = null;
      try {
        fn();
      } catch {
        // Ignore DOM cleanup errors.
      }
    }
  }

  /** Synchronously transition to `none`, hide slots, abort, unload CSS and dispose module. */
  invalidate() {
    if (this.disposed) return;
    this.disposed = true;
    const prevMod = this.mod;
    const wasActive = this.state !== "none" || prevMod !== null;
    this.state = "none";
    this.mod = null;
    this.cleanupAssets();
    this.safeDisposeModule(prevMod);
    try {
      this.env.clearPrivateHistory?.();
    } catch {
      // Ignore history errors.
    }
    if (wasActive) this.emit();
  }

  /**
   * End without a module. `none` is an answer: there is no module for this token. Everything that prevents an
   * answer, or a module that was announced from loading, is `unavailable`, so that the shell can say so.
   */
  private fail(state: "none" | "unavailable") {
    if (this.disposed) return;
    this.disposed = true;
    const prevMod = this.mod;
    this.state = state;
    this.mod = null;
    this.cleanupAssets();
    this.safeDisposeModule(prevMod);
    this.emit();
  }

  start(): Promise<LoaderSnapshot> {
    return this.run().then(() => this.snapshot());
  }

  private async run(): Promise<void> {
    const discoveryMs = this.env.discoveryTimeoutMs ?? DISCOVERY_TIMEOUT_MS;
    const assetMs = this.env.assetTimeoutMs ?? ASSET_TIMEOUT_MS;

    // Step 1: M1 discovery with bearer token and bounded timeout.
    const discoveryTimer = setTimeout(() => {
      this.discoveryAbort.abort();
    }, discoveryMs);
    this.timers.push(discoveryTimer);

    let response: Response;
    let rawText = "";
    try {
      response = await this.env.fetchImpl(DISCOVERY_PATH, {
        method: "GET",
        headers: { Authorization: `Bearer ${this.token}` },
        cache: "no-store",
        signal: this.discoveryAbort.signal,
      });
      if (this.disposed) return;

      // Another origin answered (a sign-in page of a proxy, for example): that is no answer of the gateway.
      if (response.url) {
        try {
          const finalUrl = new URL(response.url, this.env.origin);
          if (finalUrl.origin !== this.env.origin) {
            this.fail("unavailable");
            return;
          }
        } catch {
          this.fail("unavailable");
          return;
        }
      }

      if (response.status === 401) {
        this.fail("none");
        this.onUnauthorized();
        return;
      }

      if (response.status !== 200) {
        this.fail(response.status === 404 ? "none" : "unavailable");
        return;
      }

      rawText = await response.text();
    } catch {
      this.fail("unavailable");
      return;
    } finally {
      clearTimeout(discoveryTimer);
    }

    if (this.disposed) return;

    let parsed: unknown;
    try {
      parsed = JSON.parse(rawText);
    } catch {
      this.fail("unavailable");
      return;
    }

    const descriptor = parseModuleDescriptor(parsed, this.env.origin);
    if (!descriptor) {
      this.fail(isEmptyModuleList(parsed) ? "none" : "unavailable");
      return;
    }

    // Step 2: Publish host object before importing private module, then load JS + optional CSS within 10 s.
    try {
      this.env.publishHost();
    } catch {
      this.fail("unavailable");
      return;
    }

    let assetTimedOut = false;
    const assetTimer = setTimeout(() => {
      assetTimedOut = true;
      this.assetAbort.abort();
      this.fail("unavailable");
    }, assetMs);
    this.timers.push(assetTimer);

    const scriptPromise = this.env
      .importModule(descriptor.script)
      .then((ns) => ({ ok: true as const, value: ns?.default }))
      .catch(() => ({ ok: false as const, value: undefined }));

    const stylePromise: Promise<{ ok: boolean; remove: (() => void) | null }> = descriptor.style
      ? this.env
          .loadStyle(descriptor.style, this.assetAbort.signal)
          .then((remove) => {
            if (this.disposed) {
              try {
                remove();
              } catch {
                // Ignore cleanup errors.
              }
              return { ok: false, remove: null };
            }
            this.removeStyle = remove;
            return { ok: true, remove };
          })
          .catch(() => ({ ok: false, remove: null }))
      : Promise.resolve({ ok: true, remove: null });

    const [scriptRes, styleRes] = await Promise.all([scriptPromise, stylePromise]);
    clearTimeout(assetTimer);

    const candidate = scriptRes.ok ? scriptRes.value : undefined;
    const validMod = isValidShellModule(candidate) ? candidate : null;

    // Late completion after disposal, timeout or CSS failure: dispose the loaded module immediately.
    if (this.disposed || assetTimedOut || !styleRes.ok || !validMod) {
      if (validMod) {
        this.safeDisposeModule(validMod);
      } else if (candidate && typeof (candidate as { dispose?: unknown }).dispose === "function") {
        try {
          (candidate as { dispose: () => void }).dispose();
        } catch {
          // Ignore.
        }
      }
      this.fail("unavailable");
      return;
    }

    // Both assets succeeded for this live generation.
    this.mod = validMod;
    this.state = "loaded";
    this.emit();
  }
}
