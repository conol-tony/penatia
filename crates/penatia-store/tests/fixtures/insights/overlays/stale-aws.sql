BEGIN;
SET ROLE penatia_insights_owner;
DELETE FROM activity.observation WHERE source = 'aws' AND day IN (DATE '2026-12-27', DATE '2026-12-28');
DELETE FROM activity.coverage WHERE source = 'aws' AND day IN (DATE '2026-12-27', DATE '2026-12-28');
UPDATE activity.coverage
   SET state = 'partial', reason = 'open', fetched_at = TIMESTAMPTZ '2026-12-26T00:12:00Z'
 WHERE source = 'aws' AND day = DATE '2026-12-26';
UPDATE activity.coverage
   SET fetched_at = TIMESTAMPTZ '2026-12-26T00:12:00Z'
 WHERE source = 'aws';
UPDATE activity.observation
   SET fetched_at = TIMESTAMPTZ '2026-12-26T00:12:00Z'
 WHERE source = 'aws';
UPDATE activity.source
   SET last_attempt_at = TIMESTAMPTZ '2026-12-26T00:12:00Z',
       last_success_at = TIMESTAMPTZ '2026-12-26T00:12:00Z',
       data_as_of = TIMESTAMPTZ '2026-12-26T00:12:00Z',
       covered_through = DATE '2026-12-26',
       next_attempt_at = TIMESTAMPTZ '2026-12-27T01:00:00Z'
 WHERE id = 'aws';
RESET ROLE;
COMMIT;
