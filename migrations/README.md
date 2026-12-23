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

`penatia serve --config …` applies these at start, as the database owner, and
records each one in `public.penatia_migrations`; it then sets the passwords of
the two roles from its environment and connects as them. Applying the files by
hand with `psql`, as above, also works (CI does both).
