-- Penatia · one database, two schemas, two roles (DR-0009).
--
-- Run every migration in name order, as the owner of database `penatia` or a
-- superuser, in one transaction each:
--
--   psql -v ON_ERROR_STOP=1 --single-transaction -d penatia -f migrations/0001_roles_and_schemas.sql
--
-- The roles are created without passwords. How the core authenticates as them
-- (peer auth on the unix socket, or passwords set at install) is deployment.

DO $$
BEGIN
    IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'penatia_app') THEN
        CREATE ROLE penatia_app LOGIN;
    END IF;
    IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'penatia_telemetry') THEN
        CREATE ROLE penatia_telemetry LOGIN;
    END IF;
END
$$;

CREATE SCHEMA app AUTHORIZATION penatia_app;
CREATE SCHEMA telemetry AUTHORIZATION penatia_telemetry;

-- Role-level settings replace the isolation two databases used to give.
ALTER ROLE penatia_app SET search_path = app;
ALTER ROLE penatia_app SET statement_timeout = '5s';

ALTER ROLE penatia_telemetry SET search_path = telemetry;
ALTER ROLE penatia_telemetry SET statement_timeout = '30s';
-- A lost batch on power failure is acceptable; a stalled ingest is not.
ALTER ROLE penatia_telemetry SET synchronous_commit = off;

-- The app role reads history; it never writes telemetry.
GRANT USAGE ON SCHEMA telemetry TO penatia_app;
ALTER DEFAULT PRIVILEGES FOR ROLE penatia_telemetry IN SCHEMA telemetry
    GRANT SELECT ON TABLES TO penatia_app;
