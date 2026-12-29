BEGIN;
SET LOCAL ROLE penatia_app;
INSERT INTO app.plugins (id, version, sha256, manifest, state)
VALUES ('host', '0.1.0', repeat('a', 64), '{}'::jsonb, 'running')
ON CONFLICT (id) DO NOTHING;
INSERT INTO app.sites (id, name) OVERRIDING SYSTEM VALUE VALUES (1, 'Home');
INSERT INTO app.rooms (id, site_id, name) OVERRIDING SYSTEM VALUE VALUES (1, 1, 'Study'), (2, 1, 'Studio'), (3, 1, 'Living room');
INSERT INTO app.devices (id, plugin_id, key, name, lifecycle, created_at, site_id, room_id)
OVERRIDING SYSTEM VALUE VALUES
    (5, 'host', 'nas', 'NAS', 'ready', timestamptz '2026-12-20T02:00:00Z', 1, 2);
INSERT INTO app.endpoints (device_id, number, label) VALUES (5, 1, 'Host');
INSERT INTO app.capabilities (id, device_id, endpoint, extension, value_type, readable, writable, reportable, nullable, unit, fidelity)
OVERRIDING SYSTEM VALUE VALUES (51, 5, 1, 'x.host.cpu-percent', 'float', true, false, true, false, '%', 'reported');
INSERT INTO app.location_audit (at, principal, outcome, op, revision, target_kind, target_id, before_snapshot, after_snapshot)
VALUES
    (timestamptz '2026-12-26T04:00:00Z', 'user:1', 'changed', 'place', 1, 'device', 5, '{"site":null,"room":null}'::jsonb, '{"site":{"id":1,"name":"Home"},"room":{"id":1,"name":"Study"}}'::jsonb),
    (timestamptz '2026-12-26T05:00:00Z', 'user:1', 'changed', 'place', 2, 'device', 5, '{"site":{"id":1,"name":"Home"},"room":{"id":1,"name":"Study"}}'::jsonb, '{"site":{"id":1,"name":"Home"},"room":{"id":3,"name":"Living room"}}'::jsonb),
    (timestamptz '2026-12-26T06:00:00Z', 'user:1', 'changed', 'place', 3, 'device', 5, '{"site":{"id":1,"name":"Home"},"room":{"id":3,"name":"Living room"}}'::jsonb, '{"site":{"id":1,"name":"Home"},"room":{"id":2,"name":"Studio"}}'::jsonb),
    (timestamptz '2026-12-26T05:30:00Z', 'user:1', 'changed', 'place', 4, 'device', 5, '{"site":{"id":1,"name":"Home"},"room":{"id":2,"name":"Studio"}}'::jsonb, '{"site":{"id":1,"name":"Home"},"room":{"id":1,"name":"Study"}}'::jsonb);
UPDATE app.location_revision SET revision = 4 WHERE singleton = 1;
RESET ROLE;
COMMIT;
