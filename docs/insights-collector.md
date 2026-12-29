# Penatia Insights Collector

`penatia-insights-collector` is a separate process that fetches configured work, activity, FX, and market price data from external providers and writes it into the Penatia PostgreSQL database (`activity.*` and fetched prices via `wealth.put_price`). It never runs inside the web-facing gateway, never runs migrations, never connects as the database owner, and has no access to the `ledger` schema or to `wealth.valuation` / `wealth.snapshot` reads.

---

## Configuration reference (`insights.toml`)

Start from [deploy/insights.example.toml](../deploy/insights.example.toml) and store your real `insights.toml` and `secrets/` directory **outside the repository and Docker build context** (referenced by `PENATIA_INSIGHTS_DIR` in `.env`).

Unknown fields are rejected (`deny_unknown_fields`). Any key named `token`, `secret`, `password`, `key`, `authorization`, `api_key`, `access_key`, `access_key_id`, `secret_access_key`, or `session_token`, any `*_file` value that is not an absolute path, or any string value in the file matching a known secret token prefix is rejected immediately without echoing the file's text or values.

| Section / Key | Purpose |
|---|---|
| `local_utc_offset` | Fixed local UTC offset (default `"+08:00"`). Used for local day basis (`fx`, `yahoo`, `coingecko`), market slot scheduling, default backfill end dates, and wealth snapshot refresh dates. |
| `[github]` | `enabled`, `actor` (GitHub login whose reviews are counted; ASCII letters, digits, hyphens), `pinned_repos` (up to 5 `owner/name` entries mapped to slots 1..5), and one `[[github.owner]]` per unique user/org (`login`, `token_file`, `repos`). |
| `[anthropic]` | `enabled`, `token_file` (Anthropic Admin API key). |
| `[openai]` | `enabled`, `token_file` (OpenAI Organization Admin key). |
| `[openrouter]` | `enabled`, `token_file` (OpenRouter read-only Management key). |
| `[aws]` | `enabled`, `credentials_file` (file with `access_key_id`, `secret_access_key`, optional `session_token`), `region` (must be `us-east-1`, matching the global Cost Explorer endpoint). |
| `[fixed]` | `enabled`. Posts `[[bill]]` charges on their UTC due date. |
| `[fx]` | `enabled`. Fetches `USD/SGD` reference rates from Frankfurter (no secret required). |
| `[yahoo]` | `enabled` (**`false` by default**; see Yahoo opt-in below). |
| `[coingecko]` | `enabled`, optional `token_file` (demo/pro API key; free tier works without one). |
| `[[accepted_gap]]` | `source`, `from`, `to` (inclusive). Older days that a provider never answers; see *Accepting a gap* below. |
| `[[budget]]` | `scope` (`anthropic`, `openai`, `openrouter`, `aws`, `fixed`, or `personal`), `effective_from` (`YYYY-MM-01`), optional `amount` (> 0, ≤ 2 decimals; omit for no budget), `ccy` (`SGD` for `personal`, `USD` for work). |
| `[[bill]]` | Versioned fixed bill: `id`, `name`, `starts_on`, optional `ends_on`, `amount` (> 0, ≤ 2 decimals), `ccy = "USD"`, `interval = "monthly" \| "yearly"`, `day_of_month` (1..31), `month_of_year` (1..12, required iff `yearly`). Last-day-of-month clamping applies (e.g. day 31 → 30 Apr / 28 or 29 Feb). |
| `[[account]]` | Wealth account group (`id`, `name`, `sort`). |
| `[[holding]]` | Wealth holding (`id`, `account_id`, `name`, `class`, `ccy`, `liquid`, `kind = "manual" \| "market"`, `symbol`, `price_source = "yahoo" \| "coingecko" \| "manual"`, `sort`, `opened_on`, optional `closed_on`). |
| `[[position]]` | Dated market holding quantity and optional native cost basis (`holding_id`, `as_of`, `quantity`, optional `cost_total`). |

---

## CLI commands

| Command | Role | `--config` needed? | Purpose |
|---|---|---|---|
| `check-config --config <path>` | None (offline) | Yes | Validate `insights.toml` and preview the next three due dates for each bill without opening the database or reading token contents. |
| `sync-config --config <path>` | `insights_config` | Yes | Atomically synchronise `insights.toml` into PostgreSQL and refresh wealth snapshots. **Run this after every change to `insights.toml`** before or alongside collector runs. |
| `run --config <path>` | `insights_collector` | Yes | Continuous scheduling loop; reloads and validates `insights.toml` on every source run and handles `SIGTERM`/`SIGINT` cleanly. |
| `once --config <path> --source <id>` | `insights_collector` | Yes | Run one live collection pass for a single source (performs automatic initial history collection on a fresh source). |
| `backfill --config <path> --source <id> --from <YYYY-MM-DD> [--to <YYYY-MM-DD>]` | `insights_collector` | Yes | Repair or backfill historical data oldest-window-first using a range-scoped `backfill_cursor` (`--to` defaults to today in the source's day basis). |
| `rebuild-snapshots --from <YYYY-MM-DD> --to <YYYY-MM-DD>` | `insights_collector` | No | Explicitly call `wealth.rebuild_snapshots(from, to)` over an inclusive date range. |

Validate `insights.toml` offline without a database or reading secret contents:

```sh
penatia-insights-collector check-config --config /path/to/insights.toml
```

---

## Token scopes per provider

Store each token as a single line in its own read-only mounted file under `/run/secrets/insights/` (e.g. `chmod 0400`).

| Provider | Credential format | Minimum required scope |
|---|---|---|
| **GitHub** | One token file per `[[github.owner]]` | Fine-grained personal access token scoped to that owner's configured repositories with read-only access to **Metadata**, **Contents**, **Pull requests**, and **Actions**. Uses core REST endpoints (`/commits`, `/pulls`, `/pulls/{n}/reviews`, `/actions/runs`; no Search API calls). |
| **Anthropic** | Single-line key in `token_file` | Console organization Admin key with read access to cost and usage reports (high-value credential; keep read-only file permissions). Sent with `x-api-key` and `anthropic-version: 2023-06-01`. |
| **OpenAI** | Single-line key in `token_file` | Organization Admin key with read access to `/v1/organization/costs`, `/v1/organization/usage/completions`, and `/v1/organization/usage/embeddings`. |
| **OpenRouter** | Single-line key in `token_file` | Read-only Management key (for `/api/v1/activity`). |
| **AWS** | `credentials_file` with `access_key_id`, `secret_access_key`, optional `session_token` | IAM policy allowing `ce:GetCostAndUsage` only (`region = "us-east-1"`). Prefer short-lived role credentials with `session_token`. Note: AWS Cost Explorer bills **$0.01 per request** (~$0.30/month for one daily run); every run sends at most one request (see *AWS requests* below for the first day). |
| **FX (Frankfurter)** | None | Unauthenticated public API. |
| **Yahoo Finance** | None | Unauthenticated unofficial chart endpoint (off by default). |
| **CoinGecko** | Optional `token_file` | Optional demo/pro key sent as `x-cg-demo-api-key`. |

---

## Schedule table and initial history

Every scheduled run works in this order:

1. **Current data first.** The re-fetch window that ends today is fetched and stored first. Nothing older can prevent this.
2. **Older open days.** Every day of the source's history without `complete` coverage follows, oldest first: the whole history on a new installation, days missed during a downtime, and days a provider left out. A range that cannot be verified stays open and the run continues behind it. Such a range is requested again once per day, not on every hourly run.
3. **New repositories (GitHub).** Days collected before a repository was added are fetched for that repository, at most 7 days per run. Accepted gaps are left out. Each day asks only for the repositories it lacks; days that were complete keep their rows until the new answer is whole. A day is closed only when every repository is complete for it: the answer for a new repository does not close a day that another one still lacks. `last_error` names the first open day and its repositories; it has at most 300 characters, so when not all names fit it gives the number of the others (`and 2 more`), and it keeps them until the day is whole. A failed run keeps them too, also when the provider refuses the live window. **The number can be too high for a while after a restart:** the status is then all that is known, so when a repository that was only counted is removed from the configuration, it stays in the number until the day is requested again, which happens once a day. Without a restart the number is exact. After a restart, the repositories of further open days are not known either; such a day is shown without repositories until it is requested again. None of this changes the stored data or closes a day.

Every request range is one transaction that holds its data, its coverage, the cursor and the outcome of the run so far. A range that fails stores nothing and does not move the cursor; the next run finds the days again. While an older day is open the outcome is *incomplete*, also when the run is interrupted at that moment. `last_success_at` and `data_as_of` move only in the transaction that closes the last open day. The time of an outcome is always later than those of earlier runs with another outcome: when two runs have the same time or the clock was set back, it is stored one microsecond behind the latest of them, so the status shows the latest run. **As long as an old gap is open, `data_as_of` therefore stays at the last complete run although newer days are collected**; `covered_through` and `activity.coverage` show how far the current data reaches. `last_error` names the first open day or the date range that failed.

**Accepting a gap.** A provider may never answer for some days, for example days before the organisation existed. Such a gap keeps the source incomplete and is requested once a day until it is older than the source's history. To accept it, add

```toml
[[accepted_gap]]
source = "openai"
from = "2026-01-01"
to = "2026-01-31"
```

and run `sync-config`. An entry names one source and an inclusive range of days that are over: when `to` is not before the current day of the source, the configuration is refused (a running collector then collects nothing until the entry is corrected).

- **Collection.** `sync-config` stores the entries, and every run compares them with `insights.toml`. When they differ, or change while a request is running, the run of that source stores nothing for the old configuration, ends with an error that names the accepted gaps, and is no success. After `sync-config` the next run of the running collector applies the entry. It stores nothing for these days any more and does not count them as open, also when a request for neighbouring days spans them. The entry does not apply to the re-fetch window, and `backfill` still fetches the days when asked to.
- **An accepted gap is not data.** The coverage of its days does not change: a day without a whole answer stays `partial`/`incomplete` or missing, never `complete`, and totals keep naming it.
- **Stored form.** `sync-config` writes the exact ranges of each source to `activity.setting` under the key `accepted_gaps.<source>`, for example `accepted_gaps.openai` = `2026-01-01..2026-01-31,2026-03-10..2026-03-10`: inclusive, ascending, overlapping and adjoining entries joined. A missing key and an empty value both mean that there is no accepted gap.
- **Status.** The source can be current again; its note says `accepted gap 2026-01-01 to 2026-01-31` (written by `sync-config`). The note has at most 200 characters; when the ranges do not fit, it gives their number and the first ones, for example `40 accepted gaps: 2026-02-01 to 2026-02-01, ..., and 35 more`. `cursor.accepted_gaps` in `activity.source` lists the days that are really skipped, `cursor.last_day` stays before the first of them, and every run logs their number and ranges.
- **Removal.** Delete the entry and run `sync-config`. The days are open again with the next run: it requests them, the source is *incomplete* and `last_error` names the first of them until all are stored.

| Source | Day basis | Default slot | Re-fetch window | Initial history / max backfill | Notes |
|---|---|---|---|---|---|
| `github` | UTC | Hourly at `:05` | 7 days | 365 days | Core REST commits/stats, PRs, paginated `/pulls/{n}/reviews`, completed CI runs assigned by the day they finished (the list is requested from 35 days earlier, GitHub's longest run) |
| `anthropic` | UTC | Hourly at `:02` | 3 days | 365 days (floor `2026-01-01`, ≤ 31d/req) | Today, a closed day during its first 4 hours, and a missing day inside the 24 h lag are `partial`/`settling`; cents converted once to USD; `data_as_of` is set only when a bucket declares a cut-off inside its day |
| `openai` | UTC | Hourly at `:02` | 3 days | 365 days | Daily costs, completions usage, and embeddings usage buckets |
| `openrouter` | UTC | Daily `01:00Z` | 7 days | **30 published days** + pending today | Enable early; today is `partial`/`pending` with no observation |
| `aws` | UTC | Daily `01:00Z` | 7 days | 90 days | Uses each period's `Estimated` flag; hand-rolled SigV4; at most one billable request per run; mixed-unit / `N/A` usage omitted |
| `fixed` | UTC | Daily `00:00Z` | Earliest bill start (≤ 400d) | 400 days | Insert-only posting on charge dates; never rewrites posted history |
| `fx` | Local | Daily `06:30` local (`22:30Z` at `+08:00`) | 7 days | 365 days | Stores only real published rates; never carries forward on closed market days |
| `yahoo` | Local | Daily `07:00` local (`23:00Z` at `+08:00`) | 7 days | 365 days | Off unless `yahoo.enabled = true`; writes via `wealth.put_price`. Without a holding nothing is requested or recorded (see below) |
| `coingecko` | Local | Daily `07:00` local (`23:00Z` at `+08:00`) | 1 day + open earlier days | From first run | Spot price via `simple/price`; earlier days close via `market_chart/range`; `backfill` reaches back to the first collected day. Without a holding nothing is requested or recorded |

Production runs add up to 60 s of random jitter to scheduled slots and enforce HTTPS-only transport with HTTP redirects disabled.

**AWS requests:** a new installation asks for 90 days in one request. When AWS pages that answer, nothing of it is stored and the collector changes to 7-day requests: the newest 7 days five minutes later, then one older week per run, five minutes apart. These extra runs are billed ($0.01 each, about 13 in total) and happen once. When the long answer is unusable, the run fails and the next daily run starts with the newest 7 days instead of repeating it. A failed AWS run is never repeated before the next daily slot unless AWS sends `Retry-After` or the configuration changed during the request; then it is asked once more with the new configuration.

**Price sources without a holding:** while no holding uses `yahoo` or `coingecko`, an enabled source sends no request and its status does not change (a new source keeps *waiting for the first run*; one that has run before becomes *stale*). The first holding is noticed within a minute after `sync-config` and gets the whole initial history of the table above.

**GitHub run lists:** the completed CI runs of the last 42 days are checked every hour, because a finished run can be started again for 30 days. The collector sends the `ETag` of each list; GitHub answers `304 Not Modified` for a list that did not change, which does not count against the hourly limit.

**AWS caveats:** Cost Explorer returns `UsageQuantity` with unit `N/A` for many services grouped by `SERVICE`, so usage rows are omitted whenever units are `N/A` or mixed within a service-day. `Estimated` follows each returned `ResultsByTime` period (`true` until AWS marks the period invoiced/final).

---

## Synchronising configuration (`sync-config`)

Starting `docker compose --profile insights up -d` alone leaves fresh seeded sources disabled (`configured = false`) until `sync-config` runs. PostgreSQL is not published to host port `5432` in the default Compose stack, so run `sync-config` as a one-off container on the internal Compose network using the mounted `/etc/penatia/insights.toml` and the separate `insights_config` role:

```sh
docker compose --profile insights run --rm \
  -e PENATIA_INSIGHTS_CONFIG_DATABASE_URL="postgres://insights_config:${PENATIA_INSIGHTS_CONFIG_DB_PASSWORD}@postgres:5432/penatia" \
  insights-collector sync-config
```

Re-run `sync-config` after **every** edit to `insights.toml` (and before restarting the collector if repositories, bills, budgets, or holdings changed). The running `run` daemon reloads and validates `insights.toml` on every source run and refuses stale repository plans and accepted gaps until `sync-config` has run.

- Sources that are disabled or missing a readable required secret file are marked `configured = false` without making any outbound request.
- Removed repositories are marked `hidden = true` (history is kept); showing a hidden repository again keeps its original `added_at`, so repair the days it was hidden with `backfill --source github --from <date>`.
- Removed bill versions are end-dated to today (UTC) if already started, or deleted if not yet started. Attempting to alter or delete a version with posted charges is rejected by the database trigger and rolls back the sync.
- `sync-config` never reads `PENATIA_INSIGHTS_DATABASE_URL`, and `run`/`once`/`backfill`/`rebuild-snapshots` never read `PENATIA_INSIGHTS_CONFIG_DATABASE_URL`. Both validate the exact expected PostgreSQL role before making any TCP connection.

---

## Manual prices and manual balances

**Manual market prices and manual balances are entered by the owner in the browser** ("Set price" and "Update balance" on the Wealth page, through the gateway's `POST /api/v1/insights/wealth/prices` and `POST /api/v1/insights/wealth/balances` endpoints).

`penatia-insights-collector` intentionally has **no** `set-price` or `set-balance` command, and its `insights_collector` and `insights_config` database roles have no permission to write manual valuations or read `wealth.valuation` / `wealth.snapshot`.

---

## Failure states and operator actions

A failed request stores nothing: no observation, no coverage, no zero. When the request for current data fails, the stored state does not change except for the failure columns. When a request for older days fails, the current data of the same run is already stored. `last_error` starts with the date range that failed, for example `days 2025-12-29 to 2026-01-28: ...`, and `last_success_at` does not move. When several ranges fail, the error that ended the run comes first and decides the next attempt. The cursor stays where the last stored range put it.

| `last_error_kind` | Cause | Behaviour | Owner action |
|---|---|---|---|
| `auth` | HTTP 401, non-rate-limited 403, or missing/unreadable credential file after activation | No automatic retries until the next scheduled slot | Check or rotate the mounted secret file, verify token scopes, and re-run `once --source <id>`. |
| `rate_limited` | HTTP 429 or HTTP 403 with `Retry-After` / `X-RateLimit-Remaining: 0` | Honours the full `Retry-After` / `X-RateLimit-Reset` deadline, with an exhausted quota the later of the two; defers durably when longer than inline retry cap. A 403 is never repeated before the next scheduled slot | Wait for quota reset; avoid overlapping backfills. |
| `network` | Connection timeout, DNS, TLS, body-read timeout, or transport failure | Retries with exponential backoff + jitter | Check outbound network/DNS and system CA certificates (`ca-certificates`). |
| `upstream` | HTTP 5xx, rejected 3xx redirect, unexpected 4xx, or database write failure | Retries on 5xx with backoff + jitter; records failure so broken writes never loop every 60 s. Two older ranges in a row that fail with 5xx end the pass; it continues there after 5 minutes, once | Wait for provider recovery or inspect collector logs. |
| `parse` | Unexpected response shape, invalid pagination cursor, future date, credential echo, or non-USD currency | Fails honestly without writing guessed values | Check whether the provider changed its payload; update the adapter. |
| Incomplete run (`last_incomplete_at`) | Truncated results, missing bucket outside lag, usage result without its token totals, fewer different CI runs than advertised, missing commit stats, undated review, missing requested crypto symbol, or older days still open | Existing `complete` days stay untouched; verified sibling slices are kept; the other days are marked `partial`/`incomplete` and requested again once per day | None, or `[[accepted_gap]]` when the provider never answers; use `backfill` to repair a range at once when the provider has recovered. |
| `upstream`, "changed" configuration | Repositories, accepted gaps, market holdings or the local UTC offset changed during a run, or `insights.toml` was edited without `sync-config` | Nothing of that request is stored. The refusal has the kind `upstream`, because there is no kind for a configuration error; the text says what differs. The source is due again at once: every pass of the running collector (once a minute) compares the configuration again, without a request while it still differs | Run `sync-config` if `insights.toml` changed; the next pass uses the new plan, also for a daily source. |

A pull-request or workflow title that looks like a credential but is not one of the mounted secrets is left out (the event is stored without a title, with a warning in the log). A mounted secret anywhere in an answer fails the run.

A `backfill` holds the lock of its source for one chunk at a time. Between chunks it waits up to 90 seconds for a scheduled run that is due, so a long repair does not stop current data. Its first chunk refuses to start while another run of the same source is active.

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

## Live smoke test and test fixtures

An opt-in, read-only smoke test issues **at most one bounded read-only request per enabled provider** (never run in CI):

- `github`: `GET /repos/{owner}/{repo}/commits?per_page=1` for the first configured repo
- `anthropic`: `GET /v1/organizations/cost_report?...&limit=1` (1-day window)
- `openai`: `GET /v1/organization/costs?...&limit=1` (1-day window)
- `openrouter`: `GET /api/v1/activity`
- `aws`: 1 `GetCostAndUsage` request for yesterday (ONLY when `PENATIA_LIVE_ALLOW_AWS=1`)
- `fx`: `GET /v1/{from}..{to}?base=USD&symbols=SGD`
- `yahoo`: `GET /v8/finance/chart/{symbol}?range=5d&interval=1d` (requires a configured `yahoo` holding)
- `coingecko`: `GET /api/v3/simple/price?ids={id}&vs_currencies={ccy}` (requires a configured `coingecko` holding)

Run manually against real accounts:

```sh
PENATIA_INSIGHTS_CONFIG=/path/to/insights.toml \
cargo test -p penatia-insights-collector --features live -- --ignored --nocapture
```

The smoke probe fails if zero enabled providers are configured or if any enabled Yahoo/CoinGecko source lacks a configured holding, preventing silent zero-request passes.

**Fixture provenance and unverified live behaviour:**
All JSON fixtures under `crates/penatia-insights-collector/tests/fixtures/` are **constructed from each provider's public API reference** (GitHub REST Commits/Pulls/Reviews/Actions, Anthropic Admin Cost & Usage Reports, OpenAI Organization Costs & Completions/Embeddings Usage, OpenRouter Activity, AWS Cost Explorer `GetCostAndUsage`, Frankfurter Time Series, Yahoo Finance v8 Chart, and CoinGecko Simple Price / Market Chart Range), not yet captured from live provider accounts. Live account scopes, pagination edge cases, and real rate-limit headers remain to be verified with the opt-in live smoke test once real keys are provisioned.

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
