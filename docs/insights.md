# Penatia Insights — Backend, Schema, Security & API Reference

Penatia Insights is an optional, single-owner analytics and personal-finance module hosted inside the Penatia gateway (`penatia`). It is disabled by default; when disabled, the gateway registers no Insights or module routes, touches no Insights database role, reads no Insights environment variable, and exposes nothing observable to any HTTP or browser client.

---

## 1. Data Model

Migration [`migrations/0007_insights.sql`](../migrations/0007_insights.sql) creates three dedicated schemas owned by the non-login role `penatia_insights_owner` and completely isolated from the existing `app` and `telemetry` schemas.

### Schemas & Tables

1. **`activity`** — Development activity, work-spending observations, coverage, and recurring bills:
   - `activity.source`: 9 seeded collector sources (`github`, `anthropic`, `openai`, `openrouter`, `aws`, `fixed`, `fx`, `yahoo`, `coingecko`); `dbs_csv` is synthesized from `ledger.import_batch` as the 10th source on `/sources`. Tracks configuration, schedule (`interval_s`, `lag_s`), outcome timestamps (`last_attempt_at`, `last_success_at`, `last_failure_at`, `last_incomplete_at`, `next_attempt_at`), redacted error metadata, and `day_basis` (`utc` or `local`).
   - `activity.coverage`: Per-`(source, day)` completeness record with `state` (`complete`, `partial`) and `reason` (`open`, `settling`, `pending`, `incomplete`, required iff `partial`).
   - `activity.observation`: Per-`(source, metric, entity, day)` numeric measurement (`commits`, `additions`, `deletions`, `reviews`, `cost`, `usage`, `level`, `rate`) with `unit`, `estimated`, and `fetched_at`. A `BEFORE` trigger (`activity.observation_fixed_guard`) enforces insert-only immutability on posted `source = 'fixed'` rows.
   - `activity.event`: Discrete events (`pull_request`, `ci_run`) with a `CHECK` constraint (`activity.event_link`) restricting `url` to canonical GitHub PR/action-run URLs (`https://github.com/{repo}/pull/{n}` or `.../actions/runs/{n}`) or `NULL`.
   - `activity.repo`: Configured GitHub repositories (`id`, `name`, `slot`, `hidden`, `added_at`).
   - `activity.bill`: Versioned recurring USD bills (`monthly` / `yearly`, `day_of_month` 1–31, `month_of_year` 1–12, `starts_on`, `ends_on`). Helper functions `activity.bill_due_dates` and `activity.bill_schedule` compute charge dates (clamping day 29–31 to the month's last day); trigger `activity.bill_version_guard` rejects overlaps, interval changes, two versions due in the same period, ID changes, edits of posted versions, and deletions unless unposted with `starts_on > penatia.bill_today`.
   - `activity.budget`: Monthly budgets (`anthropic`, `openai`, `openrouter`, `aws`, `fixed` in USD, and `personal` in SGD).
   - `activity.setting`: Key-value operational settings (`local_utc_offset_minutes = 480`, `base_ccy = SGD`, `work_ccy = USD`).

2. **`ledger`** — Personal spending ledger (SGD):
   - `ledger.state`: Singleton row (`id = true`) locked `FOR UPDATE` by every ledger write transaction to serialise concurrent mutations and rule previews.
   - `ledger.category`: 8 seeded spending categories (`Groceries`, `Dining`, `Transport`, `Utilities`, `Subscriptions`, `Health`, `Shopping`, `Travel`).
   - `ledger.import_batch`: Imported CSV batches keyed by `(account, sha256)` with optional certified statement coverage (`period_from`, `period_to`) and `rejected_rows`.
   - `ledger.rule`: Pattern-matching categorisation/flow rules (`match_type`: `contains` or `exact`, `priority` ascending, unique on `(match_type, pattern)`).
   - `ledger.transaction`: Manual and CSV-imported transactions with optimistic-concurrency `version`, `origin` (`manual` / `csv`), `status` (`posted` / `superseded`), `flow` (`spend` / `income` / `transfer` / `work`), `category_by` (`manual` / `rule`), `duplicate_of`, `client_id`, and `fingerprint` (occurrence-numbered deduplication key).
   - `ledger.duplicate_pair`: Persisted duplicate-resolution pairs (`same` / `both`).
   - `ledger.subscription_decision`: Persisted `confirmed` / `dismissed` subscription candidate decisions.

3. **`wealth`** — Net-worth holdings, positions, valuations, and daily SGD snapshots:
   - `wealth.account`: Named wealth accounts (e.g. DBS savings, Brokerage, Crypto wallet, CPF, Property).
   - `wealth.holding`: Tracked `market` and `manual` holdings (`class`: `cash`, `equities`, `crypto`, `cpf`, `property`, `other`; `liquid`; `opened_on`; `closed_on`; `price_source`: `yahoo`, `coingecko`, `manual`).
   - `wealth.position`: Dated share/unit quantities and optional native cost basis for `market` holdings.
   - `wealth.valuation`: Unified daily price (`px:<symbol>`), FX (`fx:USD/SGD`), and manual balance (`bal:<holding_id>`) series keyed by `(subject, day, source, ccy)`. Manual prices win same-day ties over fetched prices; currencies never mix; `manual` holdings only read `bal:<id>` manual entries.
   - `wealth.snapshot`: Materialised per-`(day, holding_id)` SGD and native valuations, carry-forward `input_day`, and state (`ok`, `price_missing`, `fx_missing`, `no_balance`).
   - `SECURITY DEFINER` stored functions (all owned by `penatia_insights_owner`, `SET search_path = wealth, activity, pg_temp`):
     - `wealth.rebuild_snapshots(date, date)`
     - `wealth.ensure_snapshots(date)`
     - `wealth.set_manual_balance(text, date, numeric, date, timestamptz)`
     - `wealth.set_manual_price(text, date, numeric, date, timestamptz)`
     - `wealth.put_price(text, date, text, numeric, text, timestamptz)`
     - `wealth.refresh_after_config(date)`

### Money, Clock, and Honesty Rules

- **No floating-point money**: Every monetary value is stored as `numeric(14,2)`, transported across SQL as `numeric::text`, computed in Rust using exact integer minor units (`i64`/`i128`), and serialised in JSON as a fixed 2-decimal string (e.g. `"488.29"`).
- **Explicit clock everywhere**: No Insights SQL statement or function calls `now()`, `CURRENT_DATE`, or `clock_timestamp()`. Every instant and calendar day (`today_utc`, `today_local`, `recorded_at`) is bound explicitly by the caller.
- **No fabricated zeros**: Missing, unconfigured, failed, or uncovered data produces `null` rather than `0.00`. Partial, stale, estimated, pending, and manual states are always surfaced via `status`, `flags`, and `coverage`.
- **Day-classification precedence**: Across every view, each `(source, day)` is classified by one shared rule: `not_configured` → `awaiting` → `missing` → `error` → `incomplete` → `pending` → `settling` → `open` (closed-day check) → `stale` → `complete` (with `estimated` carried alongside known values).

---

## 2. Database Roles & Privilege Matrix

Migration `0007_insights.sql` creates four cluster-wide roles, all initially `NOLOGIN`:

| Role | Purpose | Statement Timeout | Access Summary |
|---|---|---|---|
| `penatia_insights_owner` | Owns all objects in `activity`, `ledger`, `wealth` and all `SECURITY DEFINER` functions | — (never logs in) | Object owner only |
| `insights_web` | Used by the gateway (`InsightsDb`) | `5s` | Read `activity.*`, `wealth.{account,holding,position,valuation,snapshot}`; read/write `ledger.*` (`SELECT, USAGE` on sequences — no `setval`); execute `wealth.ensure_snapshots`, `wealth.set_manual_balance`, `wealth.set_manual_price`, `activity.bill_due_dates`, `activity.bill_schedule`, `activity.event_link`. Zero access to `app` or `telemetry`. |
| `insights_collector` | Used by the background collector | `30s` | Read/write `activity.{source (run-state cols),coverage,observation,event}`; read `activity.{repo,bill,budget,setting}`, `wealth.{account,holding,position}`; execute `wealth.put_price`, `wealth.rebuild_snapshots`, `activity.bill_due_dates`, `activity.bill_schedule`, `activity.event_link`. **Refused** `SELECT`/DML on `wealth.valuation`, `wealth.snapshot`, `ledger.*`, and manual write functions. |
| `insights_config` | Used by `sync-config` | `30s` | Manage configuration rows in `activity.{source (config cols),repo,bill,budget,setting}`, `wealth.{account,holding,position}`; execute `wealth.refresh_after_config`. **Refused** `SELECT`/DML on `wealth.valuation`, `wealth.snapshot`, `wealth.rebuild_snapshots`, `wealth.put_price`, manual functions, `activity.{observation,coverage,event}`, `activity.bill_schedule`, and `ledger.*`. |
| `penatia_app` | Existing gateway role | existing | Unchanged: **zero** privileges on `activity`, `ledger`, `wealth`. Used solely for owner liveness checks against `app.principals` and `app.grants`. |
| `penatia_telemetry` | Existing telemetry role | existing | Unchanged: **zero** privileges on `activity`, `ledger`, `wealth`. |

**Migration privilege note:** `0007_insights.sql` runs `SET ROLE penatia_insights_owner` to create tables, functions, and `ALTER DEFAULT PRIVILEGES` owned by `penatia_insights_owner`. Running the migration therefore requires either a PostgreSQL superuser (as in `compose.yaml` and CI's `postgres` user) or a role granted membership in `penatia_insights_owner`. At runtime, **nothing** needs superuser privileges — the gateway connects to Insights schemas exclusively as `insights_web`.

`PUBLIC` has `REVOKE ALL` on all three schemas, tables, sequences, and functions (including default privileges for any future object created by `penatia_insights_owner`).

---

## 3. Access Control & Indistinguishability

Every Insights API route (`/api/v1/insights/*`) and module route (`/api/v1/modules`, `/api/v1/modules/a/*`) sits behind one gate middleware that executes **before** any Axum path, query, JSON, or body extractor and **before** method dispatch (every Insights route is registered for all HTTP methods).

### The Five Conditions

A request is admitted only if **all five** conditions hold:

- **(a) Enabled**: `[insights] enabled = true` in `penatia.toml`.
- **(b) Origin / Host**:
  - `Host` matches the configured canonical `insights.origin` authority exactly (case-insensitive host, canonical port).
  - If an `Origin` header is present (required on every non-`GET`/`HEAD` write request and checked whenever sent), it matches `insights.origin` exactly.
- **(c) Bearer token (or ticket for M2)**: A valid `Authorization: Bearer <token>` header matching the configured owner principal (or, for `/api/v1/modules/a/{ticket}/{file}`, a valid unexpired in-memory ticket issued to the owner whose stored token digest still matches).
- **(d) Owner identity**: The authenticated principal's durable ID equals the single `owner_id` resolved at startup, with kind `user` and global `admin` grant. A second global admin, a reader, or an agent is rejected.
- **(e) Live database check**: Against `app.principals` and `app.grants` (via the `penatia_app` pool), the owner row is not revoked (`revoked_at IS NULL`), has kind `user`, still holds an unexpired `all`/`admin` grant at the request clock, and the presented token SHA-256 still matches the live digest.

### What Is and Is Not Observable

- **When disabled**: No Insights or module route is merged into the router. Every request hits the base gateway fallback (`404 Not Found`), and no response from `/api/v1/provisioning`, any other API route, or the public web root mentions `insights`.
- **When enabled, for any failed gate check** (wrong/missing token, second admin, reader, agent, revoked/expired owner, rotated digest, LAN `Host`, wrong loopback port, foreign `Origin`, malformed body, 2 MiB oversize body, or unsupported HTTP method — even from the owner): the gate rejects immediately **without reading the request body** and returns the exact status, body, and header set of the base fallback (`/api/v1/nope`).
- **Read re-check**: After reading data and before returning `200`, handlers re-verify condition (e); if the owner was revoked or expired during the read, the response becomes the fallback `404`.
- **Write commit serialisation**: Every write handler runs inside an `insights_web` transaction and, immediately before `COMMIT`, acquires a `FOR SHARE` lock on the owner's `app.principals` and `app.grants` rows on the `penatia_app` pool, samples the clock *after* the locks return, and re-checks conditions (d) and (e). If the check fails, the `insights_web` transaction rolls back and the handler returns the fallback `404`. A concurrent revocation waits for the `FOR SHARE` lock to release after commit and then takes effect immediately for the next request.
- **Request budget & caching**: Every Insights handler is bounded to 4 seconds (including liveness checks and locks) and sets `Cache-Control: no-store`.
- **Redaction**: Tokens, ticket URLs, request bodies, query strings, and uploaded file names are never logged or returned in error payloads.

---

## 4. Deployment & Operational Guides

### Network & Reverse-Proxy Requirements

- **Loopback or TLS terminator**: `insights.origin` accepts only `http://localhost[:port]`, `http://127.0.0.1[:port]`, `http://[::1][:port]`, or `https://<host>[:port]`.
- **Important (`Host` check caveat / P6)**: The `Host` header check protects against DNS rebinding and casual cross-host access, but it does **not** prove the physical network path or provide transport confidentiality. Always bind `penatia` to loopback (`127.0.0.1` / `[::1]`) or place it strictly behind a trusted TLS terminator. When `args.listen` is neither loopback nor unspecified, the gateway logs a startup warning.
- **Proxy path suppression for module tickets**: Ticket URLs take the form `/api/v1/modules/a/<ticket>/<file>`. Any reverse proxy or ingress in front of `penatia` **must suppress or redact the path** for `/api/v1/modules/a/*` in access logs so single-owner session tickets are never persisted to disk.

### Configuration & Startup Validation

Uncomment and populate the `[insights]` block in `deploy/penatia.toml`:

```toml
[insights]
enabled = true
owner = "tony"
origin = "http://127.0.0.1:8080"
```

Required environment variable when `enabled = true`:

- `PENATIA_INSIGHTS_WEB_DB_PASSWORD` (non-empty; sets `ALTER ROLE insights_web LOGIN PASSWORD ...` at startup).

Optional environment variables (when set and non-empty, enable login for the corresponding collector/config roles):

- `PENATIA_INSIGHTS_COLLECTOR_DB_PASSWORD`
- `PENATIA_INSIGHTS_CONFIG_DB_PASSWORD`

**Pre-seed startup validation**: When `enabled = true`, `insights_precheck` runs *before* any principal or grant is seeded or modified. The gateway exits non-zero (leaving `app.principals` and `app.grants` completely untouched) if any of these fail:

1. `insights.owner` is missing, matches zero `[[principal]]` entries of kind `user`, matches more than one, or its grant is not `admin`.
2. `PENATIA_INSIGHTS_WEB_DB_PASSWORD` is missing or empty (checked on both fresh and existing databases; its value is never echoed).
3. `insights.origin` is missing or not a canonical `http://` loopback or `https://` origin (no userinfo, path, query, fragment, uppercase DNS, or explicit default port).
4. `app.principals` already contains more than one active (`revoked_at IS NULL`) `user` row with that name.

After seeding, `insights_state` verifies again that the resolved owner ID is the sole active row and satisfies condition (e) before opening `InsightsDb` and mounting the router.

### Turning Insights Off & Revoking Database Logins

Set `enabled = false` (or remove the `[insights]` table) and restart `penatia`. A disabled start reads no Insights environment variables, executes no Insights queries, makes **zero** changes to `pg_roles`, and merges no Insights or module routes. Because a disabled restart intentionally leaves `pg_roles` untouched, any previously enabled Insights logins still work until the operator revokes them as the database owner:

```sql
ALTER ROLE insights_web NOLOGIN PASSWORD NULL;
ALTER ROLE insights_collector NOLOGIN PASSWORD NULL;
ALTER ROLE insights_config NOLOGIN PASSWORD NULL;
```

### Withdrawing the Owner (Immediate & Durable)

Because `penatia.toml` re-seeds principals and grants at every start, a database-only revocation lasts only until the next restart if `insights.owner` still names a file entry. Follow these three steps in order:

1. **Change `penatia.toml` first**: disable Insights (`enabled = false`), name another `owner`, or remove/downgrade the `[[principal]]` entry.
2. **Apply immediate cutoff in the running gateway**: as the database owner, set `revoked_at` on the owner row in `app.principals`, expire **every** matching `all`/`admin` grant in `app.grants` at or before now, or replace the owner's token digest. Every in-flight read re-check, subsequent Insights API call, `/api/v1/modules` request, and already-issued `/api/v1/modules/a/*` ticket immediately fails check (e) and returns the fallback `404`.
3. **Restart when convenient**: the updated config takes durable effect on restart (and if turning Insights off completely, revoke the three Insights database logins as shown above).

### Entering Manual Prices & Balances

Manual entries are written through the HTTP API (or the browser dialogs wired to it), never by the collector:

- **Manual balance** (`POST /api/v1/insights/wealth/balances`): For `kind = "manual"` holdings only (e.g. CPF, bank cash, property). Requires `holding_id`, `day` (not in the future relative to `today.local`), and non-negative 2-decimal `amount`. Updates today's and forward snapshots without rewriting days before `day`.
- **Manual price** (`POST /api/v1/insights/wealth/prices`): For open `kind = "market"` holdings only (e.g. `price_source = "manual"`, or overriding a missing/stale Yahoo/CoinGecko day). Requires `holding_id`, strictly positive decimal `price`, and non-future `day`. Always stored in the holding's own currency (`holding.ccy`); wins same-day ties over fetched prices and immediately rebuilds snapshots from `day` through `today.local`.

---

## 5. HTTP API Reference

All Insights endpoints live under `/api/v1/insights`, return `application/json; charset=utf-8` with `Cache-Control: no-store`, reject unknown query parameters and unknown or duplicate JSON object keys (`400 bad_request`), and enforce request body limits (32 KiB JSON, 1 MiB CSV).

### Read Endpoints

| # | Method & Path | Query Params | Purpose |
|---|---|---|---|
| 1 | `GET /api/v1/insights/sources` | — | Status, flags, coverage, timestamps, and redacted errors for all 10 sources. |
| 2 | `GET /api/v1/insights/today` | — | Overview summary across Activity, Work spending, Personal spending, Wealth, and Needs attention. Block-level store failures populate `errors` and set the failed block to `null` instead of returning `503`. |
| 3 | `GET /api/v1/insights/activity` | `range` (`7d`\|`mtd`\|`30d`\|`90d`, default `30d`), `repo` (optional) | Heatmap, streaks, PR funnel, CI pass rate, per-repo breakdown, and recent activity. |
| 4 | `GET /api/v1/insights/activity/day` | `day` (`YYYY-MM-DD`, required), `repo` (optional) | Single UTC day commit/review/PR/CI breakdown. |
| 5 | `GET /api/v1/insights/activity/repo` | `repo` (required `owner/repo`), `range` (`7d`\|`mtd`\|`30d`\|`90d`, default `30d`) | Repository-scoped activity view. |
| 6 | `GET /api/v1/insights/spending/work` | `range` (`mtd`\|`14d`\|`30d`\|`90d`, default `mtd`), `fixed` (`0`\|`1`, default `1`) | Monthly USD spend, budget state, projection, provider/model/bill breakdowns, daily series, pace, and indicative SGD FX conversion. |
| 7 | `GET /api/v1/insights/spending/personal` | `month` (`YYYY-MM`, default current local month) | Monthly SGD spend, coverage prefix, matched-day comparison, income / `income_recorded`, review queue, categories, subscriptions, and transaction list. |
| 8 | `GET /api/v1/insights/ledger/rules/preview` | `transaction_id` (required), `category` (required) | Preview matches and compute SHA-256 `preview` digest before confirming a categorisation rule. |
| 16 | `GET /api/v1/insights/wealth` | `ccy` (`SGD`\|`USD`, default `SGD`), `range` (`7d`\|`30d`\|`90d`\|`12m`, default `12m`), `scope` (`all`\|`liquid`, default `all`) | Net worth, liquid/illiquid split, 1d/1m/1y changes with walk-back anchors, allocation shares (sum to `100.0`), trend series, and per-holding valuations/P&L. |

### Write Endpoints

| # | Method & Path | Body / Query | Status & Notes |
|---|---|---|---|
| 9 | `POST /api/v1/insights/ledger/transactions` | JSON `{ client_id, merchant, amount, day, flow, category?, note?, account? }` | `201 Created` (or `200 OK` on identical `client_id` retry returning the current row). |
| 10 | `PATCH /api/v1/insights/ledger/transactions/{id}` | JSON `{ expected_version, merchant?, amount?, day?, flow?, category?, note? }` | `200 OK`; `409 conflict` on stale version; `422 invalid_transition` on disallowed bank-row flow change. |
| 11 | `POST /api/v1/insights/ledger/transactions/{id}/category` | JSON `{ category, rule?, expected_version, preview? }` | `200 OK`; `409 conflict`, `409 preview_changed`, or `409 rule_exists`. |
| 12 | `POST /api/v1/insights/ledger/transactions/{id}/duplicate` | JSON `{ resolution: "same" \| "both", expected_version, original_expected_version }` | `200 OK`; merges notes up to 403 chars (`manual + " · " + csv`) or clears duplicate flag. |
| 13 | `PUT /api/v1/insights/ledger/subscriptions/{merchant_key}` | Query `month` (`YYYY-MM`, optional); JSON `{ decision: "confirmed" \| "dismissed" \| "undecided" }` | `200 OK`; updates subscription candidate decision. |
| 14 | `POST /api/v1/insights/ledger/imports/preview` | Query `account`, `name`, optional `period_from` & `period_to`; body raw CSV (`text/csv`, ≤ 1 MiB) | `200 OK`; parses `dbs-v1` CSV, computes `sha256` and `preview` digest; `422 unknown_layout` on unrecognised headers. |
| 15 | `POST /api/v1/insights/ledger/imports` | Query `account`, `name`, optional `period_from` & `period_to`, required `sha256`, `preview`; body raw CSV (`text/csv`, ≤ 1 MiB) | `201 Created`; `409 already_imported` or `409 preview_changed`. |
| 17 | `POST /api/v1/insights/wealth/balances` | JSON `{ holding_id, day, amount }` | `200 OK`; updates manual balance and snapshots, returns updated Wealth view. |
| 18 | `POST /api/v1/insights/wealth/prices` | JSON `{ holding_id, day, price }` | `200 OK`; validates open market holding, `price > 0`, `day <= today.local`, returns updated Wealth view (`422 invalid` / `404 not_found`). |

### Private Module Routes

| # | Method & Path | Response & Behaviour |
|---|---|---|
| M1 | `GET /api/v1/modules` | Returns `{ "modules": [ { "id": "insights", "script": "/api/v1/modules/a/<ticket>/module.js", "style": "/api/v1/modules/a/<ticket>/module.css" } ] }` when `module.js` exists in the private web directory (`style` is `null` if `module.css` is absent; `modules: []` if the directory is missing or empty). Issues a fresh 256-bit (32-byte, 64-hex) random ticket (120 s TTL, 16-entry LRU cap per gateway instance). |
| M2 | `GET /api/v1/modules/a/{ticket}/{file}` | Serves only `module.js` (`text/javascript; charset=utf-8`) or `module.css` (`text/css; charset=utf-8`) from the private web directory with `Cache-Control: no-store` and `X-Content-Type-Options: nosniff`. Any other filename, expired/evicted ticket, or failed live owner check discards the ticket permanently and returns the fallback `404`. |

### Error Envelope

Structured errors from admitted Insights routes return `{ "error": "...", "code": "...", ... }` with codes: `bad_request` (`400`), `not_found` (`404`), `conflict` (`409`), `rule_exists` (`409`), `preview_changed` (`409`), `already_imported` (`409`), `invalid` (`422`), `invalid_transition` (`422`), `unknown_layout` (`422`), `unavailable` (`503`), `timeout` (`504`).

---

## 6. Deferred / Backlog

- Browser screens for editing budgets, holdings, positions, recurring bills, and categorisation rules (managed via config sync / SQL for now).
- Retention/pruning policy for historical `activity.event` CI workflow runs.
- Stage-3 multi-currency personal ledger and additional bank CSV formats beyond `dbs-v1`.

---

## 7. For Integration

To keep parallel task branches conflict-free, the following shared-file updates are deferred to the integration step (`penatia#22`):

1. **`README.md`**: Add a short bullet under Features noting optional single-owner Insights (`docs/insights.md`) — off by default, enabled via `[insights]` in `penatia.toml` and `PENATIA_INSIGHTS_WEB_DB_PASSWORD`.
2. **`migrations/README.md`**: Add row for `0007_insights.sql`:
   `| 0007_insights.sql | Create Insights roles (penatia_insights_owner, insights_web, insights_config, insights_collector), activity/ledger/wealth schemas, seeds, triggers, wealth snapshot functions, and least-privilege grants |`
3. **`docs/SKELETON.md`**: List `crates/penatia-insights` (pure domain logic & ports), `crates/penatia-store/src/insights.rs` (`InsightsDb` + owner-liveness port), and `crates/penatia-app-http/src/insights.rs` (gated Insights & private module router).
4. **Compose / CI / Dockerfile notes**:
   - Ensure the gateway service in `compose.yaml` receives `PENATIA_INSIGHTS_WEB_DB_PASSWORD` (and optional `PENATIA_INSIGHTS_COLLECTOR_DB_PASSWORD` / `PENATIA_INSIGHTS_CONFIG_DB_PASSWORD`) when the `insights` profile is active, and mounts or copies the private web directory beside `web` (`/usr/share/penatia/web-private`).
   - CI's `migrations` job automatically picks up `migrations/0007_insights.sql` via `migrations/0*.sql` (verified with `postgres:17` superuser and idempotent second application).
   - Run `cargo build --workspace && cargo deny check licenses` after reconciling `Cargo.lock` between `#17` and `#19`.
