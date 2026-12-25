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

-- Locations (0005): canonical names, site/room integrity, restrictive deletes, append-only audit.
DO $$
DECLARE
    s1 bigint;
    s2 bigint;
    r1 bigint;
    d1 bigint;
BEGIN
    SELECT id INTO d1 FROM app.devices LIMIT 1;
    INSERT INTO app.sites (name) VALUES ('Home') RETURNING id INTO s1;
    INSERT INTO app.sites (name) VALUES ('Office') RETURNING id INTO s2;
    INSERT INTO app.rooms (site_id, name) VALUES (s1, 'Study') RETURNING id INTO r1;

    -- ASCII case-folded duplicate site name is rejected.
    BEGIN
        INSERT INTO app.sites (name) VALUES ('HOME');
        RAISE EXCEPTION 'duplicate site key accepted';
    EXCEPTION WHEN unique_violation THEN NULL;
    END;

    -- Orphan room is rejected.
    BEGIN
        INSERT INTO app.rooms (site_id, name) VALUES (999999, 'Ghost');
        RAISE EXCEPTION 'orphan room accepted';
    EXCEPTION WHEN foreign_key_violation THEN NULL;
    END;

    -- Room without site is rejected.
    BEGIN
        UPDATE app.devices SET site_id = NULL, room_id = r1 WHERE id = d1;
        RAISE EXCEPTION 'room without site accepted';
    EXCEPTION WHEN check_violation THEN NULL;
    END;

    -- Cross-site (site, room) pair is rejected.
    BEGIN
        UPDATE app.devices SET site_id = s2, room_id = r1 WHERE id = d1;
        RAISE EXCEPTION 'cross-site pair accepted';
    EXCEPTION WHEN foreign_key_violation THEN NULL;
    END;

    -- Valid placement, then restrictive deletes and removed-unassigned check.
    UPDATE app.devices SET site_id = s1, room_id = r1 WHERE id = d1;
    BEGIN
        DELETE FROM app.rooms WHERE id = r1;
        RAISE EXCEPTION 'occupied room deleted';
    EXCEPTION WHEN foreign_key_violation THEN NULL;
    END;
    BEGIN
        DELETE FROM app.sites WHERE id = s1;
        RAISE EXCEPTION 'occupied site deleted';
    EXCEPTION WHEN foreign_key_violation THEN NULL;
    END;
    BEGIN
        UPDATE app.devices SET lifecycle = 'removed' WHERE id = d1;
        RAISE EXCEPTION 'placed removed device accepted';
    EXCEPTION WHEN check_violation THEN NULL;
    END;

    -- Singleton revision row cannot be duplicated.
    BEGIN
        INSERT INTO app.location_revision (singleton, revision) VALUES (2, 0);
        RAISE EXCEPTION 'second revision row accepted';
    EXCEPTION WHEN check_violation THEN NULL;
    END;

    -- Location audit is append-only and enforces the sanitized denial shape.
    INSERT INTO app.location_audit (principal, outcome, op, revision, target_kind, target_id, before_snapshot, after_snapshot)
    VALUES ('user:1', 'changed', 'create_site', 1, 'site', s1, NULL, jsonb_build_object('site', jsonb_build_object('id', s1, 'name', 'Home'), 'room', NULL));
    INSERT INTO app.location_audit (principal, outcome, op, reason)
    VALUES ('agent:1', 'denied', 'read_audit', 'forbidden');
    BEGIN
        INSERT INTO app.location_audit (principal, outcome, op)
        VALUES ('agent:1', 'denied', 'read_audit');
        RAISE EXCEPTION 'denied row with omitted/NULL reason was accepted';
    EXCEPTION WHEN check_violation THEN NULL;
    END;
    BEGIN
        UPDATE app.location_audit SET reason = 'tampered';
        RAISE EXCEPTION 'location_audit row was updated';
    EXCEPTION WHEN raise_exception THEN
        IF SQLERRM <> 'app.location_audit is append-only' THEN RAISE; END IF;
    END;
    BEGIN
        DELETE FROM app.location_audit;
        RAISE EXCEPTION 'location_audit row was deleted';
    EXCEPTION WHEN raise_exception THEN
        IF SQLERRM <> 'app.location_audit is append-only' THEN RAISE; END IF;
    END;
END
$$;

ROLLBACK;
