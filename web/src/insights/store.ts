// Generation-local reactive store shared across the four private Insights slots.
// Importing this file starts zero side effects; all timers and caches clear on dispose().

import { useSyncExternalStore } from "react";
import { insightsApi, isGateGoneError, isUnauthorizedError } from "./api";
import { clearAllViewMemory, clearSessionPreferences, readHidePreference, writeHidePreference } from "./privacy";
import { latestReview, latestSourceStatus, type ReviewStatus } from "./issues";
import { readSpendingSegment, type SpendingSegment, writeSpendingSegment } from "./routes";
import type { SourcesResponse, TodayResponse } from "./types";

export interface InsightsStoreSnapshot {
  generation: number;
  alive: boolean;
  hide: boolean;
  /** The newest known source status, from /sources or /today, whichever the server built last. */
  sources: SourcesResponse | undefined;
  /** The newest known review queue, from the same two responses. */
  review: ReviewStatus | undefined;
  sourcesError: unknown;
  sourcesDialogOpen: boolean;
  toast: string | null;
  spendingSegment: SpendingSegment;
  todayCache: TodayResponse | undefined;
  todayNonce: number;
  /** Bumped by a write that finished after its dialog or page was left; open reports read again. */
  writeNonce: number;
}

class InsightsStore {
  private generation = 1;
  private alive = true;
  private hasActivated = false;
  private prefsLoaded = false;
  private hide = false;
  private sources: SourcesResponse | undefined = undefined;
  private sourcesError: unknown = undefined;
  private sourcesSeq = 0;
  private sourcesDialogOpen = false;
  private toast: string | null = null;
  private toastTimer: ReturnType<typeof setTimeout> | null = null;
  private spendingSegment: SpendingSegment = "work";
  private todayCache: TodayResponse | undefined = undefined;
  /** Kept when the cache is invalidated: it still says how the sources were at that time. */
  private latestToday: TodayResponse | undefined = undefined;
  private todayNonce = 0;
  private writeNonce = 0;

  private remembered = new Map<string, string>();
  private listeners = new Set<() => void>();
  private snap: InsightsStoreSnapshot = this.buildSnapshot();

  // Polling state for /sources (once per minute while visible, started only while mounted)
  private activeToken: string | null = null;
  private pollTimer: ReturnType<typeof setInterval> | null = null;
  private pollAbort: AbortController | null = null;
  private visibilityAttached = false;
  private sourcesRefCount = 0;
  private onGoneCallback: (() => void) | null = null;
  private onUnauthorizedCallback: (() => void) | null = null;

  private buildSnapshot(): InsightsStoreSnapshot {
    return {
      generation: this.generation,
      alive: this.alive,
      hide: this.hide,
      sources: latestSourceStatus(this.sources, this.latestToday),
      review: latestReview(this.sources, this.latestToday),
      sourcesError: this.sourcesError,
      sourcesDialogOpen: this.sourcesDialogOpen,
      toast: this.toast,
      spendingSegment: this.spendingSegment,
      todayCache: this.todayCache,
      todayNonce: this.todayNonce,
      writeNonce: this.writeNonce,
    };
  }

  private emit() {
    this.snap = this.buildSnapshot();
    for (const fn of this.listeners) fn();
  }

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  };

  getSnapshot = (): InsightsStoreSnapshot => this.snap;

  /** Synchronously read sessionStorage UI preferences once on first render (no side effects). */
  ensurePreferencesLoaded(): { hide: boolean; spendingSegment: SpendingSegment } {
    if (!this.prefsLoaded && typeof window !== "undefined") {
      this.prefsLoaded = true;
      this.hide = readHidePreference();
      this.spendingSegment = readSpendingSegment();
      this.snap = this.buildSnapshot();
    }
    return { hide: this.hide, spendingSegment: this.spendingSegment };
  }

  /** Called when a slot mounts for a token; initializes session UI preferences lazily. */
  activate(token: string, onGone: () => void, onUnauthorized?: () => void) {
    this.hasActivated = true;
    if (this.activeToken !== null && this.activeToken !== token) {
      this.resetData();
      this.alive = true;
      this.generation += 1;
      this.activeToken = token;
      this.prefsLoaded = true;
      this.hide = readHidePreference();
      this.spendingSegment = readSpendingSegment();
      this.emit();
    } else if (!this.alive || this.activeToken === null) {
      // Fresh generation (initial mount or after dispose() already advanced generation).
      this.alive = true;
      this.activeToken = token;
      this.prefsLoaded = true;
      this.hide = readHidePreference();
      this.spendingSegment = readSpendingSegment();
      this.emit();
    }
    this.onGoneCallback = onGone;
    if (onUnauthorized) this.onUnauthorizedCallback = onUnauthorized;
  }

  /** Keep /sources polled once a minute while visible. */
  retainSourcesPolling(token: string, onGone: () => void, onUnauthorized?: () => void): () => void {
    this.activate(token, onGone, onUnauthorized);
    this.sourcesRefCount += 1;
    if (this.sourcesRefCount === 1) {
      this.startSourcesPolling(token);
    }
    return () => {
      this.sourcesRefCount = Math.max(0, this.sourcesRefCount - 1);
      if (this.sourcesRefCount === 0) {
        this.stopSourcesPolling();
      }
    };
  }

  private onVisibilityChange = () => {
    if (!document.hidden && this.alive && this.activeToken && this.sourcesRefCount > 0) {
      void this.refreshSources();
    }
  };

  private startSourcesPolling(token: string) {
    this.stopSourcesPolling();
    this.activeToken = token;
    void this.refreshSources();
    this.pollTimer = setInterval(() => {
      if (!document.hidden && this.alive && this.activeToken === token) {
        void this.refreshSources();
      }
    }, 60_000);
    if (!this.visibilityAttached && typeof document !== "undefined") {
      document.addEventListener("visibilitychange", this.onVisibilityChange);
      this.visibilityAttached = true;
    }
  }

  private stopSourcesPolling() {
    if (this.pollTimer !== null) {
      clearInterval(this.pollTimer);
      this.pollTimer = null;
    }
    if (this.pollAbort) {
      this.pollAbort.abort();
      this.pollAbort = null;
    }
    if (this.visibilityAttached && typeof document !== "undefined") {
      document.removeEventListener("visibilitychange", this.onVisibilityChange);
      this.visibilityAttached = false;
    }
  }

  async refreshSources(): Promise<void> {
    if (!this.alive || !this.activeToken) return;
    const gen = this.generation;
    const seq = ++this.sourcesSeq;
    const token = this.activeToken;
    if (this.pollAbort) this.pollAbort.abort();
    const ctrl = new AbortController();
    this.pollAbort = ctrl;
    try {
      const data = await insightsApi.sources(token, ctrl.signal);
      if (!this.alive || this.generation !== gen || this.sourcesSeq !== seq || ctrl.signal.aborted) return;
      if (!data || !Array.isArray(data.sources)) {
        this.sourcesError = new Error("Invalid sources response");
        this.emit();
        return;
      }
      this.sources = data;
      this.sourcesError = undefined;
      this.emit();
    } catch (error) {
      if (!this.alive || this.generation !== gen || this.sourcesSeq !== seq || ctrl.signal.aborted) return;
      if (this.handleError(error, gen)) return;
      this.sourcesError = error;
      this.emit();
    }
  }

  /**
   * Handle gate loss (404 without code) or 401 consistently across all views and writes.
   * Returns true if the session was terminated (caller must discard the response).
   */
  handleError(error: unknown, expectedGen = this.generation): boolean {
    if (!this.alive || this.generation !== expectedGen) return true;
    if (isGateGoneError(error)) {
      const cb = this.onGoneCallback;
      this.dispose();
      cb?.();
      return true;
    }
    if (isUnauthorizedError(error)) {
      const cb = this.onUnauthorizedCallback;
      this.dispose();
      cb?.();
      return true;
    }
    return false;
  }

  isCurrent(gen: number): boolean {
    return this.alive && this.generation === gen;
  }

  getGeneration(): number {
    return this.generation;
  }

  toggleHide(): boolean {
    const next = !this.hide;
    this.hide = next;
    writeHidePreference(next);
    if (next) clearAllViewMemory();
    this.emit();
    return next;
  }

  setSourcesDialogOpen(open: boolean) {
    if (this.sourcesDialogOpen === open) return;
    this.sourcesDialogOpen = open;
    this.emit();
  }

  showToast(message: string) {
    if (!this.alive) return;
    if (this.toastTimer !== null) clearTimeout(this.toastTimer);
    this.toast = message;
    this.emit();
    this.toastTimer = setTimeout(() => {
      this.toastTimer = null;
      this.toast = null;
      this.emit();
    }, 2800);
  }

  setSpendingSegment(seg: SpendingSegment) {
    if (this.spendingSegment !== seg) {
      this.spendingSegment = seg;
      writeSpendingSegment(seg);
      this.emit();
    }
  }

  rememberRoute(basePath: string, fullHash: string) {
    this.remembered.set(basePath, fullHash);
  }

  getRememberedRoute(basePath: string): string {
    return this.remembered.get(basePath) ?? basePath;
  }

  setTodayCache(data: TodayResponse, gen: number) {
    if (!this.isCurrent(gen)) return;
    this.todayCache = data;
    this.latestToday = data;
    this.emit();
  }

  /** Invalidate cached /today so revisiting Today always fetches authoritative state. */
  invalidateTodayCache(gen: number) {
    if (!this.isCurrent(gen)) return;
    this.todayCache = undefined;
    this.todayNonce += 1;
    this.emit();
  }

  /**
   * A write succeeded after its dialog was closed or its page left. Whatever report is now open reads again,
   * and nothing navigates, toasts or moves focus.
   */
  noteLateWrite(gen: number) {
    if (!this.isCurrent(gen)) return;
    this.writeNonce += 1;
    this.invalidateTodayCache(gen);
    void this.refreshSources();
  }

  /**
   * After a write (CONTRACT.md §3): re-read /sources and invalidate/re-read /today when cached.
   */
  async notifyAfterWrite(token: string, gen: number): Promise<void> {
    if (!this.isCurrent(gen)) return;
    const jobs: Promise<void>[] = [this.refreshSources()];
    if (this.todayCache !== undefined) {
      this.todayNonce += 1;
      jobs.push(
        insightsApi
          .today(token)
          .then((fresh) => {
            if (this.isCurrent(gen)) {
              this.setTodayCache(fresh, gen);
            }
          })
          .catch((err) => {
            this.handleError(err, gen);
          }),
      );
    }
    await Promise.all(jobs);
  }

  private resetData(clearHistory = true) {
    this.stopSourcesPolling();
    if (this.toastTimer !== null) {
      clearTimeout(this.toastTimer);
      this.toastTimer = null;
    }
    this.sources = undefined;
    this.sourcesError = undefined;
    this.sourcesSeq += 1;
    this.sourcesDialogOpen = false;
    this.toast = null;
    this.todayCache = undefined;
    this.latestToday = undefined;
    this.todayNonce = 0;
    this.writeNonce = 0;
    this.remembered.clear();
    if (clearHistory) clearAllViewMemory();
  }

  /** Idempotent disposal called by the shell on sign-out, token change, unmount or onGone. */
  dispose() {
    const wasActivated = this.hasActivated;
    this.alive = false;
    this.hasActivated = false;
    this.prefsLoaded = false;
    this.generation += 1;
    this.activeToken = null;
    this.sourcesRefCount = 0;
    this.onGoneCallback = null;
    this.onUnauthorizedCallback = null;
    this.resetData(wasActivated);
    if (wasActivated) clearSessionPreferences();
    this.emit();
  }
}

export const insightsStore = new InsightsStore();

export function useInsightsStore(): InsightsStoreSnapshot {
  return useSyncExternalStore(insightsStore.subscribe, insightsStore.getSnapshot, insightsStore.getSnapshot);
}
