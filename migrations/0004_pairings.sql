SET ROLE penatia_app;

-- The instance is allocated before the plugin first declares its device.
CREATE TABLE app.pairings (
    enrollment text PRIMARY KEY,
    instance text UNIQUE NOT NULL,
    name text NOT NULL,
    credential text CHECK (credential ~ '^[0-9a-f]{64}$'),
    delivery text,
    release_token text CHECK (release_token ~ '^[0-9a-f]{64}$'),
    CHECK ((credential IS NULL) <> (release_token IS NULL))
);
RESET ROLE;
