# Penatia Insights — Backend, Schema, Security & API Reference

Penatia Insights is an optional, single-owner analytics and personal-finance module hosted inside the Penatia gateway (`penatia`). It is disabled by default; when disabled, the gateway registers no Insights or module routes, touches no Insights database role, reads no Insights environment variable, and exposes nothing observable to any HTTP or browser client.

---

## 1. Data Model

Migration [`migrations/0007_insights.sql`](../migrations/0007_insights.sql) creates three dedicated schemas owned by the non-login role `penatia_insights_owner` and completely isolated from the existing `app` and `telemetry` schemas.

**Release note:** `0007` is one migration until it is released, and it changed again: `ledger.transaction_changed()` no longer joins the rows before and after an update. A database made with an earlier build of this migration must be created again; there is no upgrade between those builds.

### Schemas & Tables

1. **`activity`** — Development activity, work-spending observations, coverage, FX rates, and recurring bills:
   - `activity.source`: 9 seeded collector sources (`github`, `anthropic`, `openai`, `openrouter`, `aws`, `fixed`, `fx`, `yahoo`, `coingecko`); `manual:<holding_id>` (in holding display order) and `dbs_csv` are synthesized at read time and appended in catalogue order on `/sources`. Tracks configuration, schedule (`interval_s`, `lag_s`), outcome timestamps (`last_attempt_at`, `last_success_at`, `last_failure_at`, `last_incomplete_at`, `next_attempt_at`), `data_as_of`, `covered_through`, redacted error metadata, and `day_basis` (`utc` or `local`).
   - `activity.coverage`: Per-`(source, day)` completeness record with `state` (`complete`, `partial`) and `reason` (`open`, `settling`, `pending`, `incomplete`, required iff `partial`).
   - `activity.observation`: Per-`(source, metric, entity, day)` numeric measurement (`commits`, `additions`, `deletions`, `reviews`, `cost`, `usage`, `level`, `rate`) with `unit`, `estimated`, and `fetched_at`. USD/SGD FX rates are stored here (`source = 'fx'`, `metric = 'rate'`, `entity = 'USD/SGD'`); a trigger notes in `activity.rate_day` since when a day has a rate, because the collector replaces a rate by deleting and inserting it. A `BEFORE` trigger (`activity.observation_fixed_guard`) enforces insert-only immutability on posted `source = 'fixed'` rows.
   - `activity.event`: Discrete events (`pull_request`, `ci_run`) with a `CHECK` constraint (`activity.event_link`) restricting `url` to canonical GitHub PR/action-run URLs (`https://github.com/{repo}/pull/{n}` or `.../actions/runs/{n}`) or `NULL`.
   - `activity.repo`: Configured GitHub repositories (`id`, `name`, `slot`, `hidden`, `added_at`).
   - `activity.bill`: Versioned recurring USD bills (`monthly` / `yearly`, `day_of_month` 1–31, `month_of_year` 1–12, `starts_on`, `ends_on`). Helper functions `activity.bill_due_dates` and `activity.bill_schedule` compute charge dates (clamping day 29–31 to the month's last day); trigger `activity.bill_version_guard` rejects overlaps, interval changes, two versions due in the same period, ID changes, edits of posted versions, and deletions unless unposted with `starts_on > penatia.bill_today`, while allowing `INSERT ... ON CONFLICT (id, starts_on) DO UPDATE` to reach the `BEFORE UPDATE` guard.
   - `activity.budget`: Monthly budgets (`anthropic`, `openai`, `openrouter`, `aws`, `fixed` in USD, and `personal` in SGD).
   - `activity.setting`: Key-value operational settings (`local_utc_offset_minutes = 480`, `base_ccy = SGD`, `work_ccy = USD`).

2. **`ledger`** — Personal spending ledger (SGD):
   - `ledger.state`: Singleton row (`id = true`) locked `FOR UPDATE` by every ledger write transaction to serialise concurrent mutations and rule previews.
   - `ledger.category`: 8 seeded spending categories (`Groceries`, `Dining`, `Transport`, `Utilities`, `Subscriptions`, `Health`, `Shopping`, `Travel`).
   - `ledger.import_batch`: Imported CSV batches keyed by `(account, file_sha256)` with optional certified statement coverage (`period_from`, `period_to`) and row counts (`rows_new`, `rows_duplicate`, `rows_rejected`).
   - `ledger.rule`: Pattern-matching categorisation/flow rules (`match_type`: `contains` or `exact`, `priority` ascending, unique on `(match_type, pattern_key)`).
   - `ledger.transaction`: Manual and CSV-imported transactions with optimistic-concurrency `version` (bumped by 1 on every mutation including pairing changes), `origin` (`manual` / `csv`), `status` (`provisional` / `posted` / `superseded`), `flow` (`spend` / `income` / `transfer` / `work`), `category_by` (`manual` / `rule` / `bank`), `rule_id`, `duplicate_of`, `superseded_by`, `fingerprint` (occurrence-numbered deduplication key for CSV rows, or `'manual:' || lower(client_id)` for manual rows — there is no separate `client_id` column), and `client_request_sha256` (canonical digest of the validated manual-entry request including `client_id` and raw supplied `account`).
   - `ledger.duplicate_pair`: Persisted `both` duplicate resolutions (`manual_id`, `bank_id`, `decided_at`). Resolving a pair as `same` does **not** insert here; it merges notes onto the bank row and sets `status = 'superseded'`, `superseded_by = bank_id` on the manual row.
   - `ledger.subscription_decision`: Persisted `confirmed` / `dismissed` subscription candidate decisions (an `undo` request deletes the row).
   - **Prepared evidence**, so that a report reads what it shows and not the whole ledger. It repeats what the rows above say and can be rebuilt from them:
     - It covers the rows booked up to `ledger.state.prepared_to`, the day of the last ledger write. A row booked ahead is not counted, queued or judged until its day has come; then every read judges it, until the next ledger write moves the day and stores the result. Whoever changes ledger rows with SQL holds a share lock on `ledger.state` until the end of the transaction, so ledger writes through the gateway wait for it.
     - `ledger.month_review`: how many rows of a month wait for a category or a duplicate decision. Kept by the triggers of `ledger.transaction`.
     - `ledger.merchant` (every spelling with its merchant key, newest spend row, first charge, whether the owner confirmed it as a subscription, whether a row of it waits for a category, and the one, two and three characters in a row that it contains, by which the preview of a rule finds the spellings with its pattern), `ledger.merchant_run` (the months in which a merchant was charged like the month before, and the run of three charges that ends there), `ledger.regular_merchant` (in which months such a merchant is listed as a subscription, because its newest charge up to then is in the category Subscriptions, or can be offered as one, because it had a run and its newest charge is in another category; stored as blocks of 1, 2, 4 … months, so that a report for any month looks up only its own merchants; and whether the owner has decided, which a trigger of `ledger.subscription_decision` keeps) and `ledger.month_coverage` (the last verified day of a month). Judged by the gateway, which alone knows the merchant key and the coverage rules.
     - `ledger.merchant_queue` and `ledger.month_queue`: what the triggers of `ledger.transaction` and `ledger.import_batch` found changed. Every ledger write judges the queue before it commits, under the ledger lock. A read judges what is still queued itself, stores nothing and never waits. Rows loaded or edited directly with SQL are therefore reported correctly at once.
     - `TRUNCATE` of `ledger.transaction`, `ledger.import_batch` or `ledger.subscription_decision` is refused (`22023`), because it runs none of these triggers. Use `DELETE`.

3. **`wealth`** — Net-worth holdings, positions, valuations, and daily snapshots:
   - `wealth.account`: Named wealth accounts (e.g. DBS savings, Brokerage, Crypto wallet, CPF, Property).
   - `wealth.holding`: Tracked `market` and `manual` holdings (`class`: `cash`, `equities`, `crypto`, `cpf`, `property`, `other`; `liquid`; `opened_on`; `closed_on`; `price_source`: `yahoo`, `coingecko`, `manual`).
   - `wealth.position`: Dated share/unit quantities and optional native cost basis for `market` holdings only (enforced both ways under the holding's row lock: `wealth.position_kind_guard` refuses a position on any other holding, and `wealth.holding_kind_guard` refuses to change the kind of a holding that has positions).
   - `wealth.valuation`: `known_since` is when a value of that key was first recorded; a trigger keeps it when a correction replaces the value. Daily market price (`px:<symbol>`) and manual balance (`bal:<holding_id>`) series keyed by `(subject, day, source, ccy)`. (FX rates live in `activity.observation`, not `wealth.valuation`.) Manual prices win same-day ties over fetched prices; currencies never mix; `manual` holdings only read `bal:<id>` manual entries.
   - `wealth.snapshot`: Materialised per-`(day, holding_id)` native-currency valuation (`value_native`, `ccy`), carried FX rate (`usd_sgd`, `fx_day`, NULL when no rate exists within 5 days), carry-forward `input_day`, and stored `state` (`ok`, `price_missing`, `no_balance`). Currency conversion to SGD or USD and `fx_missing` state (when `ccy != requested_ccy` and `usd_sgd IS NULL`) are derived at read time.
   - `SECURITY DEFINER` stored functions (all owned by `penatia_insights_owner`, `SET search_path = wealth, activity, pg_temp`):
     - `wealth.rebuild_snapshots(date, date)`
     - `wealth.ensure_snapshots(date)`
     - `wealth.set_manual_balance(text, date, numeric, date, timestamptz)`
     - `wealth.set_manual_price(text, date, numeric, date, timestamptz)`
     - `wealth.put_price(text, date, text, numeric, text, timestamptz)`
     - `wealth.refresh_after_config(date)`
     - the trigger functions `wealth.position_kind_guard()` and `wealth.holding_kind_guard()`, which no login role may execute directly

### Money, Clock, Honesty, and Coverage Rules

- **No floating-point money**: Ledger, bill and budget amounts are stored with a fixed scale of 2 decimals. `activity.observation.value` and `wealth.valuation.value` are unconstrained `numeric`, because they also hold counts, rates, sub-cent provider costs and prices with more decimals. All of them cross SQL as `numeric::text` and are computed in Rust with exact checked arithmetic (integer cents, or a scaled decimal for prices, rates and quantities). Amounts are serialised in JSON as 2-decimal strings (e.g. `"488.29"`), prices and rates as plain decimal strings. Entity-day costs are rounded half-away-from-zero to cents before summing. A result that does not fit is an error (`503`, or the failed block on Today); it is never reported as a missing value.
- **Explicit clock everywhere**: No Insights SQL statement or function calls `now()`, `CURRENT_DATE`, or `clock_timestamp()`. Every instant and calendar day (`today_utc`, `today_local`, `recorded_at`) is bound explicitly by the caller. All multi-statement reads execute inside `REPEATABLE READ READ ONLY` transactions with `fetched_at <= as_of`, `occurred_at <= fetched_at`, and `day <= source_today` bounds. For prices, balances and exchange rates the bound is the time a value of that day was *first* recorded (`known_since`). The ledger is read as it was recorded at `as_of`; the next point says exactly what that means. Stored wealth snapshots carry no record time, so when the first price, balance or rate of a day was recorded after `as_of`, every day it can have changed is computed from the inputs known at `as_of`. Pull-request instants are compared as instants, whatever offset or fraction they are written with. Only the time a pull request occurred (was opened) must not be later than its fetch. Its merge or close time may be a little later, because GitHub's clock and the collector's differ, and does not hide it. A pull request counts as merged or closed only if that happened no later than the instant of the report, also within the same day; until then it is shown as open.
- **What a later change does to an earlier report**: A report made for an instant `T`, and the preview of a rule, leave out every transaction, import batch and subscription decision recorded after `T`. This includes accounts, merchant spellings, verified periods and subscription evidence that only those rows bring. An entry that a later bank row was paired with or has replaced is shown as it stood: alone, and counted once. A pair that exists is never parted by a later row, neither by an import nor by a new entry, even if that row is closer in days: it stands until the owner decides it or edits the day, amount or merchant of its entry. These later changes do appear, because the database keeps one current version of a row (Contract §3.3):
  - a correction of a manual balance, a price or an exchange rate for a day that already had one at `T`. The correction replaces the earlier value, which is not kept (Contract §2.3: it "replaces that day's value"). A report for an earlier moment therefore shows the latest correction, and shows it everywhere: in the holding, its history, the totals, the changes and the series. A value for a day that had none at `T` is left out;
  - what the owner edits in a transaction that was known at `T`: merchant, amount, day, flow, category, note, and with it `version` and, after an edit of day, amount or merchant, the pairs this entry leaves or joins. A confirmed rule does the same to the rows it matches;
  - the owner's decision (`same` or `both`) about two rows that were both known at `T`;
  - the current pattern of a rule, the list of categories and the personal budget, which carry no record time (a budget has the month it is effective from);
  - a subscription decision that was changed or undone after `T`: only the current decision is kept, with its time. The earlier one is gone, so the merchant is shown as undecided at `T`.
- **Dates**: Days and months are supported from 1900-01-01 to 9999-12-31. An earlier year is refused with `year must be 1900 or later`: `400` in a query, `422` in a JSON body, a rejected row in a file. Days written directly to the database have the same limit; the tables refuse any other day as the opening day of a holding, the first day of a bill, the day of a transaction, the period of an import and the `covered_through` of a source, and a closing day of a holding or a last day of a bill after 9999. The remaining date columns have no such check; what writes them must keep to the limit. An imported row may lie any time ahead; reports and the preview of a rule leave out every row whose day has not come. A confirmed rule does not touch such a row either: it still waits for a category on its day. An import looks up only the months its rows and its period touch, however far apart they are.
- **How much a read touches**: Reads of the ledger follow the size of the viewed months and of the answer, not of the history. The exception is a queue of prepared evidence that is not empty yet, for example after loading rows with SQL: every read then also judges what is queued, and takes longer the longer the queue is ([how to empty it](#loading-or-restoring-large-amounts-of-ledger-data)). The subscriptions block looks up the merchants that are listed in the viewed month and the first one that can be offered in it, for an old month as for the present one. A merchant that was first charged after the viewed month is not looked at, whether confirmed or not. The preview of a categorisation rule looks up the merchants with a waiting row that have every group of three characters of the pattern, and reads the rows of those that contain it. Rows booked ahead are not read; those whose day has come since the last ledger write are read by every report until the next one. A report for a past instant also looks through what was recorded after it; the pages always ask for the present, when there is nothing later.
- **Quote dates and timestamps**: A quote's `day` is its market date. `data_as_of` is the close of the last quoted day for a source whose day has ended. For a market that is still open on the current day (CoinGecko), it is the instant the latest price was fetched, because the end of that day is still in the future.
- **Provider comparison**: The rule that an excluded day on either side withholds a comparison is applied to the two sides of each comparison separately. `providers[].previous` is therefore `null` only for the provider that has the gap, while the others keep theirs. The month's total comparison covers every provider, so a gap at any of them withholds it.
- **No fabricated zeros**: Missing, unconfigured, failed, or uncovered data produces `null` rather than `0.00`. Partial, stale, estimated, pending, and manual states are always surfaced via `status`, `flags`, and `coverage`.
- **Coverage precedence (Contract §2.2)**:
  - **Source level first**: `not_configured` (excluded with `from`/`to` null), `awaiting` (excluded across requested dates), and `error` / `stale` (all requested days when `covered_through` is null, or days strictly after `covered_through` excluded under the source reason). For `fixed`, days `<= today_utc` with a coverage row missing a scheduled charge are treated as effectively `partial`/`incomplete`.
  - **Per-day 7-row table** (first matching row wins):
    1. No coverage row → `missing` (`null`, gap/excluded).
    2. `partial`/`incomplete`, or `open`/`settling`/`pending` outside the source's lag window (`open` = today only; `settling`/`pending` = today and `max(1, ceil(lag_s / 86400))` prior days) → `incomplete` (stored value as known subtotal if present, gap/excluded).
    3. `partial`/`pending` inside lag window → `pending` (`null`, ordinary lag).
    4. `partial`/`settling` inside lag window → `settling` (stored value or `null`, ordinary lag).
    5. `partial`/`open` on source's today → `open` (stored value or `null`, ordinary lag; counts as covered for Activity when every visible repo has explicit additive metrics).
    6. `complete` with any stored observation flagged `estimated` → `estimated` (stored value, covered, source listed in `coverage.estimated`).
    7. `complete` with no estimated observation → `complete` (stored value, or measured `0` for absent additive counts/costs, `null` for absent usage/levels/rates/prices; covered).

---

## 2. Database Roles & Privilege Matrix

Migration `0007_insights.sql` creates four cluster-wide roles, all initially `NOLOGIN`. `insights_web` also has `jit = off`: PostgreSQL's just-in-time compilation of queries is turned off for this role only, because compiling its short reads takes far longer than running them. It changes how a query runs, not what it may read. Contract §3.2 does not name this setting (see *Additions to the Contract*).

| Role | Purpose | Statement Timeout | Access Summary |
|---|---|---|---|
| `penatia_insights_owner` | Owns all objects in `activity`, `ledger`, `wealth` and all `SECURITY DEFINER` functions | — (never logs in) | Object owner only |
| `insights_web` | Used by the gateway (`InsightsDb`) | `5s` | Read `activity.*`, `wealth.{account,holding,position,valuation,snapshot}`; on `ledger`: `SELECT` on every table; `UPDATE` on `state`; `INSERT, UPDATE` on `transaction`, `rule`, `import_batch`; `INSERT` on `duplicate_pair`; `INSERT, UPDATE, DELETE` on `subscription_decision`; for the prepared evidence `INSERT, UPDATE` on `merchant`, `INSERT, DELETE` on `merchant_run`, `regular_merchant` and `month_coverage`, `DELETE` on the two queues, and nothing on `month_review`; `SELECT, USAGE` on sequences (no `setval`); no other write; execute `wealth.ensure_snapshots`, `wealth.set_manual_balance`, `wealth.set_manual_price`, `activity.bill_due_dates`, `activity.bill_schedule`, `activity.event_link`. Zero access to `app` or `telemetry`. |
| `insights_collector` | Used by the background collector | `30s` | Read/write `activity.{source (run-state cols),coverage,observation,event}`; read `activity.{repo,bill,budget,setting}`, `wealth.{account,holding,position}`; execute `wealth.put_price`, `wealth.rebuild_snapshots`, `activity.bill_due_dates`, `activity.bill_schedule`, `activity.event_link`. **Refused** `SELECT`/DML on `wealth.valuation`, `wealth.snapshot`, `ledger.*`, and manual write functions. |
| `insights_config` | Used by `sync-config` | `30s` | Manage configuration rows in `activity.{source (config cols),repo,bill,budget,setting}`, `wealth.{account,holding,position}`; execute `wealth.refresh_after_config`. **Refused** `SELECT`/DML on `wealth.valuation`, `wealth.snapshot`, `wealth.rebuild_snapshots`, `wealth.put_price`, manual functions, `activity.{observation,coverage,event}`, `activity.bill_schedule`, and `ledger.*`. |
| `penatia_app` | Existing gateway role | existing | Unchanged: **zero** privileges on `activity`, `ledger`, `wealth`. Used solely for owner liveness checks against `app.principals` and `app.grants`. |
| `penatia_telemetry` | Existing telemetry role | existing | Unchanged: **zero** privileges on `activity`, `ledger`, `wealth`. |

**Migration privilege note:** `0007_insights.sql` runs `SET ROLE penatia_insights_owner` to create tables, functions, and `ALTER DEFAULT PRIVILEGES` owned by `penatia_insights_owner`. Running the migration therefore requires either a PostgreSQL superuser (as in `compose.yaml` and CI's `postgres` user) or a role granted membership in `penatia_insights_owner`. At runtime, **nothing** needs superuser privileges — the gateway connects to Insights schemas exclusively as `insights_web`.

`PUBLIC` has `REVOKE ALL` on all three schemas, tables, sequences, and functions (including default privileges for any future object created by `penatia_insights_owner`).

---

## 3. Access Control & Indistinguishability

Every Insights API route (`/api/v1/insights/*`) and module route (`/api/v1/modules`, `/api/v1/modules/a/*`) sits behind one gate middleware that executes **before** any path, query, JSON, or body parsing and **before** method dispatch (every Insights route is registered for all HTTP methods).

### The Five Gate Conditions (Contract §2.1)

When `[insights] enabled = true`, a request is admitted only if **all five** conditions hold:

- **(a) Authority (`Host`)**: A single `Host` header matches the configured canonical `[insights] origin` authority (case-insensitive host, exact canonical ASCII-digit port presence/value).
- **(b) `Origin` header (when sent)**: If an `Origin` header is present on any request, it must be a single value matching `[insights] origin` byte-for-byte. Requests without an `Origin` header are permitted (the `Host` check and Bearer token / ticket still apply).
- **(c) Owner identity**: `Authorization: Bearer <token>` authenticates the single configured `owner_id` (`Principal::User(owner_id)`), or for `/api/v1/modules/a/{ticket}/{file}`, the 64-hex ticket maps to an unexpired in-memory ticket issued to `owner_id` (storing its `token_sha256`). Second global admins, readers, and agents are rejected.
- **(d) Live grant in memory**: The gateway's in-memory `Core` confirms `Principal::User(owner_id)` currently holds a live `all`/`admin` grant at the request clock.
- **(e) Live grant in database**: Against `app.principals` and `app.grants` (via the `penatia_app` pool), `owner_id` is an unrevoked `user`, its `token_sha256` matches the presented token's digest, and it holds an unexpired `all`/`admin` grant at the request clock.

### What Is and Is Not Observable

- **When disabled**: No Insights or module route is merged into the router. Every request hits the base gateway fallback (`404 {"error":"not found"}`), and no response from `/api/v1/provisioning`, any other API route, or the public web root mentions `insights`.
- **When enabled, for any refusal by the gate** (wrong/missing token, second admin, reader, agent, revoked/expired owner, rotated digest, LAN `Host`, wrong loopback port, or foreign `Origin`): the gate rejects immediately **without reading the request body** and returns the exact status, body, and header set of the base fallback (`/api/v1/nope`), whatever the method and body are. An unsupported method gets the same fallback, also from the owner. This is decided before check (e), so it needs no database and holds while the database is down. A malformed or oversized body from the owner, on a request that passes the gate, is an ordinary `400` or `413`.
- **Centralised final re-check on every response**: Before releasing **any** response (reads, module descriptor/assets, validation/body/parse errors, `404`/`409`/`422`/`503` store errors, and timeouts), handlers repeat conditions (c)–(e) at a fresh clock sample within the request's deadline. If the check fails, affected tickets are discarded and the response becomes the fallback `404`. If the database fails or does not answer in time, nobody was refused: see the next point.
- **When the database is down**: Once (a)–(d) have passed, a database that fails or does not answer check (e) in time gives `503 {"error":"insights data temporarily unavailable","code":"unavailable"}`, at the first check, at the repeated one and at the lock before a commit. Tickets stay valid, and there is no `Retry-After`, because the contract names no retry time. Anyone who fails (a)–(d) still gets the fallback `404`, so only a request that passes (a)–(d) can tell this from an installation without Insights. Besides the owner's own, that is a request with an owner token that was cut off only in the database while the gateway still holds the token and the grant in memory: the database that knows about it cannot be asked. It gets this `503` and no data.
- **Write commit serialisation**: Every write handler stages mutations inside an `insights_web` transaction and, immediately before `COMMIT`, acquires `FOR SHARE` locks on the owner's `app.principals` row and `all`/`admin` `app.grants` rows on the `penatia_app` pool, samples the clock *after* the locks return, and verifies (d) and (e) strictly against the locked rows. If the check fails or the lock/hold errors, the `insights_web` transaction rolls back. A failed check discards the affected tickets and returns the fallback `404`. A lock wait that runs out of time or a database error also rolls back, but proves nothing about the owner: the answer is `503 unavailable` and the tickets stay.
- **Single 4-second request budget & caching**: One absolute 4-second deadline is created at gate entry and shared across initial `(e)` check, body/file reads, database queries, `FOR SHARE` lock wait, and final re-check (reserving 250 ms for finalisation). Uncommitted work and in-flight lock waits are cancelled on timeout. A `COMMIT` already sent when the deadline passes can still take effect although the client gets `503`: a retried write must use the same `client_id` or `expected_version`, which makes the repetition safe. Every admitted response sets `Cache-Control: no-store`.
- **Redaction**: Tokens, ticket URLs, request bodies, query strings, uploaded file names, and raw PostgreSQL driver error texts are never logged. Error payloads for the admitted owner name the offending field or query key and may include the JSON parser's message; they never contain tokens, driver error texts, or anything for a caller who did not pass the gate.

---

## 4. Deployment & Operational Guides

### Network & Reverse-Proxy Requirements

- **Loopback or TLS terminator**: `insights.origin` accepts only `http://localhost[:port]`, `http://127.0.0.1[:port]`, `http://[::1][:port]`, or `https://<canonical-host>[:port]`. IPv6 literals must be valid RFC 5952 canonical addresses; numeric-ending hosts must be strict canonical 4-octet decimal IPv4 addresses; ports must be ASCII digits `1..=65535` without leading zeroes or default ports (`80`/`443`).
- **Important (`Host` check caveat / P6)**: The `Host` header check protects against DNS rebinding and casual cross-host access, but it does **not** prove the physical network path or provide transport confidentiality. Always bind `penatia` to loopback (`127.0.0.1` / `[::1]`) or place it strictly behind a trusted TLS terminator. When `args.listen` is neither loopback nor unspecified, the gateway logs a startup warning.
- **Proxy path suppression for module tickets**: Ticket URLs take the form `/api/v1/modules/a/<ticket>/<file>`. Any reverse proxy or ingress in front of `penatia` **must suppress or redact the path** for `/api/v1/modules/a/*` in access logs so single-owner session tickets are never persisted to disk.

### Configuration & Startup Validation

Uncomment and populate the `[insights]` block in `deploy/penatia.toml`:

```toml
[insights]
enabled = true
owner = "owner"
origin = "http://127.0.0.1:18080"
```

`owner` is the name of the principal in the shipped file. `origin` is exactly what the browser's address bar shows: Compose publishes port 18080 unless `PENATIA_HTTP_PORT` says otherwise; a gateway started by hand listens on port 8080 unless `--listen` says otherwise.

Required environment variable when `enabled = true`:

- `PENATIA_INSIGHTS_WEB_DB_PASSWORD` (non-empty; sets `ALTER ROLE insights_web LOGIN PASSWORD ...` at startup).

Optional environment variables (when set and non-empty, enable login for the corresponding collector/config roles):

- `PENATIA_INSIGHTS_COLLECTOR_DB_PASSWORD`
- `PENATIA_INSIGHTS_CONFIG_DB_PASSWORD`

**Pre-seed startup validation**: When `enabled = true`, `insights_precheck` runs *before* any principal or grant is seeded or modified. The gateway exits non-zero (leaving `app.principals` and `app.grants` completely untouched) if any of these fail:

1. `insights.owner` is missing, matches zero `[[principal]]` entries of kind `user`, matches more than one, or its grant is not `admin`.
2. `PENATIA_INSIGHTS_WEB_DB_PASSWORD` is missing or empty (checked on both fresh and existing databases; its value is never echoed).
3. `insights.origin` is missing or fails canonical origin validation.
4. `app.principals` already contains more than one active (`revoked_at IS NULL`) `user` row with that name.

After seeding, `insights_state` verifies again that the resolved owner ID is the sole active row and satisfies condition (e) before opening `InsightsDb` and mounting the router.

### Starting the Gateway

**With Compose**: uncomment the block above, add `PENATIA_INSIGHTS_WEB_DB_PASSWORD=` with a value of its own (`openssl rand -hex 24`) to `.env`, and run `docker compose up -d --build`. Compose passes the variable on; without it an enabled gateway stops with `PENATIA_INSIGHTS_WEB_DB_PASSWORD must be set and non-empty`. It passes on the two optional passwords as well; [the collector's guide](insights-collector.md#installation) uses them.

**By hand**, with a PostgreSQL 17 that has an empty database `penatia`, and the web application built into `web/dist` (`npm ci && npm run build` in `web/`). `gateway.toml` holds the principal and the block, here with `origin = "http://127.0.0.1:8080"`:

```toml
[[principal]]
name = "owner"
kind = "user"
token_env = "PENATIA_OWNER_TOKEN"
grant = "admin"

[insights]
enabled = true
owner = "owner"
origin = "http://127.0.0.1:8080"
```

```bash
export PENATIA_DATABASE_URL=postgres://postgres:<password>@127.0.0.1:5432/penatia   # runs the migrations
export PENATIA_APP_DB_PASSWORD=<secret> PENATIA_TELEMETRY_DB_PASSWORD=<secret>
export PENATIA_INSIGHTS_WEB_DB_PASSWORD=<secret>
export PENATIA_OWNER_TOKEN=<secret>
penatia serve --config gateway.toml --web-dir web/dist --listen 127.0.0.1:8080
```

`curl -H "Authorization: Bearer $PENATIA_OWNER_TOKEN" http://127.0.0.1:8080/api/v1/insights/sources` answers `200` when everything is in place. Any `404` means that the address, the token or the owner does not match (section 3).

### The Private Web Module

The pages of Insights are not part of the public web application. They are a module of two files, `module.js` and `module.css`, which the gateway reads from the directory **beside the web root, named like it plus `-private`**:

| Web root (`--web-dir` or `PENATIA_WEB_DIR`) | Private module directory |
|---|---|
| `web/dist` | `web/dist-private` |
| `/usr/share/penatia/web` (container image) | `/usr/share/penatia/web-private` |

- Without a web root, or if the web root has no `index.html`, there is no private module directory either.
- `npm run build` in `web/` produces both directories; [the guide of the pages](insights-ui.md#build-outputs-and-installation) describes them. The container image contains both. For an installation by hand copy both, side by side.
- If a file is missing or cannot be read, or if there is no web root, the API still works, but the owner gets `503` from `GET /api/v1/modules` and the pages say that a part of the app could not be loaded. The gateway then logs `the private web module cannot be served` at every such request. The line names no file and no directory (Contract A19): compare the two directories above.
- The directory must not be below the web root, where anyone could load the files.

### Turning Insights Off & Revoking Database Logins

1. If the collector is installed, stop it first; it keeps running until it is stopped:

```bash
docker compose --profile insights stop insights-collector
```

2. Set `enabled = false` (or remove `[insights]`) in `penatia.toml` and restart `penatia`. A disabled start reads no Insights environment variables, executes no Insights queries, makes **zero** changes to `pg_roles`, and merges no Insights or module routes.
3. Because a disabled restart intentionally leaves `pg_roles` untouched, revoke the three Insights database logins as the database owner:

```sql
ALTER ROLE insights_web NOLOGIN PASSWORD NULL;
ALTER ROLE insights_collector NOLOGIN PASSWORD NULL;
ALTER ROLE insights_config NOLOGIN PASSWORD NULL;
```

### Withdrawing the Owner (Immediate & Durable)

Because `penatia.toml` re-seeds principals and grants at every start, a database-only revocation lasts only until the next restart if `insights.owner` still names a file entry. Follow these three steps in order:

1. **Change `penatia.toml` first**: disable Insights (`enabled = false`), name another `owner`, or remove/downgrade the `[[principal]]` entry.
2. **Apply immediate cutoff in the running gateway**: as the database owner, set `revoked_at` on the owner row in `app.principals`, expire **every** matching `all`/`admin` grant in `app.grants` at or before now, or replace the owner's token digest. Every in-flight read/error re-check, write commit gate, subsequent Insights API call, `/api/v1/modules` request, and already-issued `/api/v1/modules/a/*` ticket immediately fails and returns the fallback `404`.
3. **Restart when convenient**: the updated config takes durable effect on restart (and if turning Insights off completely, stop `insights-collector` and revoke the three Insights database logins as shown above).

### Loading or Restoring Large Amounts of Ledger Data

Only a ledger write through the gateway empties the queues of the prepared evidence. A write judges the queue for about a second and leaves the rest to the next one, so it completes however long the queue is. Until the queue is empty, every read judges what is left itself: the reports are right, but slower.

- **Rows loaded with SQL** as the owner: load up to 100,000 rows at a time. Then run `ANALYZE` and the function below, before the next portion. It repeats a write that changes no figure until nothing is queued: an edit of the oldest transaction that names no field, only the expected version. Such an edit raises the `version` of that row and sets its `updated_at`; its merchant, amount, day, category and note stay as they are. Run `VACUUM ANALYZE` at the end. Set `origin` to the `origin` of `[insights]` in your `penatia.toml`; the gateway refuses any other address. The function needs `PENATIA_OWNER_TOKEN`. **With Compose** the database has no port on the host, so the function runs `psql` in the container of the database: leave `PENATIA_DATABASE_URL` unset and start it in the root directory of the repository after `set -a; . ./.env; set +a`. **By hand** it uses `psql` with the `PENATIA_DATABASE_URL` of the gateway.

<!-- A test in crates/penatia/src/serve.rs runs this block. -->
```bash
drain_queue() (
  origin=http://127.0.0.1:18080
  sql() {
    if [ -n "${PENATIA_DATABASE_URL:-}" ]; then
      psql -XAtq -v ON_ERROR_STOP=1 "$PENATIA_DATABASE_URL" -c "$1"
    else
      docker compose exec -T postgres psql -U penatia -d penatia -XAtq -v ON_ERROR_STOP=1 -c "$1"
    fi </dev/null
  }
  stop() { echo "stopped: $1" >&2; exit 1; }
  least='' idle=0
  while :; do
    left=$(sql "SELECT (SELECT count(*) FROM ledger.merchant_queue) + (SELECT count(*) FROM ledger.month_queue)") ||
      stop "the database gave no answer"
    echo "$left queued"
    [ "$left" -eq 0 ] && exit 0
    if [ -z "$least" ] || [ "$left" -lt "$least" ]; then
      least=$left idle=0
    else
      idle=$((idle + 1))
      [ "$idle" -lt 20 ] || stop "20 writes in a row did not shorten the queue"
    fi
    edit=$(sql "SELECT id || ' ' || json_build_object('expected_version', version) FROM ledger.transaction WHERE status <> 'superseded' ORDER BY booked_on, id LIMIT 1") ||
      stop "the database gave no answer"
    [ -n "$edit" ] || stop "no transaction to write to; add one in the application, which shortens the queue too"
    code=$(curl -sS -m 10 -o /dev/null -w '%{http_code}' -X PATCH -H "Authorization: Bearer $PENATIA_OWNER_TOKEN" \
      -H 'Content-Type: application/json' --data-raw "${edit#* }" \
      "$origin/api/v1/insights/ledger/transactions/${edit%% *}")
    case $code in
      200) ;;
      409 | 503) sleep 1 ;;
      *) stop "the gateway answered $code; check origin, PENATIA_OWNER_TOKEN and that Insights is on" ;;
    esac
  done
)
drain_queue
```

  Every `200` has judged a part. A `503` stores nothing and loses nothing, and a `409` means that the row was edited meanwhile; both are tried again. Any other answer ends the function, and so do 20 writes in a row that do not shorten the queue. In that case the database is too busy: let other work finish, run `ANALYZE`, and start it again. With several hundred thousand merchants and months queued, a report or a decision about a subscription can answer `503` until the queue is shorter, because it judges all of the rest itself; with 100,000 queued the page Personal took 2 to 3 s on a busy machine.
- **A full backup** (`pg_dump` and `pg_restore` with schema and data) needs nothing: the evidence is restored like every other table, and the triggers are created after the data.
- **A restore of data only** into an existing schema must use `--disable-triggers`. Otherwise the triggers count every row in `ledger.month_review` a second time.
- **Rebuilding the evidence**, if it was damaged or a restore went wrong: run this as the owner in one transaction. Reports are correct as soon as the whole block is committed, and the next ledger write stores the evidence. Afterwards the whole ledger is queued: run the function above.

<!-- The storage tests run this block. -->
```sql
DELETE FROM ledger.merchant_run;
DELETE FROM ledger.regular_merchant;
DELETE FROM ledger.merchant;
DELETE FROM ledger.month_coverage;
DELETE FROM ledger.month_review;
INSERT INTO ledger.month_review (month, uncategorised, duplicates)
SELECT date_trunc('month', booked_on::timestamp)::date,
       count(*) FILTER (WHERE duplicate_of IS NULL),
       count(*) FILTER (WHERE duplicate_of IS NOT NULL)
FROM ledger.transaction
WHERE booked_on <= (SELECT prepared_to FROM ledger.state)
  AND status <> 'superseded'
  AND (duplicate_of IS NOT NULL OR (flow = 'spend' AND category IS NULL))
GROUP BY 1;
INSERT INTO ledger.merchant_queue (merchant, month)
SELECT DISTINCT merchant, date_trunc('month', booked_on::timestamp)::date
FROM ledger.transaction
ON CONFLICT DO NOTHING;
INSERT INTO ledger.month_queue (month)
SELECT DISTINCT date_trunc('month', booked_on::timestamp)::date
FROM ledger.transaction WHERE origin = 'csv'
UNION
SELECT m::date
FROM ledger.import_batch,
     generate_series(date_trunc('month', period_from::timestamp),
                     date_trunc('month', period_to::timestamp) + INTERVAL '1 month',
                     INTERVAL '1 month') m
ON CONFLICT DO NOTHING;
```

### Entering Manual Prices & Balances

Manual entries are written through the HTTP API (or the browser dialogs wired to it), never by the collector:

- **Manual balance** (`POST /api/v1/insights/wealth/balances`): For open `kind = "manual"` holdings only (e.g. CPF, bank cash, property). Requires `holding_id`, `day` (`opened_on <= day <= today.local`, before `closed_on`), and non-negative 2-decimal `amount` (`0.00` to `99999999.00`). Checked in both the gateway and SQL; updates today's and forward snapshots without rewriting days before `day`.
- **Manual price** (`POST /api/v1/insights/wealth/prices`): For open `kind = "market"` holdings with a positive position on both `today.local` and `day`. Requires `holding_id`, strictly positive decimal `price` (`<= 99999999`, at most 8 decimal places), and `day` (`opened_on <= day <= today.local`, before `closed_on`). Checked in both the gateway and SQL; stored in the holding's own currency (`holding.ccy`), wins same-day ties over fetched prices, and rebuilds snapshots from `day` through `today.local`.

---

## 5. HTTP API Reference

All Insights endpoints live under `/api/v1/insights`, return `application/json; charset=utf-8` with `Cache-Control: no-store`, reject unknown query parameters and unknown or duplicate JSON object keys (`400 bad_request`), and enforce request body limits (`32 KiB` JSON, `1 MiB` CSV).

### Read Endpoints

| # | Method & Path | Query Params | Purpose |
|---|---|---|---|
| 1 | `GET /api/v1/insights/sources` | — | Status, flags, coverage, timestamps, redacted errors, `issues`, `to_check`, `worst`, and `review` across all catalogue sources. Block name for `errors`: `review`. If only the review counts cannot be read, `review` is `null` and the catalogue stays complete. If the catalogue itself, including `dbs_csv`, cannot be read, the response is `503`. |
| 2 | `GET /api/v1/insights/today` | — | Overview summary across Activity, Work spending, Personal spending, Wealth, Pace, Review, and Needs attention. Block-level failures or timeouts (each block has `1.2 s` for all its statements together, and all blocks together have `3 s`) populate `errors` (`"unavailable"` or `"timeout"`) and set failed blocks (and dependent `pace`/`attention` blocks) to `null` instead of returning `503`. |
| 3 | `GET /api/v1/insights/activity` | `range` (`7d`\|`mtd`\|`30d`\|`90d`, default `30d`), `repo` (optional) | Heatmap, streaks, PR funnel, CI pass rate, per-repo breakdown, and latest runs (at most 8). |
| 4 | `GET /api/v1/insights/activity/day` | `day` (`YYYY-MM-DD`, required, within heatmap span), `repo` (optional) | Single UTC day commit/review/PR/CI breakdown. |
| 5 | `GET /api/v1/insights/activity/repo` | `repo` (required `owner/repo` or `other`), `range` (`7d`\|`mtd`\|`30d`\|`90d`, default `30d`) | Repository-scoped PRs and failed CI runs. |
| 6 | `GET /api/v1/insights/spending/work` | `range` (`mtd`\|`7d`\|`30d`\|`90d`, default `mtd`), `fixed` (`0`\|`1`, default `1`) | Monthly USD spend, budget state, projection, provider/model/bill breakdowns, daily series, cost per merged PR, and indicative SGD FX conversion. |
| 7 | `GET /api/v1/insights/spending/personal` | `month` (`YYYY-MM`, default current local month) | Monthly SGD spend, verified coverage, comparison (whole-month vs whole-month for covered past months; matched prefix for current month), income / `income_recorded`, review queue, categories, subscriptions (judged on the whole history up to the viewed month), and transaction list. |
| 8 | `GET /api/v1/insights/ledger/rules/preview` | `transaction_id` (required), `category` (required) | Preview matches and compute SHA-256 `preview` digest before confirming a categorisation rule. |
| 16 | `GET /api/v1/insights/wealth` | `ccy` (`SGD`\|`USD`, default `SGD`), `range` (`7d`\|`30d`\|`90d`\|`12m`, default `12m`), `scope` (`all`\|`liquid`, default `all`) | Net worth, liquid/illiquid split, 1d/1m/1y changes with 5-day walk-back anchors, hierarchical allocation shares (sum to `100.0`), trend series, and per-holding valuations/P&L. |

### Write Endpoints

| # | Method & Path | Body / Query | Status & Notes |
|---|---|---|---|
| 9 | `POST /api/v1/insights/ledger/transactions` | JSON `{ client_id, merchant, amount, day, flow, category, note, account? }` (`category` is required and nullable; `note` is required; `account` is optional and non-null if sent) | `201 Created` (or `200 OK` on identical `client_id` retry returning the current row, independent of default account drift). |
| 10 | `PATCH /api/v1/insights/ledger/transactions/{id}` | JSON `{ expected_version, merchant?, amount?, day?, flow?, category?, note? }` (explicit `null` allowed only for `category`) | `200 OK`; `409 conflict` on stale version; `422 invalid_transition` on disallowed bank-row flow change. |
| 11 | `POST /api/v1/insights/ledger/transactions/{id}/category` | JSON `{ category, rule, expected_version, preview? }` (`rule` is required boolean; `preview` required when `rule = true`) | `200 OK`; `409 conflict`, `409 preview_changed`, or `409 rule_exists`. A rule updates all the previewed rows in one request or none. Up to 20,000 rows fit into the 4 s on a busy machine (2.4 to 3.2 s). 30,000 took about 3 s in the database alone and pass only when the machine is less busy. A rule for 45,000 to 60,000 rows exceeds the time: expect `503` on every retry, with nothing stored. |
| 12 | `POST /api/v1/insights/ledger/transactions/{id}/duplicate` | JSON `{ resolution: "same" \| "both", expected_version, original_expected_version }` | `200 OK`; `same` merges non-empty notes as `bank_note + " · " + manual_note` (up to 500 chars; omits `" · "` when either side is empty) and supersedes the manual row; `both` clears `duplicate_of` and records the pair in `ledger.duplicate_pair`. `409 conflict` as long as the bank row is booked ahead: until its day the entry stands alone everywhere, also in the answers of the other writes (`possible_duplicate: false`), and can be decided from that day on. |
| 13 | `PUT /api/v1/insights/ledger/subscriptions/{merchant_key}` | Query `month` (`YYYY-MM`, **required**); JSON `{ decision: "confirmed" \| "dismissed" \| "undo" }` | `200 OK`; returns `{ subscriptions, review_total }`. |
| 14 | `POST /api/v1/insights/ledger/imports/preview` | Query `account`, `name`, optional `period_from` & `period_to` (`period_to <= today.local`, span `<= 366` days); body raw UTF-8 CSV (`text/csv`, ≤ 1 MiB) | `200 OK`; parses `dbs-v1` CSV with strict RFC 4180 quoting, computes `sha256`, deterministic closest-match manual pairings, and `preview` digest; `422 unknown_layout` on unrecognised headers; writes nothing. A bank row that was already merged with a manual row is not offered to another one. |
| 15 | `POST /api/v1/insights/ledger/imports` | Query `account`, `name`, optional `period_from` & `period_to`, required `sha256`, `preview`; body raw UTF-8 CSV (`text/csv`, ≤ 1 MiB) | `201 Created`; applies the exact previewed duplicate plan, bumping `version` on any existing manual row whose pairing changes; `409 already_imported` or `409 preview_changed`. Whether a large file fits into the 4 s depends on its number of rows and on the load: a full 1 MiB at the bank's usual line length (about 12,500 rows) took 1.7 to 2.5 s on a busy machine. With short lines, 28,169 rows took 2 to 3.3 s but also failed under load, and 65,532 rows, the most that fit into a file, only pass on an idle machine. A `503` stores nothing: repeat the import of the same file when the machine is less busy. If it still does not fit, split it. **Split it only between two days**: equal purchases of one day are numbered within a file, so the second part of a day cut in two would count as already imported and be lost. Give each part its own period, which must not reach into the days of another part, and compare the previews: the `new` rows of the parts must add up to the `new` rows of the preview of the whole file. A single day too large for one file cannot be split; repeat the whole file. |
| 17 | `POST /api/v1/insights/wealth/balances` | JSON `{ holding_id, day, amount }` | `200 OK`; updates manual balance and snapshots, returns `{ "holding": Holding }`. `404 not_found` when the holding is unknown, not a balance holding, closed, or not yet open; `422 invalid` for a bad `amount` or `day` on an eligible holding. |
| 18 | `POST /api/v1/insights/wealth/prices` | JSON `{ holding_id, day, price }` | `200 OK`; returns `{ "holding": Holding }`. `404 not_found` when the holding is unknown, not a market holding, closed, not yet open, or without a positive position today or on `day`; `422 invalid` for a bad `price` or `day` on an eligible holding. |

### Private Module Routes

| # | Method & Path | Response & Behaviour |
|---|---|---|
| M1 | `GET /api/v1/modules` | Returns `{ "modules": [ { "id": "insights", "script": "/api/v1/modules/a/<ticket>/module.js", "style": "/api/v1/modules/a/<ticket>/module.css" } ] }` when `module.js` and `module.css` can both be read in the private web directory. If one of them is missing or unreadable, or there is no web root, the owner gets `503 {"error":"insights data temporarily unavailable","code":"unavailable"}`, and the gateway logs the warning `the private web module cannot be served`, without a file name (Contract A19). The files are checked at every request, so no restart is needed once they are back. Issues a fresh 256-bit (32-byte, 64-hex) random ticket (`120 s` TTL, `16`-entry **FIFO / oldest-dropped** cap per gateway instance). |
| M2 | `GET /api/v1/modules/a/{ticket}/{file}` | Serves only `module.js` (`text/javascript; charset=utf-8`) or `module.css` (`text/css; charset=utf-8`) from the private web directory with `Cache-Control: no-store` and `X-Content-Type-Options: nosniff`. Any other filename is refused with the fallback `404` before the ticket is looked up, and does not affect the ticket. An expired or evicted ticket gets the same fallback, and a failed live owner check also discards the ticket permanently. |

### Error Envelope

Structured errors from admitted Insights routes return `{ "error": "...", "code": "...", ... }` with `Cache-Control: no-store` and codes: `bad_request` (`400`, with optional `"field"`), `not_found` (`404`), `conflict` (`409`), `rule_exists` (`409`, with `category`, `flow`), `preview_changed` (`409`), `already_imported` (`409`, with `imported_at`), `too_large` (`413`), `unsupported_media_type` (`415`), `invalid` (`422`, with optional `"field"`), `invalid_transition` (`422`), `unknown_layout` (`422`, with `columns_found`, `columns_required`), and `unavailable` (`503`, also used when the 4-second whole-request deadline expires).

### Response Conventions for Web Integration

These conventions are fixed in the backend implementation and golden fixtures and the Insights web module relies on them:

1. **`Holding.price_source` on balance (`kind: "manual"`) holdings**: `"manual"` when at least one balance entry exists (`snap.input_day` is set), `null` when `state == "no_balance"`. `price_configured` is always `null` for balance holdings.
2. **`WealthSeries.manual_updates[].holdings`**: Holding **display names** (`wealth.holding.name`, e.g. `"SGD cash"`, `"Home equity"`), ordered by account/holding display order and deduplicated per day.
3. **`Tx.counted` on `income` rows**: `true` for non-superseded, non-duplicate `spend`, `refund`, and `income` rows; `false` only for pending duplicates, `transfer`, and `work` rows (matching Contract §2.3). Income is never added to spending totals (`spent` sums `spend`/`refund` only).
4. **Duplicate `"same"` note joining**: Bank note first, then `" · "` (space, U+00B7, space), then manual note **only when both trimmed notes are non-empty**; if either side is empty, the non-empty side is kept without `" · "`; rejected with `422 invalid` if the merged result exceeds 500 characters.
5. **`TodayResponse.pace.work`**: `null` **only** when nothing was measured in either the current or previous month. When spend was measured but a provider has a gap (e.g. `unset-openrouter` or `awaiting-fixed`), `pace.work` returns the `Pace` object with `coverage`, `null` entries from the first unavailable day onward, and `delta: null`.
6. **`ActivityResponse.latest_runs` when empty**: `null` when `state == "not_configured"` (every block except `repos` is `null`); `[]` (empty array) when `state == "ok"` and no non-skipped CI runs exist in the range (including `awaiting-github`, `first-failure`, and ranges with no runs).
7. **`GET /today` attention pointer for newly added repositories (`new-repo`)**, an approved addition to the contract: Source status rules remain unchanged (`github` stays `status: "current"`, `flags: ["open"]`), and `GET /today` emits `Attention::Source` (`key: "source:github"`, `level: "warn"`, `source: "github"`, `name: "GitHub"`, `reason: "incomplete"`, `from`/`to` spanning the incomplete days in the 7-day Shipped window, `view: "activity"`) whenever GitHub is `current` yet every Shipped figure (`yesterday`, `last7`) is unknown because a newly connected repository has no collected data yet.

### Additions to the Contract

- **Attention item for a newly connected source**: Contract §2.3 does not list the `source:github` item described in convention 7 above. It is an approved addition, is part of the recorded `new-repo` response, and is written there. `GET /sources` does not raise an issue for it, because the source's status is `current`; in this one case Today lists one item more than the `to_check` count.
- **`jit = off` for `insights_web`**: Contract §3.2 lists only `statement_timeout = '5s'` for this role. Migration `0007` also turns just-in-time compilation off for it.
- **Merged bank rows are not offered again**: Once a manual entry was merged into a bank row (`same`), that bank row is not proposed as the duplicate of another entry. Contract §2.3 skips only superseded rows and pairs resolved as `both`; a merged bank row is neither. A second equal purchase entered by hand is therefore a purchase of its own.
- **Prepared evidence**: the tables `ledger.month_review`, `merchant`, `merchant_run`, `regular_merchant`, `month_coverage`, `merchant_queue` and `month_queue`, their triggers and their grants to `insights_web`, and the column `ledger.state.prepared_to` with its trigger, are not in Contract §3.2 and §3.3.
- **First recorded**: the column `wealth.valuation.known_since`, the table `activity.rate_day` (`insights_web` may read it) and the triggers that keep them are not in Contract §3.3. They only say since when a day has a value; no earlier value is kept.
- **Supported dates**: the first supported year (1900) and the checks of the tables that refuse days outside 1900-01-01 to 9999-12-31 (section 1) were added in the implementation; Contract §13 R6 records them.
- **No `TRUNCATE` of the ledger**: `ledger.transaction`, `ledger.import_batch` and `ledger.subscription_decision` refuse it with `22023`, because it runs no row trigger and would leave the prepared evidence wrong. Delete the rows instead.
- **Unavailable database**: Contract §2.1 says both that its gate answers everything else with `404` and that an unreachable database gives `503`. As ruled later, it is `503 unavailable` once the parts of the owner's check that need no database have passed (section 3).
- **Incomplete module**: when `module.js` or `module.css` is missing or cannot be read, the owner gets `503 unavailable` and the pages show a neutral message with Retry. Every other login, and everyone while Insights is off, gets the ordinary `404`, and the pages show nothing.
- **Existing pairs stand**: Contract §2.3 lets the closest date win. This decides among rows that are free; a pair that already exists is not reopened by an added row, because an earlier report would change.

### Known Limits

- **Dates**: only days from 1900-01-01 to 9999-12-31 (section 1). The tables check the columns named there; what writes the other date columns directly must keep to the limit.
- **Large rules**: a categorisation rule that matches about 45,000 rows or more exceeds the 4 s of a request. It answers `503` on every retry and stores nothing. Up to 20,000 rows fit on a busy machine.
- **Files of very many short lines**: an import of a file near 1 MiB with short lines (about 28,000 to 65,000 rows) can be refused with `503` while the machine is busy. Nothing is stored: repeat it, or split the file between two days (endpoint 15).
- **A very large queue**: with several hundred thousand merchants and months queued, for example after loading a ledger with SQL, the page Personal can answer `503` until the queue is shorter. Run `drain_queue` above.
- **An import without a verified period**: the report shows the rows, but the response has no value for the time after the verified days (`summary.later` is `null`), because without a verified day there is no such time.
- **Source status for an earlier moment**: after a correction, the source list computed for an earlier moment shows the later time as the last success of a manual or bank source, because the entry carries only the time of its latest value. No route lets a user ask `/sources` for an earlier moment, so nobody sees this.
- **Names that look like keys**: a workflow name that a provider sends is stored and shown as it is, also when it resembles a key. A secret that is mounted into the collector is never stored: it fails the run ([its guide](insights-collector.md#failure-states-and-operator-actions)).

---

## 6. Deferred / Backlog

- Browser screens for editing budgets, holdings, positions, recurring bills, and categorisation rules (managed via config sync / SQL for now).
- Retention/pruning policy for historical `activity.event` CI workflow runs.
- Stage-3 multi-currency personal ledger and additional bank CSV formats beyond `dbs-v1`.

---

## 7. Where the Code Is

- **`crates/penatia-insights`**: Pure domain types (`penatia_insights::types::*`), exact money/decimal arithmetic (`money`), calendar dates (`dates`), DBS CSV parser (`csv_dbs`), rule & duplicate planner (`rules`), status/coverage rules (`status`), view computers (`activity`, `work`, `personal`, `wealth`), digests (`digest`), and object-safe port traits (`ports::{InsightsStore, OwnerLivePort}`).
- **`crates/penatia-store/src/insights.rs`**: `InsightsDb` (dedicated `insights_web` pool implementing `InsightsStore`) and `Store` (`OwnerLivePort` on `penatia_app`: `insights_owner_rows`, `insights_owner_live`, `insights_owner_hold`).
- **`crates/penatia-app-http/src/insights.rs`**: `parse_canonical_origin`, `InsightsState`, and `insights::router(state)` mounting all 18 `/api/v1/insights/*` routes plus `/api/v1/modules` and `/api/v1/modules/a/{ticket}/{file}` behind one fail-closed gate middleware.
- **`crates/penatia/src/serve.rs`**: Pre-seed `insights_precheck` and post-seed `insights_state`. Only when `insights_state` returns a state is `penatia_app_http::insights::router(state)` merged into `penatia_app_http::router(app)`; the result is served by `penatia_app_http::serve_router`.
- **`web/src/insights/`** and **`web/src/shell/`**: the pages and the loader of the private module; see [insights-ui.md](insights-ui.md).
- **`crates/penatia-insights-collector`**: the separate process that fills `activity` and the fetched prices; see [insights-collector.md](insights-collector.md).

### What a Writer to the Tables Must Expect

- A `market` holding that has positions cannot be changed to `manual`: `wealth.holding_kind_guard` raises `22023`. `sync-config` must expect this code and report it, since `insights_config` may not delete positions. The manual price and balance functions raise `P0002` (`not_found: …`) for a holding that is unknown, closed, not open yet or of the wrong kind, and for a `market` holding without a live position. They raise `22023` only for a bad value or day.
- Days outside 1900-01-01 to 9999-12-31 are refused by the tables too, with `23514` (check violation): `wealth.holding.opened_on` and `closed_on`, `activity.bill.starts_on` and `ends_on`, `activity.source.covered_through`, `ledger.transaction.booked_on` and the period of `ledger.import_batch`. The other dates in the configuration must keep to the same limits.
