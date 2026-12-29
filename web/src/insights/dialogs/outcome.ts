// What a dialog and the page behind it tell each other around a save (CONTRACT.md §3).

import type { Month, PersonalResponse, Tx } from "../types";

export interface SaveOutcome {
  /** Hash at submit time; a different hash means the person moved on. */
  initiatedHash: string;
  /** False once the dialog that started the save was closed. Check again after every wait. */
  isActive: () => boolean;
  focusId?: "ins-review" | "ins-transactions";
  targetMonth?: Month;
}

/** A failed read is not the same as a successful read that no longer has the row. */
export type LatestPersonal = { status: "ok"; data: PersonalResponse } | { status: "failed" };

/** Find a transaction in the month's rows or in the review list, which can carry rows of other months. */
export function findTransaction(data: PersonalResponse, id: string): Tx | null {
  const row = data.transactions.find((t) => t.id === id);
  if (row) return row;
  for (const item of data.review.items) {
    if (item.tx.id === id) return item.tx;
    if (item.kind === "duplicate" && item.original.id === id) return item.original;
  }
  return null;
}

/** Find a still-open duplicate pair; null when it was resolved, split or removed. */
export function findDuplicatePair(data: PersonalResponse, txId: string): { tx: Tx; original: Tx } | null {
  for (const item of data.review.items) {
    if (item.kind === "duplicate" && item.tx.id === txId) return { tx: item.tx, original: item.original };
  }
  const tx = findTransaction(data, txId);
  if (!tx || !tx.duplicate_of) return null;
  const original = findTransaction(data, tx.duplicate_of);
  return original ? { tx, original } : null;
}
