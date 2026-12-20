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

There is no migration runner and no version table yet: the PostgreSQL client
and migration library are an open question in the design. CI applies these
files to a real PostgreSQL to keep them valid.
