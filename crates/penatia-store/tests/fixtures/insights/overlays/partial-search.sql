BEGIN;
SET ROLE penatia_insights_owner;
UPDATE activity.coverage
   SET fetched_at = TIMESTAMPTZ '2026-12-28T00:55:00Z'
 WHERE source = 'github' AND day <> DATE '2026-12-27';
UPDATE activity.observation
   SET fetched_at = TIMESTAMPTZ '2026-12-28T00:55:00Z'
 WHERE source = 'github' AND day <> DATE '2026-12-27';
UPDATE activity.event
   SET fetched_at = TIMESTAMPTZ '2026-12-28T00:55:00Z'
 WHERE source = 'github';
UPDATE activity.event
   SET fetched_at = TIMESTAMPTZ '2026-12-28T01:05:00Z'
 WHERE source = 'github'
   AND entity = 'fixture/penatia'
   AND (
       (occurred_at >= TIMESTAMPTZ '2026-12-27T00:00:00Z' AND occurred_at < TIMESTAMPTZ '2026-12-28T00:00:00Z')
       OR (attrs->>'merged_at' >= '2026-12-27T00:00:00Z' AND attrs->>'merged_at' < '2026-12-28T00:00:00Z')
   );
DELETE FROM activity.observation
 WHERE source = 'github' AND day = DATE '2026-12-27' AND entity <> 'fixture/penatia';
UPDATE activity.observation
   SET fetched_at = TIMESTAMPTZ '2026-12-28T01:05:00Z'
 WHERE source = 'github' AND day = DATE '2026-12-27' AND entity = 'fixture/penatia';
UPDATE activity.coverage
   SET state = 'partial', reason = 'incomplete', fetched_at = TIMESTAMPTZ '2026-12-28T01:05:00Z'
 WHERE source = 'github' AND day = DATE '2026-12-27';
UPDATE activity.source
   SET last_attempt_at = TIMESTAMPTZ '2026-12-28T01:05:00Z',
       last_incomplete_at = TIMESTAMPTZ '2026-12-28T01:05:00Z',
       last_success_at = TIMESTAMPTZ '2026-12-28T00:55:00Z',
       data_as_of = TIMESTAMPTZ '2026-12-28T00:55:00Z'
 WHERE id = 'github';
RESET ROLE;
COMMIT;
