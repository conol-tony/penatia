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

-- Agent updates (0006): target/size/unique checks, artifact size FK, append-only audit.
DO $$
DECLARE
    rel_id bigint;
    sha text := repeat('a', 64);
    sig text := repeat('b', 128);
    kid text := repeat('c', 16);
    enr text := repeat('1', 32);
BEGIN
    INSERT INTO app.agent_releases (major, minor, patch, os, arch, size, sha256, manifest, signature, key_id, created_by)
    VALUES (0, 2, 1, 'linux', 'x86_64', 4, sha, 'PAR1 0.2.1 linux x86_64 4 ' || sha, sig, kid, 'user:1')
    RETURNING id INTO rel_id;

    INSERT INTO app.agent_release_artifacts (release_id, size, bytes)
    VALUES (rel_id, 4, E'\\x7f454c46');

    -- Duplicate (os, arch, major, minor, patch) rejected.
    BEGIN
        INSERT INTO app.agent_releases (major, minor, patch, os, arch, size, sha256, manifest, signature, key_id, created_by)
        VALUES (0, 2, 1, 'linux', 'x86_64', 4, sha, 'PAR1 0.2.1 linux x86_64 4 ' || sha, sig, kid, 'user:1');
        RAISE EXCEPTION 'duplicate release accepted';
    EXCEPTION WHEN unique_violation THEN NULL;
    END;

    -- Invalid target rejected.
    BEGIN
        INSERT INTO app.agent_releases (major, minor, patch, os, arch, size, sha256, manifest, signature, key_id, created_by)
        VALUES (0, 2, 2, 'windows', 'x86_64', 4, sha, 'PAR1 0.2.2 windows x86_64 4 ' || sha, sig, kid, 'user:1');
        RAISE EXCEPTION 'invalid target accepted';
    EXCEPTION WHEN check_violation THEN NULL;
    END;

    -- Invalid size (0 or > 32 MiB) rejected.
    BEGIN
        INSERT INTO app.agent_releases (major, minor, patch, os, arch, size, sha256, manifest, signature, key_id, created_by)
        VALUES (0, 2, 3, 'linux', 'x86_64', 0, sha, 'PAR1 0.2.3 linux x86_64 0 ' || sha, sig, kid, 'user:1');
        RAISE EXCEPTION 'zero size release accepted';
    EXCEPTION WHEN check_violation THEN NULL;
    END;
    BEGIN
        INSERT INTO app.agent_releases (major, minor, patch, os, arch, size, sha256, manifest, signature, key_id, created_by)
        VALUES (0, 2, 4, 'linux', 'x86_64', 33554433, sha, 'PAR1 0.2.4 linux x86_64 33554433 ' || sha, sig, kid, 'user:1');
        RAISE EXCEPTION 'oversize release accepted';
    EXCEPTION WHEN check_violation THEN NULL;
    END;

    -- Artifact length mismatch rejected.
    BEGIN
        UPDATE app.agent_release_artifacts SET bytes = E'\\x00' WHERE release_id = rel_id;
        RAISE EXCEPTION 'mismatched artifact length accepted';
    EXCEPTION WHEN check_violation THEN NULL;
    END;

    -- Status row tied to pairing.
    INSERT INTO app.pairings (enrollment, instance, name, credential)
    VALUES (enr, 'dev.conol.host@' || enr, 'Test host', repeat('d', 64));
    INSERT INTO app.agent_update_status (enrollment, policy, version, os, arch, mode, state)
    VALUES (enr, 'canary', '0.2.0', 'linux', 'x86_64', 'auto', 'idle');

    -- Agent update audit is append-only (UPDATE, DELETE, TRUNCATE).
    INSERT INTO app.agent_update_audit (principal, op, release_id, detail)
    VALUES ('user:1', 'publish', rel_id, '0.2.1 linux-x86_64');
    BEGIN
        UPDATE app.agent_update_audit SET detail = 'tampered';
        RAISE EXCEPTION 'agent_update_audit row was updated';
    EXCEPTION WHEN raise_exception THEN
        IF SQLERRM <> 'app.agent_update_audit is append-only' THEN RAISE; END IF;
    END;
    BEGIN
        DELETE FROM app.agent_update_audit;
        RAISE EXCEPTION 'agent_update_audit row was deleted';
    EXCEPTION WHEN raise_exception THEN
        IF SQLERRM <> 'app.agent_update_audit is append-only' THEN RAISE; END IF;
    END;
    BEGIN
        TRUNCATE app.agent_update_audit;
        RAISE EXCEPTION 'agent_update_audit was truncated';
    EXCEPTION WHEN raise_exception THEN
        IF SQLERRM <> 'app.agent_update_audit is append-only' THEN RAISE; END IF;
    END;
END
$$;

ROLLBACK;
