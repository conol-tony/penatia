-- Overlay: reader-hidden (§8.8)
-- Move devices 1 and 6 from Study to Studio at 27 Dec 21:00 SGT (revisions 13, 14).
BEGIN;
SET LOCAL ROLE penatia_app;
UPDATE app.devices SET site_id = 1, room_id = 2 WHERE id IN (1, 6);
UPDATE app.device_placements
SET to_at = timestamptz '2026-12-27T13:00:00Z', to_revision = 13
WHERE device_id = 1 AND to_at IS NULL;
INSERT INTO app.device_placements (device_id, site_id, room_id, from_at, to_at, from_revision, to_revision, provenance)
VALUES (1, 1, 2, timestamptz '2026-12-27T13:00:00Z', NULL, 13, NULL, 'live');
UPDATE app.device_placements
SET to_at = timestamptz '2026-12-27T13:00:00Z', to_revision = 14
WHERE device_id = 6 AND to_at IS NULL;
INSERT INTO app.device_placements (device_id, site_id, room_id, from_at, to_at, from_revision, to_revision, provenance)
VALUES (6, 1, 2, timestamptz '2026-12-27T13:00:00Z', NULL, 14, NULL, 'live');
INSERT INTO app.location_audit (at, principal, outcome, op, revision, target_kind, target_id, before_snapshot, after_snapshot)
VALUES
    (timestamptz '2026-12-27T13:00:00Z', 'user:1', 'changed', 'place', 13, 'device', 1,
     '{"site":{"id":1,"name":"Home"},"room":{"id":1,"name":"Study"}}'::jsonb,
     '{"site":{"id":1,"name":"Home"},"room":{"id":2,"name":"Studio"}}'::jsonb),
    (timestamptz '2026-12-27T13:00:00Z', 'user:1', 'changed', 'place', 14, 'device', 6,
     '{"site":{"id":1,"name":"Home"},"room":{"id":1,"name":"Study"}}'::jsonb,
     '{"site":{"id":1,"name":"Home"},"room":{"id":2,"name":"Studio"}}'::jsonb);
UPDATE app.location_revision SET revision = 14 WHERE singleton = 1;
RESET ROLE;
COMMIT;
