// Public shell hook and slot component (CONTRACT.md §5.1).

import { createElement, useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { publishShellHost } from "./expose";
import { claimsForState, type LoaderEnv, type LoaderSnapshot, ModuleSession, retryDelayMs } from "./loader";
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

  // Counts the further attempts of one token; a new token starts again at zero.
  const [attempt, setAttempt] = useState({ token, count: 0, asked: false });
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

  const again = useCallback((asked: boolean) => {
    const state = activeByToken.get(token)?.session.snapshot().state;
    if (state === "unavailable") {
      activeByToken.delete(token);
      setAttempt((prev) => ({ token, count: prev.token === token ? prev.count + 1 : 1, asked }));
    } else if (state === "pending" && asked) {
      // An attempt is on its way already; from now on the person waits for it.
      setAttempt((prev) => (prev.token === token ? { ...prev, asked } : prev));
    }
  }, [token]);
  const retry = useCallback(() => again(true), [again]);

  // While it is unavailable, ask again from time to time, and at once when the person or the network comes back.
  const unavailable = activeSnap.state === "unavailable";
  useEffect(() => {
    if (!unavailable) return;
    const next = () => {
      if (document.visibilityState !== "hidden") again(false);
    };
    const timer = setTimeout(next, retryDelayMs(attempts));
    document.addEventListener("visibilitychange", next);
    window.addEventListener("online", next);
    return () => {
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", next);
      window.removeEventListener("online", next);
    };
  }, [unavailable, attempts, again]);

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

  const failed = unavailable || (activeSnap.state === "pending" && attempts > 0);
  // A further attempt claims what the failed one did, so the page does not change under the reader.
  const claims = useCallback(
    (hash: string) => claimsForState(failed ? "unavailable" : activeSnap.state, activeSnap.module, hash),
    [failed, activeSnap.state, activeSnap.module],
  );

  const home = activeSnap.state === "loaded" && activeSnap.module ? activeSnap.module.home : null;
  return {
    state: activeSnap.state,
    home,
    // After a failed start the person reads the shell's first page. An attempt nobody asked for must not replace it.
    start: attempts > 0 && !attempt.asked ? null : home,
    claims,
    module: activeSnap.state === "loaded" ? activeSnap.module : null,
    generation: activeSnap.generation,
    failed,
    retrying: activeSnap.state === "pending" && attempts > 0 && attempt.asked,
    retry,
    onGone,
  };
}

type ModuleSlotProps =
  | ({ shell: ShellModuleHandle; name: "topBar" } & Omit<TopBarSlotProps, "onGone">)
  | ({ shell: ShellModuleHandle; name: "rail" } & Omit<RailSlotProps, "onGone">)
  | ({ shell: ShellModuleHandle; name: "page" } & Omit<PageSlotProps, "onGone">)
  | ({ shell: ShellModuleHandle; name: "tabs" } & Omit<TabsSlotProps, "onGone">);

/** The main part of the app outlives every page in it, so the next Tab goes on in whatever page appears. */
export function focusMain() {
  const main = document.querySelector("main");
  if (!main || (document.activeElement && document.activeElement !== document.body)) return;
  main.tabIndex = -1;
  main.style.outline = "none";
  main.addEventListener("blur", () => {
    main.removeAttribute("tabindex");
    main.style.outline = "";
  }, { once: true });
  main.focus({ preventScroll: true });
}

function RetryButton({ shell }: { shell: ShellModuleHandle }) {
  const ref = useRef<HTMLButtonElement>(null);
  // The button goes away when an attempt succeeds. The keyboard focus must not go with it.
  useLayoutEffect(() => {
    const button = ref.current;
    return () => {
      if (button && document.activeElement === button) queueMicrotask(focusMain);
    };
  }, []);
  // It stays in place while the answer is on its way, so it keeps the focus.
  return createElement(
    "button",
    { ref, type: "button", className: "button", "aria-disabled": shell.retrying || undefined, onClick: shell.retry },
    shell.retrying ? "Retrying…" : "Retry",
  );
}

/** Stands in for the page while nobody can say whether there is one. */
function UnavailablePage({ shell }: { shell: ShellModuleHandle }) {
  return createElement(
    "section",
    { className: "empty panel" },
    createElement(
      "div",
      { role: "alert" },
      createElement("h1", null, "This page could not be loaded"),
      createElement("p", { className: "quiet" }, "The gateway did not answer this request as expected. The app tries again by itself."),
    ),
    createElement(RetryButton, { shell }),
  );
}

/** The same on the shell's own pages: a row of its own above them, so it never covers a chart or a control. */
function UnavailableNotice({ shell }: { shell: ShellModuleHandle }) {
  return createElement(
    "div",
    {
      className: "notice",
      style: {
        gridColumn: "1 / -1",
        order: -1,
        // One low line: on a phone the first screen keeps showing what it is for.
        padding: "0 14px",
        marginBottom: -8,
        display: "flex",
        alignItems: "center",
        justifyContent: "space-between",
        gap: 12,
      },
    },
    createElement("span", { role: "status" }, "Part of this app could not be loaded."),
    createElement(RetryButton, { shell }),
  );
}

export function ModuleSlot(props: ModuleSlotProps) {
  const { shell, name } = props;
  if (shell.failed) {
    if (name === "page") return createElement(UnavailablePage, { shell });
    // The tabs slot is the last one in the shell. The page itself says it where the page is missing.
    return name === "tabs" && !shell.claims(props.hash) ? createElement(UnavailableNotice, { shell }) : null;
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
