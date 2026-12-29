-- Pre-0008 migration fixture: no-audit (§8.8)
-- Apply on a database at migration 0006 BEFORE applying 0008.
BEGIN;
SET LOCAL ROLE penatia_app;
INSERT INTO app.plugins (id, version, sha256, manifest, state)
VALUES ('host', '0.1.0', repeat('a', 64), '{}'::jsonb, 'running'),
       ('host-3', '0.1.0', repeat('c', 64), '{}'::jsonb, 'running')
ON CONFLICT (id) DO NOTHING;
INSERT INTO app.sites (id, name) OVERRIDING SYSTEM VALUE VALUES (1, 'Home');
INSERT INTO app.rooms (id, site_id, name) OVERRIDING SYSTEM VALUE VALUES (1, 1, 'Study'), (2, 1, 'Studio');
-- Device 5 placed in Studio without any audit row.
-- Device 2 unassigned and removed without any retirement audit row.
-- Device 3 unassigned and active (to be retired after 0008).
INSERT INTO app.devices (id, plugin_id, key, name, lifecycle, created_at, site_id, room_id)
OVERRIDING SYSTEM VALUE VALUES
    (2, 'host', 'dev-2', 'Legacy Removed', 'removed', timestamptz '2026-12-20T02:00:00Z', NULL, NULL),
    (3, 'host-3', 'dev-3', 'Active Unassigned', 'ready', timestamptz '2026-12-20T02:00:00Z', NULL, NULL),
    (5, 'host', 'dev-5', 'NAS No Audit', 'ready', timestamptz '2026-12-20T02:00:00Z', 1, 2);
SELECT setval(pg_get_serial_sequence('app.devices', 'id'), 100);
SELECT setval(pg_get_serial_sequence('app.sites', 'id'), 100);
SELECT setval(pg_get_serial_sequence('app.rooms', 'id'), 100);
RESET ROLE;
COMMIT;
