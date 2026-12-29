// Contract A HTTP API client inside the private Insights module (CONTRACT.md §§2.1–2.4).
// Uses request() and ApiError from the shared shell host object; sends only documented keys.

import { getShellHost } from "./host/shell";
import type {
  ActivityDayResponse,
  ActivityRepoResponse,
  ActivityResponse,
  CategoryWriteResponse,
  Day,
  DuplicateWriteResponse,
  ImportConfirmResponse,
  ImportPreview,
  Money,
  Month,
  PersonalResponse,
  Rate,
  RulePreviewResponse,
  SourcesResponse,
  SubscriptionWriteResponse,
  TodayResponse,
  TransactionWriteResponse,
  TxFlow,
  WealthResponse,
  WealthWriteResponse,
  WorkResponse,
} from "./types";

const BASE = "/api/v1/insights";

export function isApiError(error: unknown): error is InstanceType<ReturnType<typeof getShellHost>["ApiError"]> {
  const { ApiError } = getShellHost();
  return error instanceof ApiError;
}

/**
 * Contract A §2.1: A `404` without a `code` is the Insights gate (access lost or disabled).
 * A `404` with `code: "not_found"` is an entity lookup miss.
 */
export function isGateGoneError(error: unknown): boolean {
  if (!isApiError(error)) return false;
  return error.status === 404 && !error.code;
}

export function isUnauthorizedError(error: unknown): boolean {
  return isApiError(error) && error.status === 401;
}

function buildQuery(entries: [string, string | null | undefined][]): string {
  const q = new URLSearchParams();
  for (const [k, v] of entries) {
    if (v !== null && v !== undefined && v !== "") q.set(k, v);
  }
  const s = q.toString();
  return s ? `?${s}` : "";
}

function call<T>(token: string, path: string, init?: RequestInit, timeoutMs = 15_000): Promise<T> {
  const { request } = getShellHost();
  return request<T>(token, `${BASE}${path}`, { cache: "no-store", ...init }, timeoutMs);
}

export interface AddTransactionBody {
  client_id: string;
  merchant: string;
  amount: Money;
  day: Day;
  flow: TxFlow;
  category: string | null;
  note: string;
  account?: string;
}

export interface PatchTransactionBody {
  expected_version: number;
  flow?: TxFlow;
  category?: string | null;
  note?: string;
  merchant?: string;
  amount?: Money;
  day?: Day;
}

export interface SetCategoryBody {
  category: string;
  rule: boolean;
  expected_version: number;
  preview?: string;
}

export interface ResolveDuplicateBody {
  resolution: "same" | "both";
  expected_version: number;
  original_expected_version: number;
}

export interface ImportQuery {
  account: string;
  name: string;
  period_from?: Day | null;
  period_to?: Day | null;
}

export interface ImportConfirmQuery extends ImportQuery {
  sha256: string;
  preview: string;
}

export const insightsApi = {
  // 1
  sources(token: string, signal?: AbortSignal) {
    return call<SourcesResponse>(token, "/sources", { signal });
  },

  // 2
  today(token: string, signal?: AbortSignal) {
    return call<TodayResponse>(token, "/today", { signal });
  },

  // 3
  activity(token: string, params: { range?: string; repo?: string | null }, signal?: AbortSignal) {
    const qs = buildQuery([
      ["range", params.range ?? "30d"],
      ["repo", params.repo || null],
    ]);
    return call<ActivityResponse>(token, `/activity${qs}`, { signal });
  },

  // 4
  activityDay(token: string, params: { day: Day; repo?: string | null }, signal?: AbortSignal) {
    const qs = buildQuery([
      ["day", params.day],
      ["repo", params.repo || null],
    ]);
    return call<ActivityDayResponse>(token, `/activity/day${qs}`, { signal });
  },

  // 5
  activityRepo(token: string, params: { repo: string; range?: string }, signal?: AbortSignal) {
    const qs = buildQuery([
      ["repo", params.repo],
      ["range", params.range ?? "30d"],
    ]);
    return call<ActivityRepoResponse>(token, `/activity/repo${qs}`, { signal });
  },

  // 6
  spendingWork(token: string, params: { range?: string; fixed?: boolean }, signal?: AbortSignal) {
    const qs = buildQuery([
      ["range", params.range ?? "mtd"],
      ["fixed", params.fixed === false ? "0" : "1"],
    ]);
    return call<WorkResponse>(token, `/spending/work${qs}`, { signal });
  },

  // 7
  spendingPersonal(token: string, params: { month?: Month | null }, signal?: AbortSignal) {
    const qs = buildQuery([["month", params.month || null]]);
    return call<PersonalResponse>(token, `/spending/personal${qs}`, { signal });
  },

  // 8
  rulePreview(token: string, params: { transaction_id: string; category: string }, signal?: AbortSignal) {
    const qs = buildQuery([
      ["transaction_id", params.transaction_id],
      ["category", params.category],
    ]);
    return call<RulePreviewResponse>(token, `/ledger/rules/preview${qs}`, { signal });
  },

  // 9
  addTransaction(token: string, body: AddTransactionBody, signal?: AbortSignal) {
    return call<TransactionWriteResponse>(token, "/ledger/transactions", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
      signal,
    });
  },

  // 10
  patchTransaction(token: string, id: string, body: PatchTransactionBody, signal?: AbortSignal) {
    return call<TransactionWriteResponse>(token, `/ledger/transactions/${encodeURIComponent(id)}`, {
      method: "PATCH",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
      signal,
    });
  },

  // 11
  setCategory(token: string, id: string, body: SetCategoryBody, signal?: AbortSignal) {
    return call<CategoryWriteResponse>(token, `/ledger/transactions/${encodeURIComponent(id)}/category`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
      signal,
    });
  },

  // 12
  resolveDuplicate(token: string, id: string, body: ResolveDuplicateBody, signal?: AbortSignal) {
    return call<DuplicateWriteResponse>(token, `/ledger/transactions/${encodeURIComponent(id)}/duplicate`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
      signal,
    });
  },

  // 13
  setSubscriptionDecision(
    token: string,
    merchantKey: string,
    month: Month,
    decision: "confirmed" | "dismissed" | "undo",
    signal?: AbortSignal,
  ) {
    const qs = buildQuery([["month", month]]);
    return call<SubscriptionWriteResponse>(
      token,
      `/ledger/subscriptions/${encodeURIComponent(merchantKey)}${qs}`,
      {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ decision }),
        signal,
      },
    );
  },

  // 14
  previewImport(token: string, query: ImportQuery, csvBytes: ArrayBuffer | Uint8Array | string, signal?: AbortSignal) {
    const qs = buildQuery([
      ["account", query.account],
      ["name", query.name],
      ["period_from", query.period_from || null],
      ["period_to", query.period_to || null],
    ]);
    return call<ImportPreview>(token, `/ledger/imports/preview${qs}`, {
      method: "POST",
      headers: { "Content-Type": "text/csv; charset=utf-8" },
      body: csvBytes as BodyInit,
      signal,
    });
  },

  // 15
  confirmImport(
    token: string,
    query: ImportConfirmQuery,
    csvBytes: ArrayBuffer | Uint8Array | string,
    signal?: AbortSignal,
  ) {
    const qs = buildQuery([
      ["account", query.account],
      ["name", query.name],
      ["period_from", query.period_from || null],
      ["period_to", query.period_to || null],
      ["sha256", query.sha256],
      ["preview", query.preview],
    ]);
    return call<ImportConfirmResponse>(token, `/ledger/imports${qs}`, {
      method: "POST",
      headers: { "Content-Type": "text/csv; charset=utf-8" },
      body: csvBytes as BodyInit,
      signal,
    });
  },

  // 16
  wealth(
    token: string,
    params: { range?: string; ccy?: string; scope?: string },
    signal?: AbortSignal,
  ) {
    const qs = buildQuery([
      ["range", params.range ?? "12m"],
      ["ccy", params.ccy ?? "SGD"],
      ["scope", params.scope ?? "all"],
    ]);
    return call<WealthResponse>(token, `/wealth${qs}`, { signal });
  },

  // 17
  setManualBalance(
    token: string,
    body: { holding_id: string; amount: Money; day: Day },
    signal?: AbortSignal,
  ) {
    return call<WealthWriteResponse>(token, "/wealth/balances", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
      signal,
    });
  },

  // 18
  setManualPrice(
    token: string,
    body: { holding_id: string; price: Rate; day: Day },
    signal?: AbortSignal,
  ) {
    return call<WealthWriteResponse>(token, "/wealth/prices", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
      signal,
    });
  },
};
