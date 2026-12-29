BEGIN;
SET ROLE penatia_insights_owner;
DELETE FROM activity.event
 WHERE source = 'github'
   AND kind = 'pull_request'
   AND (
       occurred_at >= TIMESTAMPTZ '2026-11-29T00:00:00Z'
       OR (attrs->>'merged_at' IS NOT NULL AND (attrs->>'merged_at')::timestamptz >= TIMESTAMPTZ '2026-11-29T00:00:00Z')
   );
RESET ROLE;
COMMIT;
