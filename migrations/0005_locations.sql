-- Penatia · physical locations: sites, rooms, device placement and append-only audit.
-- Forward-only and idempotent (safe under public.penatia_migrations or direct re-run).

SET ROLE penatia_app;

CREATE TABLE IF NOT EXISTS app.sites (
    id       bigint GENERATED ALWAYS AS IDENTITY (NO CYCLE MAXVALUE 9007199254740991) PRIMARY KEY
             CHECK (id > 0 AND id <= 9007199254740991),
    name     text NOT NULL
             CHECK (
                 char_length(name) BETWEEN 1 AND 64
                 AND name = btrim(name, ' ')
                 AND strpos(name, '  ') = 0
                 AND name !~ E'[\u0001-\u001F\u007F-\u009F\u00A0\u00AD\u061C\u1680\u2000-\u200B\u200E\u200F\u2028-\u202F\u205F\u2060\u2066-\u2069\u3000\uFEFF]'
             ),
    name_key text COLLATE "C" GENERATED ALWAYS AS (
                 translate(name, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz')
             ) STORED NOT NULL,
    UNIQUE (name_key)
);

CREATE TABLE IF NOT EXISTS app.rooms (
    id       bigint GENERATED ALWAYS AS IDENTITY (NO CYCLE MAXVALUE 9007199254740991) PRIMARY KEY
             CHECK (id > 0 AND id <= 9007199254740991),
    site_id  bigint NOT NULL REFERENCES app.sites (id) ON DELETE RESTRICT,
    name     text NOT NULL
             CHECK (
                 char_length(name) BETWEEN 1 AND 64
                 AND name = btrim(name, ' ')
                 AND strpos(name, '  ') = 0
                 AND name !~ E'[\u0001-\u001F\u007F-\u009F\u00A0\u00AD\u061C\u1680\u2000-\u200B\u200E\u200F\u2028-\u202F\u205F\u2060\u2066-\u2069\u3000\uFEFF]'
             ),
    name_key text COLLATE "C" GENERATED ALWAYS AS (
                 translate(name, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz')
             ) STORED NOT NULL,
    UNIQUE (site_id, name_key),
    UNIQUE (site_id, id)
);

ALTER TABLE app.devices
    ADD COLUMN IF NOT EXISTS site_id bigint REFERENCES app.sites (id) ON DELETE RESTRICT,
    ADD COLUMN IF NOT EXISTS room_id bigint;

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'devices_room_fk' AND conrelid = 'app.devices'::regclass
    ) THEN
        ALTER TABLE app.devices
            ADD CONSTRAINT devices_room_fk
            FOREIGN KEY (site_id, room_id)
            REFERENCES app.rooms (site_id, id) MATCH SIMPLE
            ON DELETE RESTRICT;
    END IF;
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'devices_room_requires_site' AND conrelid = 'app.devices'::regclass
    ) THEN
        ALTER TABLE app.devices
            ADD CONSTRAINT devices_room_requires_site
            CHECK (room_id IS NULL OR site_id IS NOT NULL);
    END IF;
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'devices_removed_unassigned' AND conrelid = 'app.devices'::regclass
    ) THEN
        ALTER TABLE app.devices
            ADD CONSTRAINT devices_removed_unassigned
            CHECK (lifecycle <> 'removed' OR site_id IS NULL);
    END IF;
END
$$;

CREATE INDEX IF NOT EXISTS devices_location ON app.devices (site_id, room_id);

CREATE TABLE IF NOT EXISTS app.location_revision (
    singleton smallint PRIMARY KEY CHECK (singleton = 1),
    revision  bigint NOT NULL DEFAULT 0
              CHECK (revision >= 0 AND revision <= 9007199254740991)
);

INSERT INTO app.location_revision (singleton, revision)
VALUES (1, 0)
ON CONFLICT (singleton) DO NOTHING;

-- Append-only location audit log. No foreign keys to sites, rooms or devices so
-- events outlive deleted entities.
CREATE TABLE IF NOT EXISTS app.location_audit (
    seq             bigint GENERATED ALWAYS AS IDENTITY (NO CYCLE MAXVALUE 9007199254740991) PRIMARY KEY
                    CHECK (seq > 0 AND seq <= 9007199254740991),
    at              timestamptz NOT NULL DEFAULT now(),
    principal       text NOT NULL,
    outcome         text NOT NULL CHECK (outcome IN ('changed', 'denied')),
    op              text NOT NULL
                    CHECK (op IN ('create_site', 'rename_site', 'delete_site',
                                  'create_room', 'rename_room', 'delete_room',
                                  'place', 'change_locations', 'read_audit')),
    revision        bigint UNIQUE
                    CHECK (revision IS NULL OR (revision > 0 AND revision <= 9007199254740991)),
    target_kind     text CHECK (target_kind IS NULL OR target_kind IN ('site', 'room', 'device')),
    target_id       bigint CHECK (target_id IS NULL OR (target_id > 0 AND target_id <= 9007199254740991)),
    before_snapshot jsonb,
    after_snapshot  jsonb,
    reason          text,
    CHECK (
        (outcome = 'changed'
            AND op IN ('create_site', 'rename_site', 'delete_site',
                       'create_room', 'rename_room', 'delete_room', 'place')
            AND revision IS NOT NULL
            AND target_kind IS NOT NULL
            AND target_id IS NOT NULL
            AND (reason IS NULL OR (op = 'place' AND reason = 'retired'))
            AND CASE op
                WHEN 'create_site' THEN target_kind = 'site' AND before_snapshot IS NULL AND after_snapshot IS NOT NULL
                WHEN 'rename_site' THEN target_kind = 'site' AND before_snapshot IS NOT NULL AND after_snapshot IS NOT NULL
                WHEN 'delete_site' THEN target_kind = 'site' AND before_snapshot IS NOT NULL AND after_snapshot IS NULL
                WHEN 'create_room' THEN target_kind = 'room' AND before_snapshot IS NULL AND after_snapshot IS NOT NULL
                WHEN 'rename_room' THEN target_kind = 'room' AND before_snapshot IS NOT NULL AND after_snapshot IS NOT NULL
                WHEN 'delete_room' THEN target_kind = 'room' AND before_snapshot IS NOT NULL AND after_snapshot IS NULL
                WHEN 'place' THEN target_kind = 'device' AND before_snapshot IS NOT NULL AND after_snapshot IS NOT NULL
            END)
        OR (outcome = 'denied'
            AND op IN ('change_locations', 'read_audit')
            AND revision IS NULL
            AND target_kind IS NULL
            AND target_id IS NULL
            AND before_snapshot IS NULL
            AND after_snapshot IS NULL
            AND reason IS NOT DISTINCT FROM 'forbidden')
    )
);

CREATE OR REPLACE FUNCTION app.location_audit_is_append_only() RETURNS trigger
    LANGUAGE plpgsql AS
$$
BEGIN
    RAISE EXCEPTION 'app.location_audit is append-only';
END
$$;

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_trigger
        WHERE tgname = 'location_audit_no_rewrite' AND tgrelid = 'app.location_audit'::regclass
    ) THEN
        CREATE TRIGGER location_audit_no_rewrite
            BEFORE UPDATE OR DELETE ON app.location_audit
            FOR EACH ROW EXECUTE FUNCTION app.location_audit_is_append_only();
    END IF;
    IF NOT EXISTS (
        SELECT 1 FROM pg_trigger
        WHERE tgname = 'location_audit_no_truncate' AND tgrelid = 'app.location_audit'::regclass
    ) THEN
        CREATE TRIGGER location_audit_no_truncate
            BEFORE TRUNCATE ON app.location_audit
            FOR EACH STATEMENT EXECUTE FUNCTION app.location_audit_is_append_only();
    END IF;
END
$$;

RESET ROLE;
