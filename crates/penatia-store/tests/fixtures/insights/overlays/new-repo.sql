BEGIN;
SET ROLE penatia_insights_owner;
INSERT INTO activity.repo (id, name, slot, hidden, added_at)
VALUES ('fixture/newrepo', 'newrepo', NULL, false, TIMESTAMPTZ '2026-12-28T01:10:00Z');
RESET ROLE;
COMMIT;
