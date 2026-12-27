# Migrations

One history for the single database `penatia` (DR-0009). Apply in name order,
as the database owner or a superuser:

```sh
createdb penatia
for f in migrations/0*.sql; do
  psql -v ON_ERROR_STOP=1 --single-transaction -d penatia -f "$f"
done
```

| File | What |
|------|------|
| `0001_roles_and_schemas.sql` | roles `penatia_app` / `penatia_telemetry`, schemas `app` / `telemetry`, role-level settings |
| `0002_app.sql` | `app`: plugins, devices, endpoints, capabilities, principals, grants, audit, plugin kv and secrets |
| `0003_telemetry.sql` | `telemetry`: raw table partitioned by day, default partition, partition helpers, rollup shells |
| `0004_pairings.sql` | Enrollment credentials, delivery packets and revocation tombstones |
| `0005_locations.sql` | `app`: sites, rooms, nullable device placement columns, singleton `location_revision`, and append-only `location_audit` |
| `0006_agent_updates.sql` | `app`: immutable signed `agent_releases`, external-storage `agent_release_artifacts`, per-enrollment `agent_update_status`, and append-only `agent_update_audit` |

`penatia serve --config …` applies these at start, as the database owner, and
records each one in `public.penatia_migrations`; it then sets the passwords of
the two roles from its environment and connects as them. Applying the files by
hand with `psql`, as above, also works (CI does both).

### Forward-only upgrades and recovery after `0005_locations.sql`

`0005_locations.sql` is forward-only and preserves all existing devices,
pairings, grants, endpoints, capabilities, command audit, and telemetry
samples; pre-existing devices start unassigned (`site_id = NULL, room_id = NULL`).
Because `app.devices` enforces `CHECK (lifecycle <> 'removed' OR site_id IS NULL)`,
an older pre-`0005` gateway binary trying to retire a placed device will fail
that constraint. Once any device has been assigned a site or room, recover and
roll forward only with a location-aware gateway build rather than downgrading
the binary.
