-- Not a migration: run after the migrations to check they behave. Rolls back.
BEGIN;

INSERT INTO app.plugins (id, version, sha256, manifest)
VALUES ('dev.conol.daikin-remote', '0.1.0', repeat('0', 64), '{}');
INSERT INTO app.devices (plugin_id, key, name)
VALUES ('dev.conol.daikin-remote', 'remote', 'Daikin remote');
INSERT INTO app.endpoints (device_id, number) SELECT id, 1 FROM app.devices;
INSERT INTO app.capabilities (device_id, endpoint, cluster, attribute, value_type, writable, fidelity)
SELECT id, 1, x'0201'::int, x'0011'::int, 'float', true, 'assumed' FROM app.devices;
INSERT INTO app.capabilities (device_id, endpoint, extension, value_type, writable, fidelity)
SELECT id, 1, 'x.daikin.econo', 'bool', true, 'assumed' FROM app.devices;

-- The same capability twice on one endpoint is refused.
DO $$
BEGIN
    INSERT INTO app.capabilities (device_id, endpoint, extension, value_type)
    SELECT id, 1, 'x.daikin.econo', 'bool' FROM app.devices;
    RAISE EXCEPTION 'duplicate capability was accepted';
EXCEPTION WHEN unique_violation THEN NULL;
END
$$;

-- The audit log is append-only.
INSERT INTO app.audit (principal, kind) VALUES ('user:1', 'action_requested');
DO $$
BEGIN
    UPDATE app.audit SET detail = 'rewritten';
    RAISE EXCEPTION 'audit row was updated';
EXCEPTION WHEN raise_exception THEN
    IF SQLERRM <> 'app.audit is append-only' THEN RAISE; END IF;
END
$$;

-- Day partitions: a row goes to its day, a stray row to the default.
SELECT telemetry.ensure_partition(DATE '2026-12-20');
SELECT telemetry.ensure_partition(DATE '2026-12-20');  -- idempotent
INSERT INTO telemetry.telemetry VALUES
    ('2026-12-20 23:59:59+00', 1, 1, 24.5),
    ('1970-01-01 00:00:00+00', 1, 1, 0);
DO $$
BEGIN
    IF (SELECT count(*) FROM telemetry.telemetry_20261220) <> 1
       OR (SELECT count(*) FROM telemetry.telemetry_default) <> 1 THEN
        RAISE EXCEPTION 'rows did not land in the expected partitions';
    END IF;
END
$$;
SELECT telemetry.drop_partition(DATE '2026-12-20');

-- Role settings from DR-0009.
DO $$
BEGIN
    IF NOT EXISTS (
        SELECT FROM pg_db_role_setting s JOIN pg_roles r ON r.oid = s.setrole
        WHERE r.rolname = 'penatia_telemetry' AND 'synchronous_commit=off' = ANY (s.setconfig)
    ) THEN
        RAISE EXCEPTION 'penatia_telemetry does not have synchronous_commit = off';
    END IF;
END
$$;

ROLLBACK;
