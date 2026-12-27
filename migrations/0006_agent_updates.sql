-- Agent release catalog, binary artifacts, per-enrollment rollout state, and
-- append-only update audit. Forward-only and idempotent.

SET ROLE penatia_app;

CREATE TABLE IF NOT EXISTS app.agent_releases (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    major bigint NOT NULL CHECK (major BETWEEN 0 AND 4294967295),
    minor bigint NOT NULL CHECK (minor BETWEEN 0 AND 4294967295),
    patch bigint NOT NULL CHECK (patch BETWEEN 0 AND 4294967295),
    os text NOT NULL, arch text NOT NULL,
    CHECK ((os, arch) IN (('linux','x86_64'),('linux','aarch64'),('macos','aarch64'))),
    size integer NOT NULL CHECK (size BETWEEN 1 AND 33554432),
    sha256 text NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    manifest text NOT NULL CHECK (octet_length(manifest) BETWEEN 1 AND 256),
    signature text NOT NULL CHECK (signature ~ '^[0-9a-f]{128}$'),
    key_id text NOT NULL CHECK (key_id ~ '^[0-9a-f]{16}$'),
    state text NOT NULL DEFAULT 'draft'
        CHECK (state IN ('draft','canary','active','withdrawn')),
    notes text NOT NULL DEFAULT '' CHECK (char_length(notes) <= 2000),
    created_at timestamptz NOT NULL DEFAULT now(), created_by text NOT NULL,
    deleted_at timestamptz,
    CHECK (deleted_at IS NULL OR state IN ('draft','withdrawn')),
    UNIQUE (os, arch, major, minor, patch),
    UNIQUE (id, size)
);

CREATE TABLE IF NOT EXISTS app.agent_release_artifacts (
    release_id bigint PRIMARY KEY,
    size integer NOT NULL,
    bytes bytea NOT NULL CHECK (octet_length(bytes) = size),
    FOREIGN KEY (release_id, size) REFERENCES app.agent_releases (id, size)
);
ALTER TABLE app.agent_release_artifacts ALTER COLUMN bytes SET STORAGE EXTERNAL;

CREATE TABLE IF NOT EXISTS app.agent_update_status (
    enrollment text PRIMARY KEY REFERENCES app.pairings(enrollment) ON DELETE CASCADE,
    policy text NOT NULL DEFAULT 'auto' CHECK (policy IN ('auto','canary','hold')),
    version text CHECK (octet_length(version) BETWEEN 5 AND 32),
    os text, arch text, key_ids text CHECK (octet_length(key_ids) <= 67),
    CHECK ((os IS NULL AND arch IS NULL) OR
           (os IS NOT NULL AND arch IS NOT NULL AND
            (os, arch) IN (('linux','x86_64'),('linux','aarch64'),('macos','aarch64')))),
    mode text CHECK (mode IN ('auto','notify','off','manual')),
    state text CHECK (state IN ('idle','available','downloading','staged',
                               'probation','applied','failed','rolled-back')),
    subject text CHECK (octet_length(subject) BETWEEN 5 AND 32),
    code text CHECK (code IN ('sig','digest','size','target','downgrade','format',
            'offset','io','space','selftest','swap','exec','probation','gone',
            'timeout','config','history','unsupported')),
    offered bigint REFERENCES app.agent_releases(id),
    last_check_at timestamptz, changed_at timestamptz
);

CREATE TABLE IF NOT EXISTS app.agent_update_audit (
    seq bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    at timestamptz NOT NULL DEFAULT now(),
    principal text NOT NULL,
    op text NOT NULL CHECK (op IN ('publish','state','notes','delete','policy',
                                    'offered','result','rejected','denied')),
    release_id bigint, enrollment text,
    detail text NOT NULL DEFAULT '' CHECK (octet_length(detail) <= 512)
);

CREATE OR REPLACE FUNCTION app.agent_update_audit_is_append_only()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'app.agent_update_audit is append-only';
END;
$$;

CREATE OR REPLACE TRIGGER agent_update_audit_no_rewrite
    BEFORE UPDATE OR DELETE ON app.agent_update_audit
    FOR EACH ROW EXECUTE FUNCTION app.agent_update_audit_is_append_only();

CREATE OR REPLACE TRIGGER agent_update_audit_no_truncate
    BEFORE TRUNCATE ON app.agent_update_audit
    FOR EACH STATEMENT EXECUTE FUNCTION app.agent_update_audit_is_append_only();

RESET ROLE;
