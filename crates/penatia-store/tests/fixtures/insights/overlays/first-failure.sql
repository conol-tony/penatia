BEGIN;
SET ROLE penatia_insights_owner;
DELETE FROM activity.event WHERE source = 'github';
DELETE FROM activity.observation WHERE source = 'github';
DELETE FROM activity.coverage WHERE source = 'github';
UPDATE activity.source
   SET configured = true,
       last_attempt_at = TIMESTAMPTZ '2026-12-28T01:05:00Z',
       last_success_at = NULL,
       last_failure_at = TIMESTAMPTZ '2026-12-28T01:05:00Z',
       last_incomplete_at = NULL,
       next_attempt_at = TIMESTAMPTZ '2026-12-28T02:05:00Z',
       data_as_of = NULL,
       covered_through = NULL,
       last_error_kind = 'network',
       last_error_status = NULL,
       last_error = 'connection timed out'
 WHERE id = 'github';
RESET ROLE;
COMMIT;
