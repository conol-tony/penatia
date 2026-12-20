-- Penatia · schema `app`: OLTP. Foreign keys, transactions.
--
-- Only what the v0.1 skeleton models: plugins and their state, the device
-- registry, principals and grants, the audit log. Users, sessions, events,
-- stream sessions and recording metadata come with the features that need them.

SET ROLE penatia_app;

-- An installed plugin (Integration).
CREATE TABLE app.plugins (
    id           text PRIMARY KEY,
    version      text NOT NULL,
    sha256       text NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    manifest     jsonb NOT NULL,
    state        text NOT NULL DEFAULT 'installed'
                 CHECK (state IN ('installed', 'running', 'disabled', 'failed')),
    installed_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE app.devices (
    id         bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    plugin_id  text NOT NULL REFERENCES app.plugins (id),
    -- Stable within the plugin.
    key        text NOT NULL,
    name       text NOT NULL,
    vendor     text,
    model      text,
    lifecycle  text NOT NULL DEFAULT 'discovered'
               CHECK (lifecycle IN ('discovered', 'adopted', 'ready', 'unavailable', 'disabled', 'removed')),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (plugin_id, key)
);

CREATE TABLE app.endpoints (
    device_id   bigint NOT NULL REFERENCES app.devices (id) ON DELETE CASCADE,
    number      integer NOT NULL CHECK (number BETWEEN 0 AND 65535),
    -- Matter Device Type id: the UI profile.
    device_type bigint,
    label       text NOT NULL DEFAULT '',
    PRIMARY KEY (device_id, number)
);

-- One capability instance. `id` is `telemetry.telemetry.metric_id`: the series
-- key is the instance, so the same cluster on two endpoints never collides.
CREATE TABLE app.capabilities (
    id         bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    device_id  bigint NOT NULL,
    endpoint   integer NOT NULL,
    -- A Matter cluster + attribute, or an extension `x.<vendor>.<name>`.
    cluster    bigint,
    attribute  bigint,
    extension  text CHECK (extension ~ '^x(\.[a-z0-9_-]+){2,}$'),
    value_type text NOT NULL CHECK (value_type IN ('bool', 'int', 'float', 'text')),
    readable   boolean NOT NULL DEFAULT true,
    writable   boolean NOT NULL DEFAULT false,
    reportable boolean NOT NULL DEFAULT true,
    nullable   boolean NOT NULL DEFAULT false,
    unit       text,
    min_value  double precision,
    max_value  double precision,
    -- Provisional (RFC 0003): 'assumed' is state nothing reports back.
    fidelity   text NOT NULL DEFAULT 'reported' CHECK (fidelity IN ('reported', 'assumed')),
    FOREIGN KEY (device_id, endpoint) REFERENCES app.endpoints (device_id, number) ON DELETE CASCADE,
    CHECK ((cluster IS NOT NULL AND attribute IS NOT NULL AND extension IS NULL)
        OR (cluster IS NULL AND attribute IS NULL AND extension IS NOT NULL)),
    UNIQUE NULLS NOT DISTINCT (device_id, endpoint, cluster, attribute, extension)
);

-- Who can ask. The relay is not a principal.
CREATE TABLE app.principals (
    id           bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    kind         text NOT NULL CHECK (kind IN ('user', 'agent', 'integration')),
    name         text NOT NULL,
    -- SHA-256 of the bearer token. The token itself is never stored.
    token_sha256 bytea UNIQUE CHECK (octet_length(token_sha256) = 32),
    created_at   timestamptz NOT NULL DEFAULT now(),
    revoked_at   timestamptz
);

-- Scope × privilege. Deny by default: no row, no access.
CREATE TABLE app.grants (
    id            bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    principal_id  bigint NOT NULL REFERENCES app.principals (id) ON DELETE CASCADE,
    scope         text NOT NULL
                  CHECK (scope IN ('all', 'device', 'endpoint', 'capability_type', 'capability')),
    device_id     bigint REFERENCES app.devices (id) ON DELETE CASCADE,
    endpoint      integer,
    capability_id bigint REFERENCES app.capabilities (id) ON DELETE CASCADE,
    cluster       bigint,
    attribute     bigint,
    extension     text,
    privilege     text NOT NULL CHECK (privilege IN ('view', 'operate', 'manage', 'admin')),
    expires_at    timestamptz,
    created_at    timestamptz NOT NULL DEFAULT now(),
    CHECK (CASE scope
        WHEN 'all' THEN device_id IS NULL AND capability_id IS NULL
        WHEN 'device' THEN device_id IS NOT NULL AND endpoint IS NULL
        WHEN 'endpoint' THEN device_id IS NOT NULL AND endpoint IS NOT NULL
        WHEN 'capability_type' THEN (cluster IS NOT NULL AND attribute IS NOT NULL) OR extension IS NOT NULL
        WHEN 'capability' THEN capability_id IS NOT NULL
    END)
);
CREATE INDEX grants_principal ON app.grants (principal_id);

-- Every action, granted or denied. No foreign keys on purpose: the log
-- outlives the principals and devices it names.
CREATE TABLE app.audit (
    seq           bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    at            timestamptz NOT NULL DEFAULT now(),
    principal     text NOT NULL,
    kind          text NOT NULL
                  CHECK (kind IN ('action_requested', 'action_denied', 'action_rejected',
                                  'action_expired', 'action_succeeded', 'action_failed')),
    device_id     bigint,
    endpoint      integer,
    capability    text,
    -- The `action_requested` row this row completes.
    command       bigint,
    detail        text NOT NULL DEFAULT ''
);

CREATE FUNCTION app.audit_is_append_only() RETURNS trigger
    LANGUAGE plpgsql AS
$$
BEGIN
    RAISE EXCEPTION 'app.audit is append-only';
END
$$;

CREATE TRIGGER audit_no_rewrite
    BEFORE UPDATE OR DELETE ON app.audit
    FOR EACH ROW EXECUTE FUNCTION app.audit_is_append_only();
CREATE TRIGGER audit_no_truncate
    BEFORE TRUNCATE ON app.audit
    FOR EACH STATEMENT EXECUTE FUNCTION app.audit_is_append_only();

-- host.kv (RFC 0003 §3): protocol state, namespaced by plugin. Not a second
-- device database.
CREATE TABLE app.plugin_kv (
    plugin_id  text NOT NULL REFERENCES app.plugins (id) ON DELETE CASCADE,
    key        text NOT NULL,
    value      bytea NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (plugin_id, key)
);

-- host.secrets: slots the owner fills in; read-only to the plugin. Stored as
-- given — encryption at rest and what a backup contains are not settled.
CREATE TABLE app.plugin_secrets (
    plugin_id  text NOT NULL REFERENCES app.plugins (id) ON DELETE CASCADE,
    slot       text NOT NULL,
    value      bytea NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (plugin_id, slot)
);

RESET ROLE;
