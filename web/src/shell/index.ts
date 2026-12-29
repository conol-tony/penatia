// Public shell hook and slot component (CONTRACT.md §5.1).

import { createElement, useCallback, useEffect, useRef, useState } from "react";
import { publishShellHost } from "./expose";
import { claimsForState, type LoaderEnv, type LoaderSnapshot, ModuleSession } from "./loader";
import type {
  PageSlotProps,
  RailSlotProps,
  ShellModuleHandle,
  TabsSlotProps,
  TopBarSlotProps,
} from "./types";

function browserLoadStyle(styleUrl: string, signal: AbortSignal): Promise<() => void> {
  return new Promise((resolve, reject) => {
    if (signal.aborted) {
      reject(new Error("aborted"));
      return;
    }
    const link = document.createElement("link");
    link.rel = "stylesheet";
    link.href = styleUrl;
    let settled = false;
    const remove = () => {
      link.remove();
    };
    const cleanupListeners = () => {
      link.removeEventListener("load", onLoad);
      link.removeEventListener("error", onError);
      signal.removeEventListener("abort", onAbort);
    };
    const onLoad = () => {
      if (settled) return;
      settled = true;
      cleanupListeners();
      resolve(remove);
    };
    const onError = () => {
      if (settled) return;
      settled = true;
      cleanupListeners();
      remove();
      reject(new Error("style load failed"));
    };
    const onAbort = () => {
      if (settled) return;
      settled = true;
      cleanupListeners();
      remove();
      reject(new Error("aborted"));
    };
    // Attach listeners before inserting into the document (CONTRACT.md §5.1).
    link.addEventListener("load", onLoad);
    link.addEventListener("error", onError);
    signal.addEventListener("abort", onAbort, { once: true });
    document.head.appendChild(link);
  });
}

function createBrowserEnv(): LoaderEnv {
  return {
    origin: window.location.origin,
    fetchImpl: window.fetch.bind(window),
    importModule: (scriptUrl: string) => import(/* @vite-ignore */ scriptUrl),
    loadStyle: browserLoadStyle,
    publishHost: publishShellHost,
  };
}

interface ActiveEntry {
  session: ModuleSession;
  detached: boolean;
}

const activeByToken = new Map<string, ActiveEntry>();

function invalidateOtherTokens(keepToken: string) {
  for (const [tok, entry] of [...activeByToken.entries()]) {
    if (tok !== keepToken) {
      activeByToken.delete(tok);
      entry.detached = true;
      entry.session.invalidate();
    }
  }
}

const PENDING_SNAPSHOT: LoaderSnapshot = { state: "pending", module: null, generation: 0 };

export function useShellModule(token: string, onUnauthorized: () => void): ShellModuleHandle {
  const onUnauthRef = useRef(onUnauthorized);
  onUnauthRef.current = onUnauthorized;

  const sessionRef = useRef<{ token: string; session: ModuleSession } | null>(null);
  const [bound, setBound] = useState<{ token: string; snap: LoaderSnapshot }>(() => {
    const existing = activeByToken.get(token);
    return { token, snap: existing ? existing.session.snapshot() : PENDING_SNAPSHOT };
  });

  // Synchronously hide any previous token's module before the effect runs on in-place token replacement.
  const activeSnap: LoaderSnapshot =
    bound.token === token
      ? bound.snap
      : (activeByToken.get(token)?.session.snapshot() ?? PENDING_SNAPSHOT);

  // Counts the retries of one token; a new token starts again at zero.
  const [attempt, setAttempt] = useState({ token, count: 0 });
  const attempts = attempt.token === token ? attempt.count : 0;

  useEffect(() => {
    invalidateOtherTokens(token);

    let entry = activeByToken.get(token);
    if (!entry) {
      const session = new ModuleSession(token, () => onUnauthRef.current(), createBrowserEnv());
      entry = { session, detached: false };
      activeByToken.set(token, entry);
      void session.start();
    } else {
      entry.detached = false;
    }

    const session = entry.session;
    sessionRef.current = { token, session };
    setBound({ token, snap: session.snapshot() });
    const unsub = session.subscribe((nextSnap) => {
      if (sessionRef.current?.session === session) {
        setBound({ token, snap: nextSnap });
      }
    });

    return () => {
      unsub();
      const cur = activeByToken.get(token);
      if (cur && cur.session === session) {
        cur.detached = true;
        // Coalesce StrictMode synchronous effect replay while still disposing
        // before any macrotask or user event on real unmount/sign-out.
        queueMicrotask(() => {
          const latest = activeByToken.get(token);
          if (latest && latest.session === session && latest.detached) {
            activeByToken.delete(token);
            session.invalidate();
          }
        });
      }
    };
  }, [token, attempts]);

  const retry = useCallback(() => {
    if (activeByToken.get(token)?.session.snapshot().state !== "unavailable") return;
    activeByToken.delete(token);
    setAttempt((prev) => ({ token, count: prev.token === token ? prev.count + 1 : 1 }));
  }, [token]);

  const onGone = useCallback(() => {
    const ref = sessionRef.current;
    if (!ref || ref.token !== token) return;
    const cur = activeByToken.get(token);
    if (cur && cur.session === ref.session) {
      activeByToken.delete(token);
    }
    ref.session.invalidate();
    setBound({ token, snap: ref.session.snapshot() });
  }, [token]);

  const claims = useCallback(
    (hash: string) => claimsForState(activeSnap.state, activeSnap.module, hash),
    [activeSnap.state, activeSnap.module],
  );

  return {
    state: activeSnap.state,
    home: activeSnap.state === "loaded" && activeSnap.module ? activeSnap.module.home : null,
    claims,
    module: activeSnap.state === "loaded" ? activeSnap.module : null,
    generation: activeSnap.generation,
    retrying: activeSnap.state === "pending" && attempts > 0,
    retry,
    onGone,
  };
}

type ModuleSlotProps =
  | ({ shell: ShellModuleHandle; name: "topBar" } & Omit<TopBarSlotProps, "onGone">)
  | ({ shell: ShellModuleHandle; name: "rail" } & Omit<RailSlotProps, "onGone">)
  | ({ shell: ShellModuleHandle; name: "page" } & Omit<PageSlotProps, "onGone">)
  | ({ shell: ShellModuleHandle; name: "tabs" } & Omit<TabsSlotProps, "onGone">);

/** What stands in for the page while the gateway cannot say whether there is one. */
function UnavailablePage({ shell }: { shell: ShellModuleHandle }) {
  return createElement(
    "section",
    { className: "empty panel", role: "alert" },
    createElement("h1", null, "This page could not be loaded"),
    createElement("p", { className: "quiet" }, "The gateway cannot answer this request right now. Device pages still work."),
    // The button stays in place while the answer is on its way, so it keeps the keyboard focus.
    createElement(
      "button",
      { type: "button", className: "button", "aria-disabled": shell.retrying || undefined, onClick: shell.retry },
      shell.retrying ? "Retrying…" : "Retry",
    ),
  );
}

export function ModuleSlot(props: ModuleSlotProps) {
  const { shell, name } = props;
  if (name === "page" && (shell.state === "unavailable" || shell.retrying)) {
    return createElement(UnavailablePage, { shell });
  }
  if (shell.state === "pending") {
    return name === "page" ? createElement("p", { className: "quiet" }, "Loading…") : null;
  }
  if (shell.state !== "loaded" || !shell.module) {
    return null;
  }
  if (name === "page") {
    return createElement(shell.module.slots.page, {
      token: props.token,
      hash: props.hash,
      devices: props.devices,
      healthOf: props.healthOf,
      connected: props.connected,
      now: props.now,
      onUnauthorized: props.onUnauthorized,
      onGone: shell.onGone,
    });
  }
  if (name === "topBar") {
    const Comp = shell.module.slots.topBar;
    if (!Comp) return null;
    return createElement(Comp, {
      token: props.token,
      devices: props.devices,
      healthOf: props.healthOf,
      connected: props.connected,
      now: props.now,
      onGone: shell.onGone,
    });
  }
  if (name === "rail") {
    const Comp = shell.module.slots.rail;
    if (!Comp) return null;
    return createElement(Comp, { hash: props.hash, onGone: shell.onGone });
  }
  const Comp = shell.module.slots.tabs;
  if (!Comp) return null;
  return createElement(Comp, {
    hash: props.hash,
    devices: props.devices,
    healthOf: props.healthOf,
    connected: props.connected,
    updates: props.updates,
    onGone: shell.onGone,
  });
}

export type { ShellModule, ShellModuleHandle, ShellModuleSlots, ShellModuleState } from "./types";
