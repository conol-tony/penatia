-- Overlay: offline-nas (§8.8)
BEGIN;
SET LOCAL ROLE penatia_app;
UPDATE app.devices SET lifecycle = 'unavailable' WHERE id = 5;
RESET ROLE;
SET LOCAL ROLE penatia_telemetry;
DELETE FROM telemetry.telemetry WHERE device_id = 5 AND ts > timestamptz '2026-12-27T22:42:00Z';
RESET ROLE;
COMMIT;
