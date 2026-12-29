# Penatia Insights Collector

`penatia-insights-collector` is a separate process that fetches configured work, activity, FX, and market price data from external providers and writes it into the Penatia PostgreSQL database (`activity.*` and fetched prices via `wealth.put_price`). It never runs inside the web-facing gateway, never runs migrations, never connects as the database owner, and has no access to the `ledger` schema or to `wealth.valuation` / `wealth.snapshot` reads.

---

## Configuration reference (`insights.toml`)

Start from [deploy/insights.example.toml](../deploy/insights.example.toml) and store your real `insights.toml` and `secrets/` directory **outside the repository and Docker build context** (referenced by `PENATIA_INSIGHTS_DIR` in `.env`).

Unknown fields are rejected (`deny_unknown_fields`). Any key named `token`, `secret`, `password`, `key`, `authorization`, `api_key`, `access_key`, `access_key_id`, `secret_access_key`, or `session_token`, or any `*_file` value that is not an absolute path or looks like a credential literal, is rejected immediately without echoing the file's contents.

| Section / Key | Purpose |
|---|---|
| `local_utc_offset` | Fixed local UTC offset (default `"+08:00"`). Used for local day basis (`fx`, `yahoo`, `coingecko`) and wealth snapshot refresh dates. |
| `[github]` | `enabled`, `actor` (GitHub login whose reviews are counted), `pinned_repos` (up to 5 `owner/name` entries mapped to slots 1..5), and one `[[github.owner]]` per user/org (`login`, `token_file`, `repos`). |
| `[anthropic]` | `enabled`, `token_file` (Anthropic Admin API key). |
| `[openai]` | `enabled`, `token_file` (OpenAI Organization Admin key). |
| `[openrouter]` | `enabled`, `token_file` (OpenRouter read-only Management key). |
| `[aws]` | `enabled`, `credentials_file` (file with `access_key_id`, `secret_access_key`, optional `session_token`), `region` (default `us-east-1`). |
| `[fixed]` | `enabled`. Posts `[[bill]]` charges on their UTC due date. |
| `[fx]` | `enabled`. Fetches `USD/SGD` reference rates from Frankfurter (no secret required). |
| `[yahoo]` | `enabled` (**`false` by default**; see Yahoo opt-in below). |
| `[coingecko]` | `enabled`, optional `token_file` (demo/pro API key; free tier works without one). |
| `[[budget]]` | `scope` (`anthropic`, `openai`, `openrouter`, `aws`, `fixed`, or `personal`), `effective_from` (`YYYY-MM-01`), optional `amount` (> 0, ≤ 2 decimals; omit for no budget), `ccy` (`SGD` for `personal`, `USD` for work). |
| `[[bill]]` | Versioned fixed bill: `id`, `name`, `starts_on`, optional `ends_on`, `amount` (> 0, ≤ 2 decimals), `ccy = "USD"`, `interval = "monthly" \| "yearly"`, `day_of_month` (1..31), `month_of_year` (1..12, required iff `yearly`). Last-day-of-month clamping applies (e.g. day 31 → 30 Apr / 28 or 29 Feb). |
| `[[account]]` | Wealth account group (`id`, `name`, `sort`). |
| `[[holding]]` | Wealth holding (`id`, `account_id`, `name`, `class`, `ccy`, `liquid`, `kind = "manual" \| "market"`, `symbol`, `price_source = "yahoo" \| "coingecko" \| "manual"`, `sort`, `opened_on`, optional `closed_on`). |
| `[[position]]` | Dated market holding quantity and optional native cost basis (`holding_id`, `as_of`, `quantity`, optional `cost_total`). |

Validate `insights.toml` offline without a database or reading secret contents:

```sh
penatia-insights-collector check-config --config /path/to/insights.toml
```

This checks schema and bill version rules and prints the next three scheduled charge dates for each bill.

---

## Token scopes per provider

Store each token as a single line in its own read-only mounted file under `/run/secrets/insights/` (e.g. `chmod 0400`).

| Provider | Credential format | Minimum required scope |
|---|---|---|
| **GitHub** | One token file per `[[github.owner]]` | Fine-grained personal access token scoped to that owner's configured repositories with read-only access to **Metadata**, **Contents**, **Pull requests**, and **Actions**. |
| **Anthropic** | Single-line key in `token_file` | Console organization Admin key with read access to cost and usage reports (high-value credential; keep read-only file permissions). |
| **OpenAI** | Single-line key in `token_file` | Organization Admin key with read access to organization costs and completions usage. |
| **OpenRouter** | Single-line key in `token_file` | Read-only Management key (for `/api/v1/activity`). |
| **AWS** | `credentials_file` with `access_key_id`, `secret_access_key`, optional `session_token` | IAM policy allowing `ce:GetCostAndUsage` only. Prefer short-lived role credentials with `session_token`. Note: AWS Cost Explorer bills **$0.01 per request** (~$0.30/month for one daily run). |
| **FX (Frankfurter)** | None | Unauthenticated public API. |
| **Yahoo Finance** | None | Unauthenticated unofficial chart endpoint (off by default). |
| **CoinGecko** | Optional `token_file` | Optional demo/pro key sent as `x-cg-demo-api-key`. |

---

## Schedule table

| Source | Day basis | Default UTC slot | Re-fetch window | Max backfill | Notes |
|---|---|---|---|---|---|
| `github` | UTC | Hourly at `:05` | 7 days | 365 days | Default-branch commits, additions/deletions, reviews, PRs, CI runs; day-sliced; refreshes open PRs |
| `anthropic` | UTC | Hourly at `:02` | 3 days | 365 days (≤ 31d/req) | Today marked `partial`/`settling`; cost report cents converted once to USD |
| `openai` | UTC | Hourly at `:02` | 3 days | 365 days | Daily cost and completions usage buckets |
| `openrouter` | UTC | Daily `01:00Z` | 7 days | **30 days max** | Enable early; today is `partial`/`pending` with no observation |
| `aws` | UTC | Daily `01:00Z` | 7 days | 90 days | `estimated = true`; hand-rolled SigV4; one billable request per run |
| `fixed` | UTC | Daily `00:00Z` | Earliest bill start (≤ 400d) | 400 days | Insert-only posting on charge dates; never rewrites posted history |
| `fx` | Local | Daily `22:30Z` (06:30 SGT) | 7 days | 365 days | Stores only real published rates; never carries forward on closed market days |
| `yahoo` | Local | Daily `23:00Z` (07:00 SGT) | 7 days | 365 days | Off unless `yahoo.enabled = true`; writes via `wealth.put_price` |
| `coingecko` | Local | Daily `23:00Z` (07:00 SGT) | 1 day | From first run | Writes via `wealth.put_price` under local date |

Production runs add up to 60 s of random jitter to scheduled slots.

---

## Synchronising configuration (`sync-config`)

Configuration sync runs under the separate PostgreSQL role `insights_config` (which can upsert configuration tables and call `wealth.refresh_after_config`, but cannot read `ledger.*`, `wealth.valuation`, `wealth.snapshot`, or `activity.observation`):

```sh
PENATIA_INSIGHTS_CONFIG=/path/to/insights.toml \
PENATIA_INSIGHTS_CONFIG_DATABASE_URL="postgres://insights_config:${PENATIA_INSIGHTS_CONFIG_DB_PASSWORD}@127.0.0.1:5432/penatia" \
penatia-insights-collector sync-config
```

- Sources that are disabled or missing a readable required secret file are marked `configured = false` without making any outbound request.
- Removed repositories are marked `hidden = true` (history is kept).
- Removed bill versions are end-dated to today (UTC) if already started, or deleted if not yet started. Attempting to alter or delete a version with posted charges is rejected by the database trigger and rolls back the sync.
- `sync-config` never reads `PENATIA_INSIGHTS_DATABASE_URL`, and `run`/`once`/`backfill`/`rebuild-snapshots` never read `PENATIA_INSIGHTS_CONFIG_DATABASE_URL`.

---

## Manual prices and manual balances

**Manual market prices and manual balances are entered by the owner in the browser** ("Set price" and "Update balance" on the Wealth page, through the gateway's `POST /api/v1/insights/wealth/prices` and `POST /api/v1/insights/wealth/balances` endpoints).

`penatia-insights-collector` intentionally has **no** `set-price` or `set-balance` command, and its `insights_collector` and `insights_config` database roles have no permission to write manual valuations or read `wealth.valuation` / `wealth.snapshot`.

---

## Failure states and operator actions

A failed run discards all staged rows in memory and leaves prior observations, coverage, events, cursors, `data_as_of`, and `covered_through` untouched.

| `last_error_kind` | Cause | Behaviour | Owner action |
|---|---|---|---|
| `auth` | HTTP 401/403 or missing/unreadable credential file after activation | No automatic retries until the next scheduled slot | Check or rotate the mounted secret file, verify token scopes, and re-run `once --source <id>`. |
| `rate_limited` | HTTP 429 | Retries honouring `Retry-After` (or backoff with jitter) | Wait for quota reset; avoid overlapping backfills. |
| `network` | Connection timeout, DNS, TLS, or transport failure | Retries with exponential backoff + jitter | Check outbound network/DNS and system CA certificates (`ca-certificates`). |
| `upstream` | HTTP 5xx or unexpected 4xx | Retries on 5xx with backoff + jitter | Wait for provider recovery or inspect provider status page. |
| `parse` | Unexpected response shape or non-USD currency | Fails honestly without writing guessed values | Check whether the provider changed its beta/unofficial payload; update the adapter. |
| Incomplete run (`last_incomplete_at`) | Provider reported truncated results (e.g. GitHub `incomplete_results: true` or >1,000 items) | Existing `complete` days stay untouched; uncertified days are marked `partial`/`incomplete` | Re-run or backfill the affected day once the provider recovers. |

---

## Yahoo Finance opt-in and caveat

Yahoo Finance's chart endpoint is unofficial and its terms of service do not clearly permit automated collection. The adapter is shipped **disabled by default**.

To opt in knowingly, add to `insights.toml`:

```toml
[yahoo]
enabled = true
```

and set `price_source = "yahoo"` on the desired `[[holding]]` entries, then run `sync-config`. If you prefer not to use Yahoo, leave `yahoo.enabled = false` and set `price_source = "manual"` on your equity holdings, entering closing prices in the browser via **Set price** on the Wealth page.

---

## CoinGecko attribution

When CoinGecko prices are used, the Wealth page displays the required attribution line:

> Crypto prices by CoinGecko

---

## Stopping collection and revoking database logins

Turning Insights off in `penatia.toml` (`enabled = false`) stops the gateway from serving Insights routes, **but does not stop an already-running collector container and does not revoke database logins**.

To stop collection and close all three Insights database logins:

1. Stop the collector service:
   ```sh
   docker compose --profile insights stop insights-collector
   ```
2. As the PostgreSQL database owner (e.g. `penatia`), revoke login permission on all three roles:
   ```sql
   ALTER ROLE insights_collector NOLOGIN;
   ALTER ROLE insights_config NOLOGIN;
   ALTER ROLE insights_web NOLOGIN;
   ```

---

## Live smoke test and unverified live provider behaviour

An opt-in, read-only smoke test is included for verifying real credentials against live provider APIs (never run in CI):

```sh
PENATIA_INSIGHTS_CONFIG=/path/to/insights.toml \
cargo test -p penatia-insights-collector --features live -- --ignored --nocapture
```

By default, the live smoke test skips AWS Cost Explorer to avoid incurring its $0.01/request fee unless `PENATIA_LIVE_ALLOW_AWS=1` is also set.

**Not yet verified against live provider accounts:**
- GitHub private-repo token scope visibility across user and organisation accounts.
- Anthropic beta `usage-and-cost-2025-03-01` cost_report / usage_report response pagination and unit semantics against a live Console organisation.
- OpenAI Organization Admin key cost/usage history depth and line-item attribution.
- OpenRouter management key `/api/v1/activity` payload fields on a live account.
- AWS Cost Explorer `GetCostAndUsage` with real IAM / STS session-token credentials.
- Live Frankfurter, Yahoo Finance, and CoinGecko rate-limit behaviour.

All nine adapters are verified offline against recorded fixtures and loopback stub HTTP servers.

---

## For integration

### CI workflow lines (`.github/workflows/`)

Add collector tests and license verification alongside the existing workspace checks (using the existing PostgreSQL 17 service container):

```yaml
- name: Test Insights collector
  run: cargo test -p penatia-insights-collector
  env:
    PENATIA_TEST_DATABASE_URL: postgres://postgres:test@127.0.0.1:5432/postgres
```

Once `migrations/0007_insights.sql` is merged by penatia#17, penatia#22 should point `crates/penatia-insights-collector/tests/collector_db.rs` directly at `../../../migrations/0007_insights.sql` and delete `crates/penatia-insights-collector/tests/schema/contract_b.sql`.

### README text (`README.md`)

Suggested short paragraph under Services / Compose profiles:

> **Insights collector (optional):** Start the collector alongside the gateway with `docker compose --profile insights up -d` after setting `PENATIA_INSIGHTS_DIR` and the `PENATIA_INSIGHTS_*_DB_PASSWORD` variables in `.env` (see [docs/insights-collector.md](docs/insights-collector.md)). The default `docker compose up -d` stack does not start the collector or require any Insights variables.
