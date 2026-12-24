// Conol session counts (RFC 0004): what is configured, and how to say it.
// Every total comes from the gateway. The page never adds up environments.

import type { Capability } from "./api";
import { reading } from "./host";
import { display } from "./model";

export const CONOL = {
  working: "x.conol.working",
  waiting: "x.conol.waiting",
  idle: "x.conol.idle",
} as const;

/** Frozen order and colours, shared with the CLI chart. `cursor` is Grok Build and older Cursor sessions. */
export const HARNESSES = [
  { id: "x.conol.working-claude", label: "Claude Code", tone: "s1" },
  { id: "x.conol.working-codex", label: "Codex", tone: "s2" },
  { id: "x.conol.working-cursor", label: "Grok Build", tone: "s3" },
  { id: "x.conol.working-opencode", label: "OpenCode", tone: "s5" },
  { id: "x.conol.working-agy", label: "Antigravity", tone: "s4" },
  { id: "x.conol.working-other", label: "Other", tone: "other" },
] as const;

export const SLOTS = [0, 1, 2] as const;
export type Slot = (typeof SLOTS)[number];
/** What the chart shows: every environment together, or one of them. */
export type Scope = "all" | Slot;

const env = (slot: Slot, name: string) => `x.conol.env${slot}-${name}`;

/** The two series that total a scope. */
export function scopeIds(scope: Scope): { working: string; waiting: string } {
  return scope === "all" ? CONOL : { working: env(scope, "working"), waiting: env(scope, "waiting") };
}

/** Every series the page draws. Idle is shown as a current value only. */
export const CONOL_SERIES: string[] = [
  CONOL.working,
  CONOL.waiting,
  ...HARNESSES.map((h) => h.id),
  ...SLOTS.flatMap((slot) => Object.values(scopeIds(slot))),
];

export interface Environment {
  slot: Slot;
  role: string;
  state: "ok" | "stopped" | "unavailable";
  /** The gateway's word for the state: "Out of date", "Not found". */
  reason: string;
  working: number | null;
  waiting: number | null;
  idle: number | null;
  /** "Codex 2 · Claude Code 1", busiest first. */
  agents: string;
}

/** The configured environments. Empty when the computer does not share Conol counts. */
export function environments(caps: Map<string, Capability>): Environment[] {
  return SLOTS.flatMap((slot) => {
    const role = caps.get(env(slot, "role"));
    const state = caps.get(env(slot, "state"));
    if (!role || !state || role.value === null || state.value === null) return [];
    return {
      slot,
      role: display(role),
      state: state.value === "ok" ? "ok" : state.value === "offline" ? "stopped" : "unavailable",
      reason: display(state),
      working: reading(caps, env(slot, "working")),
      waiting: reading(caps, env(slot, "waiting")),
      idle: reading(caps, env(slot, "idle")),
      agents: byAgent(caps.get(env(slot, "by-agent"))?.value),
    } satisfies Environment;
  });
}

/** "Codex 2 · Claude Code 1" from the gateway's per-agent vector, or "None working". */
export function byAgent(value: unknown): string {
  if (typeof value !== "string") return "";
  return ranked(value.split(",").map(Number)) || "None working";
}

function ranked(counts: (number | null)[]): string {
  return HARNESSES.map((h, i) => ({ label: h.label, n: counts[i] ?? 0 }))
    .filter((h) => h.n > 0)
    .sort((a, b) => b.n - a.n)
    .map((h) => `${h.label} ${h.n}`)
    .join(" · ");
}

/** One headline line: an environment's role and its counts, or the combined counts alone. */
export interface Line {
  role?: string;
  /** "3 working", "1 waiting"; each kept whole when the line wraps. */
  counts: string[];
  /** The environment cannot be read: its counts are unknown, not zero. */
  unavailable?: boolean;
}

export interface Summary {
  /** The combined counts, or one line for each environment when a total is not known. */
  lead: Line[];
  /** Quiet facts below: "Staging stopped". */
  notes: string[];
  /** Working sessions by agent. Empty without a complete total. */
  agents: string;
}

/** Null without configured environments: the page then keeps the CLI process view. */
export function summarize(caps: Map<string, Capability>): Summary | null {
  const envs = environments(caps);
  if (!envs.length) return null;
  const stopped = envs.filter((e) => e.state === "stopped").map((e) => `${e.role} stopped`);
  if (stopped.length === envs.length) {
    return { lead: [{ counts: ["0 working"] }], notes: ["All configured engines stopped"], agents: "" };
  }
  const working = reading(caps, CONOL.working);
  const waiting = reading(caps, CONOL.waiting);
  if (working !== null && waiting !== null) {
    return {
      lead: [{ counts: [`${working} working`, `${waiting} waiting`] }],
      notes: stopped,
      agents: ranked(HARNESSES.map((h) => reading(caps, h.id))),
    };
  }
  return {
    lead: [
      ...envs
        .filter((e) => e.state === "ok")
        .map((e) => ({
          role: e.role,
          counts: [`${e.working ?? "–"} working`, ...(e.waiting ? [`${e.waiting} waiting`] : [])],
        })),
      ...envs.filter((e) => e.state === "unavailable").map((e) => ({ role: e.role, counts: ["unavailable"], unavailable: true })),
    ],
    notes: stopped,
    agents: "",
  };
}

/** Whole counts stay whole. A bucket average keeps one decimal and never rounds activity to zero. */
export function sessions(v: number): string {
  if (Number.isInteger(v)) return String(v);
  return v < 0.05 ? "<0.1" : v.toFixed(1);
}
