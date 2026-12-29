// Privacy preference ("Hide amounts") and opaque in-memory history view state
// (CONTRACT.md §5.1 & §5.2). Never writes Insights data or search text to storage or history.state.

const HIDE_SESSION_KEY = "penatia.insights.hide";

export interface ViewMemory {
  /** Personal search text (kept in memory only; cleared when Hide amounts is switched on). */
  search?: string;
  /** Activity expanded repository id (kept in memory only). */
  openRepo?: string;
}

const memoryByKey = new Map<string, ViewMemory>();
/** Keys minted by this module instance only, so late disposal never scrubs another session's history.state. */
const ownedKeys = new Set<string>();

function randomOpaqueKey(): string {
  const bytes = new Uint8Array(12);
  globalThis.crypto?.getRandomValues(bytes);
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}

export function readHidePreference(): boolean {
  try {
    return window.sessionStorage.getItem(HIDE_SESSION_KEY) === "1";
  } catch {
    return false;
  }
}

export function writeHidePreference(hide: boolean): void {
  try {
    if (hide) window.sessionStorage.setItem(HIDE_SESSION_KEY, "1");
    else window.sessionStorage.removeItem(HIDE_SESSION_KEY);
  } catch {
    // Session storage unavailable.
  }
}

/** Return the opaque key from current history.state if owned by this instance, or mint a new one. */
export function ensureHistoryMemoryKey(): string {
  try {
    const existing = window.history.state as { ins?: unknown } | null;
    if (
      existing &&
      typeof existing === "object" &&
      typeof existing.ins === "string" &&
      existing.ins.length > 0 &&
      ownedKeys.has(existing.ins)
    ) {
      return existing.ins;
    }
    const key = randomOpaqueKey();
    ownedKeys.add(key);
    window.history.replaceState({ ins: key }, "", window.location.href);
    return key;
  } catch {
    return "";
  }
}

export function readCurrentViewMemory(): ViewMemory {
  try {
    const st = window.history.state as { ins?: unknown } | null;
    if (!st || typeof st !== "object" || typeof st.ins !== "string" || !ownedKeys.has(st.ins)) return {};
    return memoryByKey.get(st.ins) ?? {};
  } catch {
    return {};
  }
}

export function writeCurrentViewMemory(patch: ViewMemory): void {
  const key = ensureHistoryMemoryKey();
  if (!key) return;
  const prev = memoryByKey.get(key) ?? {};
  const next: ViewMemory = { ...prev, ...patch };
  if (!next.search) delete next.search;
  if (!next.openRepo) delete next.openRepo;
  if (Object.keys(next).length === 0) memoryByKey.delete(key);
  else memoryByKey.set(key, next);
}

export function clearSessionPreferences(): void {
  try {
    window.sessionStorage.removeItem(HIDE_SESSION_KEY);
    window.sessionStorage.removeItem("penatia.insights.spending.segment");
  } catch {
    // Session storage unavailable.
  }
}

/** Clear all in-memory view state and scrub history.state ONLY if its key belongs to this instance. */
export function clearAllViewMemory(): void {
  memoryByKey.clear();
  try {
    const st = window.history.state as { ins?: unknown } | null;
    if (st && typeof st === "object" && typeof st.ins === "string" && ownedKeys.has(st.ins)) {
      window.history.replaceState(null, "", window.location.href);
    }
  } catch {
    // Ignore history API restrictions.
  }
  ownedKeys.clear();
}
