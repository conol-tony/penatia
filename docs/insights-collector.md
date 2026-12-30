# Penatia Insights Collector

`penatia-insights-collector` is a separate process that fetches configured work, activity, FX, and market price data from external providers and writes it into the Penatia PostgreSQL database (`activity.*` and fetched prices via `wealth.put_price`). It never runs inside the web-facing gateway, never runs migrations, never connects as the database owner, and has no access to the `ledger` schema or to `wealth.valuation` / `wealth.snapshot` reads.

---

## Installation

Follow these steps in order, in the root directory of the repository. They install PostgreSQL, the gateway and the collector with Docker Compose. You need Docker with the Compose plugin, `openssl` and `sudo`.

**What must be there first.** The collector creates no table and no database login. Both come from the gateway:

- The gateway applies every migration that is still pending, also `migrations/0007_insights.sql` with the Insights tables, when it starts. There is no separate command for it (`penatia migrations` only lists the files).
- The gateway opens the database logins of the collector only when Insights is enabled in its own configuration and the passwords are set.

So **the gateway must have been started once with Insights enabled** before any collector command that uses the database works. Your version must contain the gateway part of Insights (`ls migrations/0007_insights.sql` must find the file). The gateway part is described in [insights.md](insights.md).

**1. Fill in `.env`.** If there is no `.env` yet, run `cp .env.example .env` and first fill in the values of the base service as the [README](../README.md#run-with-docker) says. Then set these four:

```sh
PENATIA_INSIGHTS_WEB_DB_PASSWORD=...
PENATIA_INSIGHTS_COLLECTOR_DB_PASSWORD=...
PENATIA_INSIGHTS_CONFIG_DB_PASSWORD=...
PENATIA_INSIGHTS_DIR=/srv/penatia-insights
```

Generate each password on its own with `openssl rand -hex 24`. Use only letters and digits: the passwords become part of a database address. `PENATIA_INSIGHTS_DIR` is an absolute path **outside** the repository; step 4 creates it.

**Do not start the collector before step 7**, also when you change `.env` in between: use no command with `--profile insights` until `insights.toml` exists (step 4). Docker creates a missing file of a container as an empty *directory*, and step 4 would then put the file inside it. How to change `.env` once everything runs is described after step 7.

**2. Enable Insights in the gateway.** Add to `deploy/penatia.toml` (or remove the `#` when the lines are there already):

```toml
[insights]
enabled = true
owner = "owner"
origin = "http://127.0.0.1:18080"
```

`owner` is the `name` of a `[[principal]]` in the same file with `kind = "user"` and `grant = "admin"`. `origin` is exactly the address that you open in the browser; change the port if you changed `PENATIA_HTTP_PORT`.

**3. Build and start the gateway.** This also builds the image `penatia:dev`, which contains the collector:

```sh
docker compose up -d --build
```

Check that the tables and logins exist. The first command must list nine sources, all with `configured` = `f`; the second must show `t` for all three roles:

```sh
docker compose exec postgres psql -U penatia -d penatia -c "SELECT id, configured FROM activity.source ORDER BY sort"
docker compose exec postgres psql -U penatia -d penatia -c "SELECT rolname, rolcanlogin FROM pg_roles WHERE rolname IN ('insights_web', 'insights_config', 'insights_collector')"
```

If a role shows `f`, its password in `.env` was empty or Insights was not enabled: correct step 1 or 2 and run `docker compose up -d --force-recreate penatia`. If you ran `set -a; . ./.env; set +a` in this terminal before the correction, run it again first (see *Changing `.env` later*). If the table does not exist, look at `docker compose logs penatia`.

**4. Write `insights.toml` and the secret files.** Run these commands in the root directory of the repository too: they read `./.env` and `deploy/`. The collector does not run as you or as root, but as the user `penatia` of the image. That user must be able to read `insights.toml` and every secret file. These commands ask the image for its numbers and set owner and permissions:

```sh
set -a; . ./.env; set +a
uid=$(docker run --rm --entrypoint id penatia:dev -u)
gid=$(docker run --rm --entrypoint id penatia:dev -g)
sudo install -d -m 0755 "$PENATIA_INSIGHTS_DIR"
sudo install -d -m 0700 -o "$uid" -g "$gid" "$PENATIA_INSIGHTS_DIR/secrets"
sudo rmdir "$PENATIA_INSIGHTS_DIR/insights.toml" 2>/dev/null   # an empty directory that Docker made, if any
sudo install -m 0640 -o "$(id -u)" -g "$gid" deploy/insights.example.toml "$PENATIA_INSIGHTS_DIR/insights.toml"
sudo test -f "$PENATIA_INSIGHTS_DIR/insights.toml" && echo "insights.toml is in place"
```

The last command must print `insights.toml is in place`. If it does not, `insights.toml` is a directory that is not empty: look at what is in it, remove it, and run the block again.

If the collector was already started while the file was missing, its container keeps the wrong kind of mount: it does not start, and Docker says `not a directory`. Remove that container once; step 7 makes a new one:

```sh
docker compose --profile insights rm -sf insights-collector
```

Edit `$PENATIA_INSIGHTS_DIR/insights.toml`:

- Set `enabled = true` for the sources you want.
- **Delete every example entry that is not yours** (`[[github.owner]]`, `pinned_repos`, `[[budget]]`, `[[bill]]`, `[[account]]`, `[[holding]]`, `[[position]]`). `sync-config` stores what it finds.

Then create one file per secret. The name is the last part of `token_file` or `credentials_file`: `/run/secrets/insights/openai` in the file is `secrets/openai` here. Run the command, paste the token, press Enter and then Ctrl-D; in this way the token does not get into the history of the shell. The block works in any terminal, also when you add or replace a secret later, but only from the root directory of the repository, because it reads `./.env`:

```sh
set -a; . ./.env; set +a
uid=$(docker run --rm --entrypoint id penatia:dev -u)
gid=$(docker run --rm --entrypoint id penatia:dev -g)
sudo install -m 0400 -o "$uid" -g "$gid" /dev/stdin "$PENATIA_INSIGHTS_DIR/secrets/openai"
```

*Token scopes per provider* below says which token each source needs. `fx`, `fixed` and `yahoo` need none, `coingecko` works without one.

**5. Check the file.** This needs neither the database nor the secrets:

```sh
docker compose --profile insights run --rm insights-collector check-config
```

**6. Store the configuration in the database:**

```sh
set -a; . ./.env; set +a
docker compose --profile insights run --rm \
  -e PENATIA_INSIGHTS_CONFIG_DATABASE_URL="postgres://insights_config:${PENATIA_INSIGHTS_CONFIG_DB_PASSWORD}@postgres:5432/penatia" \
  insights-collector sync-config
```

The first line is necessary: Compose reads `.env` by itself, but the shell that fills in the password does not. The command must print `Configuration synced.` When it prints a `WARNING` instead, the sources in the list are **switched off**: correct what it says and run the command again.

**7. Start the collector and check it:**

```sh
docker compose --profile insights up -d
docker compose logs insights-collector
docker compose exec postgres psql -U penatia -d penatia -c "SELECT id, configured, last_success_at, last_incomplete_at, last_failure_at, last_error FROM activity.source ORDER BY sort"
```

Every source that you enabled must have `configured` = `t`. A source gets its first times when its first request range is finished, usually within a few minutes; the whole history can take longer. **Exception:** `yahoo` and `coingecko` request nothing and keep empty times as long as no `[[holding]]` uses them as `price_source` (see *Price sources without a holding* below).

**Changing `.env` later.** The line `set -a; . ./.env; set +a` in the steps above copies all values into your terminal, and Compose prefers the values of the terminal to those in the file. A terminal in which you ran that line before therefore keeps using the old values. Run the line again in every such terminal, or open a new one, **before** the next `docker compose` command. Then run `docker compose --profile insights up -d`, so that the containers get the new values. The gateway sets the passwords of the three Insights logins and of its own two logins at every start, so new values for these take effect.

`PENATIA_DB_OWNER_PASSWORD` is different: PostgreSQL reads it only when it creates an empty volume. For a database that exists, a new value in `.env` changes nothing in PostgreSQL, and the gateway can no longer log in. Change it in the database first, then in `.env`, then run the command above:

```sh
docker compose exec postgres psql -U penatia -d penatia -c '\password penatia'
```

**After every later change** of `insights.toml` or of a secret file run step 6 again; the commands of step 4 for a new secret come first, from the root directory of the repository. Some editors do not change a file but replace it by a new one. A running container then still sees the old file, and the status keeps saying that the configuration differs. Restart the collector in that case; it is safe at any time:

```sh
docker compose --profile insights restart insights-collector
```

---

## Configuration reference (`insights.toml`)

See *Installation* for how to create the file. Start from [deploy/insights.example.toml](../deploy/insights.example.toml) and store your real `insights.toml` and `secrets/` directory **outside the repository and Docker build context** (referenced by `PENATIA_INSIGHTS_DIR` in `.env`).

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

The program exists only inside the image `penatia:dev`. Run a command through Compose, which mounts `insights.toml` and the secrets and sets `--config` and the database address of the collector:

```sh
docker compose --profile insights run --rm insights-collector check-config
docker compose --profile insights run --rm insights-collector once --source github
docker compose --profile insights run --rm insights-collector backfill --source github --from 2026-12-01
```

`sync-config` needs another database login; its full command is in *Synchronising configuration*.

---

## Token scopes per provider

Store each token as a single line in its own file in `$PENATIA_INSIGHTS_DIR/secrets/`, which the container sees as `/run/secrets/insights/`.

**Owner and permissions.** The collector runs as the user `penatia` of the image (user id 999 in the present image; `docker run --rm --entrypoint id penatia:dev -u` prints it). This user must own the file, with mode `0400`, and must be able to enter the directory `secrets` (mode `0700`, same owner). A file with mode `0400` that belongs to **your** user cannot be read in the container: `sync-config` then warns and switches the source off. Correct existing files with:

```sh
set -a; . ./.env; set +a
uid=$(docker run --rm --entrypoint id penatia:dev -u)
sudo chown -R "$uid" "$PENATIA_INSIGHTS_DIR/secrets"
sudo chmod 0700 "$PENATIA_INSIGHTS_DIR/secrets"
sudo find "$PENATIA_INSIGHTS_DIR/secrets" -type f -exec chmod 0400 {} +
```

and run `sync-config` again. `SELECT id, configured FROM activity.source` shows which sources are switched on.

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
3. **New repositories (GitHub).** Days collected before a repository was added are fetched for that repository, at most 7 days per run. Accepted gaps are left out. Each day asks only for the repositories it lacks; days that were complete keep their rows until the new answer is whole. A day is closed only when every repository is complete for it: the answer for a new repository does not close a day that another one still lacks. `last_error` names the first open day and its repositories (a day that lacks only an added repository comes after every open day); it has at most 300 characters, so when not all names fit it gives the number of the others (`and 2 more`), and it keeps them until the day is whole. A failed run keeps them too, also when the provider refuses the live window. **The number can be too high for a while after a restart:** the status is then all that is known, so when a repository that was only counted is removed from the configuration, it stays in the number until the day is requested again, which happens once a day. Without a restart the number is exact. After a restart, the repositories of further open days are not known either; such a day is shown without repositories until it is requested again. None of this changes the stored data or closes a day.

Every request range is one transaction that holds its data, its coverage, the cursor and the outcome of the run so far. A range that fails stores nothing and does not move the cursor; the next run finds the days again. While an older day is open the outcome is *incomplete*, also when the run is interrupted at that moment. `last_success_at` and `data_as_of` move only in the transaction that closes the last open day. The time of an outcome is always later than those of earlier runs with another outcome: when two runs have the same time or the clock was set back, it is stored one microsecond behind the latest of them, so the status shows the latest run. **As long as an old gap is open, `data_as_of` therefore stays at the last complete run although newer days are collected**; `covered_through` and `activity.coverage` show how far the current data reaches. `last_error` names the first open day or the date range that failed.

**Accepting a gap.** A provider may never answer for some days, for example days before the organisation existed. Such a gap keeps the source incomplete and is requested once a day until it is older than the source's history. To accept it, add

```toml
[[accepted_gap]]
source = "openai"
from = "2026-01-01"
to = "2026-01-31"
```

and run `sync-config`. An entry names one source and an inclusive range of days that are over: when `to` is not before the current day of the source, the configuration is refused (a running collector then collects nothing until the entry is corrected, see *Failure states*).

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

Starting `docker compose --profile insights up -d` alone leaves fresh seeded sources disabled (`configured = false`) until `sync-config` runs. The tables and the login `insights_config` must exist, see steps 1 to 3 of *Installation*; otherwise the command waits for up to 10 minutes, says why in its log, and gives up. PostgreSQL is not published to host port `5432` in the default Compose stack, so run `sync-config` as a one-off container on the internal Compose network using the mounted `/etc/penatia/insights.toml` and the separate `insights_config` role. The first line loads the password from `.env` into the shell:

```sh
set -a; . ./.env; set +a
docker compose --profile insights run --rm \
  -e PENATIA_INSIGHTS_CONFIG_DATABASE_URL="postgres://insights_config:${PENATIA_INSIGHTS_CONFIG_DB_PASSWORD}@postgres:5432/penatia" \
  insights-collector sync-config
```

Re-run `sync-config` after **every** edit to `insights.toml` (and before restarting the collector if repositories, bills, budgets, or holdings changed). The running `run` daemon reloads and validates `insights.toml` on every source run and refuses stale repository plans and accepted gaps until `sync-config` has run.

- Sources that are disabled are marked `configured = false`. So are enabled sources whose secret file is missing, cannot be read, is empty or has the wrong form; the command then prints `WARNING` and one line per source with the file and the reason, for example `openai: secret file is not readable: /run/secrets/insights/openai (permission denied)`. The rest of the file is stored all the same and the exit code is 0, so read the output. No request is sent and no content of a secret is printed.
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
| `upstream`, `insights.toml is not valid: ...` | The file is missing, has a syntax error or an unknown field, or holds an accepted gap that is not over, while the collector runs | Every source stops at its next slot, without a request, and shows this text. It is then due again at once: the collector reads the file again every minute | Correct the file and run `sync-config`. The sources that were stopped run within a minute; no restart is needed. A collector that is **started** with an invalid file ends with the error in its log and leaves the status as it was; Compose tries three more times. Correct the file, then run `docker compose --profile insights up -d`. |

A title of a pull request or workflow run that looks like a credential but is not one of the mounted secrets is left out (the event is stored without a title, with a warning in the log). The **name** of a workflow is stored as GitHub returns it, also when it looks like a credential. A mounted secret anywhere in an answer, also in such a name, fails the run.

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
2. Set `enabled = false` under `[insights]` in `deploy/penatia.toml` and run `docker compose restart penatia`. Otherwise the next start of the gateway opens the logins again.
3. As the owner of the database, close all three logins:
   ```sh
   docker compose exec postgres psql -U penatia -d penatia -c "ALTER ROLE insights_collector NOLOGIN PASSWORD NULL" -c "ALTER ROLE insights_config NOLOGIN PASSWORD NULL" -c "ALTER ROLE insights_web NOLOGIN PASSWORD NULL"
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
