BEGIN;
SET ROLE penatia_insights_owner;
DELETE FROM activity.observation
 WHERE source = 'openai' AND metric = 'usage' AND entity = 'gpt-5'
   AND day >= DATE '2026-12-01';
RESET ROLE;
COMMIT;
