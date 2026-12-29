-- Overlay: same-name (§8.8)
BEGIN;
SET LOCAL ROLE penatia_app;
INSERT INTO app.sites (id, name) OVERRIDING SYSTEM VALUE VALUES (2, 'Office');
INSERT INTO app.rooms (id, site_id, name) OVERRIDING SYSTEM VALUE VALUES (5, 2, 'Studio');
UPDATE app.devices SET site_id = 2, room_id = 5 WHERE id = 3;
INSERT INTO app.device_placements (device_id, site_id, room_id, from_at, to_at, from_revision, to_revision, provenance)
VALUES (3, 2, 5, timestamptz '2026-12-27T14:02:00Z', NULL, 15, NULL, 'live');
UPDATE app.rooms SET name = 'Music' WHERE id = 5;
INSERT INTO app.location_audit (at, principal, outcome, op, revision, target_kind, target_id, before_snapshot, after_snapshot)
VALUES
    (timestamptz '2026-12-27T14:00:00Z', 'user:1', 'changed', 'create_site', 13, 'site', 2, NULL, '{"site":{"id":2,"name":"Office"},"room":null}'::jsonb),
    (timestamptz '2026-12-27T14:01:00Z', 'user:1', 'changed', 'create_room', 14, 'room', 5, NULL, '{"site":{"id":2,"name":"Office"},"room":{"id":5,"name":"Studio"}}'::jsonb),
    (timestamptz '2026-12-27T14:02:00Z', 'user:1', 'changed', 'place', 15, 'device', 3, '{"site":null,"room":null}'::jsonb, '{"site":{"id":2,"name":"Office"},"room":{"id":5,"name":"Studio"}}'::jsonb),
    (timestamptz '2026-12-27T14:03:00Z', 'user:1', 'changed', 'rename_room', 16, 'room', 5, '{"site":{"id":2,"name":"Office"},"room":{"id":5,"name":"Studio"}}'::jsonb, '{"site":{"id":2,"name":"Office"},"room":{"id":5,"name":"Music"}}'::jsonb);
UPDATE app.location_revision SET revision = 16 WHERE singleton = 1;
RESET ROLE;
COMMIT;
