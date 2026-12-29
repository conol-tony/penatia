BEGIN;
SET ROLE penatia_insights_owner;
DELETE FROM activity.observation WHERE source = 'anthropic' AND day = DATE '2026-12-10';
DELETE FROM activity.coverage WHERE source = 'anthropic' AND day = DATE '2026-12-10';
RESET ROLE;
COMMIT;
