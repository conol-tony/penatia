# Locations API — Placement History and Location-Scoped Queries

This document specifies the Locations backend additions introduced by migration `0008_placement_history.sql` (penatia#21): three new `GET` endpoints (C1–C3), one new `POST /api/v1/locations` operation (C4), and extended filtering and pagination on `GET /api/v1/locations/audit` (C5).

---

## Compatibility Statement

All pre-existing Locations and device endpoints preserve their request and response shapes byte for byte:

- `GET /api/v1/locations`, `GET /api/v1/devices`, `GET /api/v1/devices/{id}`, and `GET /api/v1/devices/{id}/telemetry` have no fields added, removed, or renamed.
- `POST /api/v1/locations` keeps all seven legacy operations (`create_site`, `rename_site`, `delete_site`, `create_room`, `rename_room`, `delete_room`, `place`), their strict key checks, status codes, and response shapes unchanged.
- `GET /api/v1/locations/audit` with no query string or with `?limit=N` alone returns `{ "events": [...] }` with no `next_before` key.
- Error bodies retain `{ "error": "<message>", "code": "<code>" }` with `Cache-Control: no-store`.

---

## Place Addressing

Every location-scoped query parameter `place` uses numeric database IDs (never display names):

| `place` value | Meaning |
|---|---|
| `<site_id>` | The site, including all of its rooms and site-only devices. |
| `<site_id>/<room_id>` | One room inside that site (`404 not_found` if the room does not belong to that site). |
| `<site_id>/direct` | Devices assigned to the site with no room. |
| `unassigned` | Devices with no site. |

Timestamps in query parameters accept RFC 3339 strings or Unix milliseconds. Timestamps in JSON responses are Unix milliseconds.

---

## Authorisation

All new endpoints require a valid bearer token (`401 unauthorized` otherwise). Access checks run **before** the database read and are **repeated after** the read before the response is released (so a grant revoked or expired while a read is in flight returns `403 forbidden`).

| Endpoint | Who | Rule |
|---|---|---|
| C1 (`GET /api/v1/locations/placements`), C2 (`GET /api/v1/locations/telemetry`) | User with global location access | `location_access` must resolve to `Admin` (unexpired `all`/`admin` grant) or `Reader` (unexpired `all` grant with `view`, `operate`, or `manage`). Agents, users with only per-device grants, and expired grants receive `403 forbidden`. Results are intersected with `Core::visible_devices` and readable capabilities. |
| C1, C2 as `Reader` | | May address only places present in that reader's own `GET /api/v1/locations` projection (`404 not_found` otherwise). Revision numbers (`from_revision`, `to_revision`) and `place.ever_occupied` are omitted. Spans at places outside the projection are redacted to `kind: "unknown"` (C1), `unknown[]` bounds (C2 bucket mode), and `inside: null, reason: "unknown"` (C2 point mode) with no site/room IDs — never reported as `unassigned`. Capabilities the caller may not read are omitted completely. |
| C1, C2 as `Admin` | | Also sees retired devices (`lifecycle = 'removed'`) from durable records only: past spans and stored samples flagged `retired: true`, never live values, never valid move targets. |
| C3 (`GET /api/v1/devices/{id}/measurements`) | Caller with device visibility | Same visibility and capability read rules as `GET /api/v1/devices/{id}/telemetry` (`404 not_found` if the device is not visible). Only readable capabilities are listed. |
| C4 (`POST /api/v1/locations`, `op: "place_many"`) | Global user `Admin` | Non-admins receive `403 forbidden` and a denial row (`op = 'change_locations'`, `reason = 'forbidden'`) is appended to `app.location_audit`. Every target device must be visible, registered (not `registration_pending`), and not removed. |
| C5 (`GET /api/v1/locations/audit`) | Global user `Admin` | Unchanged; non-admins receive `403 forbidden` and a denial row (`op = 'read_audit'`). |

---

## History Boundaries: `known_since`, `since_at_least`, and `unknown`

Migration `0008_placement_history.sql` creates `app.device_placements`, `app.placement_history_start`, `app.device_removals`, and `app.placement_unknown`, and backfills them once from `app.location_audit` and observed current state:

- **`known_since`** (`app.placement_history_start.known_since`): the timestamp from which placement history is known. When `0008` is applied through the gateway migrator (`public.penatia_migrations` exists with a `0005_locations.sql` row), `known_since` is captured as the migration owner from `0005_locations.sql`'s `applied_at` (`known_since_source = 'migration_record'`). When applied directly via `psql` without `public.penatia_migrations`, it falls back to `cutover_at` (`known_since_source = 'cutover'`). Any time before `known_since` (starting from the device's `created_at`) is reported as **`unknown`**, never as `unassigned`.
- **`since_at_least`** (`provenance = 'observed_at_cutover'`): when `0008` finds a device placed without a consistent audit trail explaining it, it does not invent an arrival time. Instead it records a persisted gap in `app.placement_unknown` up to `max(cutover_at, created_at)`, and opens one interval at that instant with `from_revision = NULL` and `provenance = 'observed_at_cutover'`. C1 marks this span with `since_at_least: true` and `from_revision: null` (for admins), indicating that `from` is a lower bound rather than an arrival instant.
- **Reconciliation gaps (`app.placement_unknown`)**: during backfill, audit replay runs per device in ascending `seq` order and stops before out-of-bounds, conflicting, or decreasing-timestamp events (discarding any conflicting suffix including visits ending at or after a decreasing timestamp). Any gap between the last retained closing boundary (or `max(known_since, created_at)`) and `max(cutover_at, created_at)` is stored in `app.placement_unknown`.
- **Legacy and late removals (`app.device_removals`)**: live retirements write `removed_at` with `provenance = 'recorded'` for every retired device (placed or unassigned). To cover devices first inserted into `app.devices` already `removed` after `0008` (for example a late declaration arriving after pairing retirement), `0008_placement_history.sql` installs `app.record_late_device_removal()` and the `AFTER INSERT` trigger `trg_devices_record_late_removal` (`WHEN (NEW.lifecycle = 'removed')`), which records `GREATEST(date_trunc('milliseconds', clock_timestamp()), date_trunc('milliseconds', NEW.created_at))` with `provenance = 'recorded'` (`ON CONFLICT DO NOTHING`, and guarded by `pg_trigger` lookup on reapplication). Devices already `removed` before `0008` get `provenance = 'audit'` when a `reason = 'retired'` audit event exists, or `removed_at = NULL, provenance = 'legacy'` when retired while unassigned before `0008`. For a `legacy` removal, the tail from the last known boundary (or `max(known_since, created_at)`) to `max(cutover_at, created_at)` is `unknown` and the timeline ends at `cutover_at`; it is never reported as `unassigned`.
- **Precedence**: `unknown` always takes precedence over inferred `unassigned` in C1 and both C2 modes. No telemetry sample is ever attributed from `unknown` time.

Every live placement write (`place`, `place_many`, and retirement) samples one effective millisecond instant after holding its row locks (`location_revision`, then `devices` in ascending ID): the maximum of the placement clock and every changed device's latest boundary plus 1 ms. That single instant is written to every audit row's `at` and every interval boundary in the change, guaranteeing strictly ordered non-overlapping intervals with no zero-length spans.

---

## Endpoints

### C1 — `GET /api/v1/locations/placements`

Query parameters:

- Exactly one of `device_id=<id>` or `place=<place>` (both or neither → `400 bad_request`).
- Optional `from`, `to` (RFC 3339 or Unix ms; default: `known_since` to `now`; resolved `from >= to` — including one-sided bounds such as a future `from` or `to <= known_since` — returns `400 bad_request`).

Response `200 OK`:

```json
{
  "known_since": 1798254000000,
  "from": 1798254000000,
  "to": 1798420320000,
  "spans": [
    {
      "device_id": 4,
      "retired": false,
      "kind": "unassigned",
      "site_id": null,
      "room_id": null,
      "from": 1798254000000,
      "to": 1798255980000,
      "since_at_least": false
    },
    {
      "device_id": 4,
      "retired": false,
      "kind": "placed",
      "site_id": 1,
      "room_id": 1,
      "from": 1798255980000,
      "to": 1798279200000,
      "since_at_least": false,
      "from_revision": 8,
      "to_revision": 11
    },
    {
      "device_id": 4,
      "retired": false,
      "kind": "placed",
      "site_id": 1,
      "room_id": 2,
      "from": 1798279200000,
      "to": null,
      "since_at_least": false,
      "from_revision": 11,
      "to_revision": null
    }
  ],
  "place": null,
  "truncated": false
}
```

Notes:

- `device_id=` returns the device's complete gap-free timeline clipped to `[max(from, created_at), min(to, removed_at))`.
- `place=<site>` coalesces consecutive visits of the same device across rooms of that site into one span (carrying the latest part's `room_id`).
- `place` is `{ "ever_occupied": bool }` for `place=` queries by an `Admin`, and `null` otherwise.
- `from_revision` and `to_revision` appear only on `kind: "placed"` spans for an `Admin`, and are omitted for `Reader` and for `unassigned`/`unknown` spans.
- When more than 1,000 spans match, the newest 1,000 are returned (ordered by `device_id`, then `from`) with `truncated: true`.

---

### C2 — `GET /api/v1/locations/telemetry`

Common query parameters:

- `place` (required)
- `capabilities` (comma-separated capability IDs, 0–12)
- `ratios` (comma-separated `<numerator>:<denominator>` capability ID pairs, 0–4)
- At least one of `capabilities` or `ratios` is required.
- `after_device` (optional positive device ID cursor).

**Pagination:** Both bucket and point modes return at most **64 devices per page**, ordered by ascending `device_id`. When more matching devices exist, `next_after_device` contains the last returned `device_id` on the current page (otherwise `null`). To fetch the next page, repeat the identical request with `&after_device=<next_after_device>` until `next_after_device` is `null`.

Bucket keys (`from`, `to`, `buckets`) and point keys (`at`, `max_age_ms`) are mutually exclusive; mixing them returns `400 bad_request`.

Only stored samples with `fidelity = 'reported'` are admitted, and only while the device was in the place (`from_at <= ts < to_at`). Ratios are computed per same-device, same-endpoint, same-timestamp pair with identical `unit` strings and denominator `> 0`, **before** bucketing or latest-reading selection.

#### Bucket Mode

Query: `place`, `capabilities`/`ratios`, optional `from`, `to`, `buckets`, optional `after_device`.

Window defaults and limits match `/api/v1/devices/{id}/telemetry`:

- `to` defaults to `now`; `from` defaults to `to - 1 hour`.
- `from` must be before `to`; spans longer than **31 days** are rejected with `400 bad_request` (`"the range is longer than 31 days"`).
- `buckets` defaults to `120`, is capped at `500`, and is clamped so no bucket is shorter than `1 second`.

Example request (1-hour window in 1 bucket):

```text
GET /api/v1/locations/telemetry?place=1/2&capabilities=x.host.cpu-percent&ratios=x.host.disk-used:x.host.disk-total&from=1798358400000&to=1798362000000&buckets=1
```

Example response `200 OK`:

```json
{
  "mode": "buckets",
  "format": "compact-v1",
  "place": "1/2",
  "from": 1798358400000,
  "to": 1798362000000,
  "bucket_ms": 3600000.0,
  "devices": [
    {
      "device": 5,
      "current": true,
      "retired": false,
      "visits": [{ "from": 1798358400000, "to": null }],
      "unknown": [],
      "series": [
        {
          "kind": "capability",
          "endpoint": 1,
          "capability": "x.host.cpu-percent",
          "unit": "%",
          "samples": 12,
          "last_at": 1798361820000,
          "points": [[0, 8.25, 3.0, 34.1, 12]],
          "peak_at": [1798359120000]
        },
        {
          "kind": "ratio",
          "endpoint": 1,
          "capability": "x.host.disk-used:x.host.disk-total",
          "unit": null,
          "samples": 12,
          "last_at": 1798361820000,
          "points": [[0, 0.67, 0.67, 0.67, 12]],
          "peak_at": [1798361820000]
        }
      ]
    }
  ],
  "next_after_device": null
}
```

- `points` rows are `[index, avg, min, max, n]` for non-empty buckets only, ascending by `index`.
- `peak_at` is parallel to `points` and carries the timestamp of the reading that produced `max` (on a tie, the latest timestamp).
- A capability or ratio a device lacks, that the caller may not read, or that has no admitted samples in the window has no `series` entry.
- Every value is computed from all admitted samples. Nothing is sampled or estimated, and a ratio is formed per pair of samples before it is averaged.

Cost: a bucket request reads one index entry per admitted sample (two per ratio pair) and nothing of other devices, so its time grows with *visits × series × window ÷ reporting interval*. The index `telemetry.telemetry_series_value` holds the values, so table rows are visited only in pages that autovacuum has not processed yet, normally the newest part of today's partition. Right after a bulk load, run `VACUUM telemetry.telemetry`: until then the same request takes about two to three times as long. A request with several times more samples than six hosts at a 6-second interval over seven days with four series (about 3 million index entries) can still exceed the 4-second limit and return `503`. Ask for fewer series or a shorter window.

#### Point Mode

Query: `place`, `capabilities`/`ratios`, `at` (1–32 strictly ascending instants, none in the future), optional `max_age_ms` (`1..=86400000`, default `900000`), optional `after_device`.

Example request:

```text
GET /api/v1/locations/telemetry?place=1/2&capabilities=x.host.cpu-percent&at=1798416720000,1798420320000&max_age_ms=900000
```

Example response `200 OK`:

```json
{
  "mode": "points",
  "place": "1/2",
  "max_age_ms": 900000,
  "moments": [
    {
      "at": 1798416720000,
      "devices": [
        {
          "device": 5,
          "retired": false,
          "inside": true,
          "visit": { "from": 1798256040000, "to": null },
          "readings": [
            {
              "kind": "capability",
              "endpoint": 1,
              "capability": "x.host.cpu-percent",
              "unit": "%",
              "value": 8.0,
              "sample_at": 1798416720000,
              "age_ms": 0,
              "fresh": true,
              "reason": "ok"
            }
          ]
        }
      ]
    },
    {
      "at": 1798420320000,
      "devices": [
        {
          "device": 5,
          "retired": false,
          "inside": true,
          "visit": { "from": 1798256040000, "to": null },
          "readings": [
            {
              "kind": "capability",
              "endpoint": 1,
              "capability": "x.host.cpu-percent",
              "unit": "%",
              "value": 6.0,
              "sample_at": 1798420320000,
              "age_ms": 0,
              "fresh": true,
              "reason": "ok"
            }
          ]
        }
      ]
    }
  ],
  "next_after_device": null
}
```

Each reading for an inside device is the latest reported sample (or valid ratio pair) with `visit.from <= ts <= at`.

**Point-mode representation table:**

| Case | `inside` | Reading entry |
|---|---|---|
| Inside the place, device has the capability, reading exists in `[visit.from, at]` | `true` | One per supported endpoint: `reason: "ok"`, `value`, `sample_at`, `age_ms = at - sample_at`, `fresh = age_ms <= max_age_ms`. |
| Inside the place, device has the capability, no reading in `[visit.from, at]` | `true` | One per supported endpoint: `reason: "missing"`, device's `endpoint` and `unit`, `value: null`, `sample_at: null`, `age_ms: null`, `fresh: false`. |
| Inside the place, device lacks the capability (or either ratio part) | `true` | One placeholder: `reason: "unsupported"`, `endpoint: null`, `unit: null`, `value: null`, `sample_at: null`, `age_ms: null`, `fresh: false`. |
| Proven not in the place at `at` | `false` | One per requested metric: `reason: "outside"`, `kind` and `capability` retained, `endpoint: null`, `unit: null`, `value: null`, `sample_at: null`, `age_ms: null`, `fresh: false`. |
| Unknown membership at `at` (before `known_since`, reconciliation gap, legacy removal tail, or reader-hidden place) | `null` | One per requested metric: `reason: "unknown"`, `kind` and `capability` retained, `endpoint: null`, `unit: null`, `value: null`, `sample_at: null`, `age_ms: null`, `fresh: false`. |
| Caller may not read the capability | any | **Omitted** (no entry at all). |

---

### C3 — `GET /api/v1/devices/{id}/measurements`

Query parameters: optional `from`, `to` (default: `to = now`, `from = to - 24 hours`; `from` must be before `to`; spans longer than **31 days** are rejected with `400 bad_request` `"the range is longer than 31 days"`).

Response `200 OK`:

```json
{
  "device": 5,
  "from": 1798333920000,
  "to": 1798420320000,
  "measurements": [
    {
      "endpoint": 1,
      "capability": "x.host.cpu-percent",
      "label": null,
      "unit": "%",
      "type": "float",
      "fidelity": "reported",
      "reported_at": 1798420320000,
      "first_at": 1798333920000,
      "last_at": 1798420320000,
      "samples": 288
    }
  ]
}
```

Counts all stored `reported` samples of the device regardless of placement. `assumed` capabilities always report `first_at: null`, `last_at: null`, `samples: 0`.

---

### C4 — `POST /api/v1/locations` (`op: "place_many"`)

Request body (1–64 entries, distinct `device_id`s, strict keys):

```json
{
  "op": "place_many",
  "revision": 12,
  "placements": [
    { "device_id": 5, "site_id": 1, "room_id": 1 },
    { "device_id": 3, "site_id": 1, "room_id": null }
  ]
}
```

- Runs in a single transaction: checks `revision` once at the start, locks target devices in ascending `device_id` order, and validates every entry atomically.
- Entries matching current state are skipped; if all are skipped, returns `changed: false` without bumping revision or writing audit rows.
- Each changed device receives its own consecutive revision and its own `op = "place"` audit row in ascending `device_id` order, sharing one effective instant.

Response `200 OK`:

```json
{
  "revision": 14,
  "changed": true,
  "id": 3,
  "moved": [
    { "device_id": 3, "from": { "site_id": null, "room_id": null } },
    { "device_id": 5, "from": { "site_id": 1, "room_id": 2 } }
  ],
  "unchanged": []
}
```

Errors: `400 bad_request` (0 or >64 entries, duplicates, malformed keys), `404 not_found` (unknown/invisible device, site, or room), `409 stale_revision`, `409 registration_pending`, `422 room_not_in_site`, `403 forbidden` (logged as denial).

---

### C5 — `GET /api/v1/locations/audit`

Query parameters:

- `limit`: 1–100, default 50 (unchanged).
- `place`: optional `<site_id>`, `<site_id>/<room_id>`, `<site_id>/direct`, or `unassigned`. Matches only `outcome = 'changed'` events by ID (target or `before`/`after` snapshot); survives renames and isolates same-named rooms across sites. Denials and `read_audit` rows never match a `place` filter.
- `before`: optional positive `seq` (strictly below).
- `after`: optional non-negative `seq` (strictly above; `after=0` requests the first page in extended form).

When any of `place`, `before`, or `after` is supplied, the response includes `"next_before": <seq> | null` (the lowest `seq` in the page when older matching events exist). Filters are applied before `limit`.

---

## For Integration

### `migrations/README.md` row

Add directly after the `0006_agent_updates.sql` row (or `0007_insights.sql` once integrated):

```markdown
| `0008_placement_history.sql` | `app`: placement interval history (`device_placements`), history-start metadata (`placement_history_start`), durable retirement times (`device_removals`) with `trg_devices_record_late_removal` (`app.record_late_device_removal()`), persisted reconciliation gaps (`placement_unknown`), audit backfill, and the bucket aggregate `app.place_series_buckets(…)`. `telemetry`: covering index `telemetry_series_value`, which replaces `telemetry_series` |
```

### `README.md` note

Under the HTTP API / Locations summary:

```markdown
- **Location placement history & scoped telemetry**: `GET /api/v1/locations/placements`, `GET /api/v1/locations/telemetry` (bucket and point modes clipped to placement intervals), `GET /api/v1/devices/{id}/measurements`, atomic bulk moves via `POST /api/v1/locations` (`op: "place_many"`), and place-filtered paginated audit reads (`GET /api/v1/locations/audit?place=…&after=0`). See [`docs/locations-api.md`](docs/locations-api.md).
```
