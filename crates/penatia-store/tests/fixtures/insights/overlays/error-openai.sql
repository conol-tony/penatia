BEGIN;
SET ROLE penatia_insights_owner;
DELETE FROM activity.observation WHERE source = 'openai' AND day = DATE '2026-12-28';
DELETE FROM activity.coverage WHERE source = 'openai' AND day = DATE '2026-12-28';
UPDATE activity.observation SET fetched_at = TIMESTAMPTZ '2026-12-28T00:02:00Z' WHERE source = 'openai';
UPDATE activity.coverage SET fetched_at = TIMESTAMPTZ '2026-12-28T00:02:00Z' WHERE source = 'openai';
UPDATE activity.source
   SET last_success_at = TIMESTAMPTZ '2026-12-28T00:02:00Z',
       data_as_of = TIMESTAMPTZ '2026-12-28T00:02:00Z',
       last_attempt_at = TIMESTAMPTZ '2026-12-28T01:02:00Z',
       last_failure_at = TIMESTAMPTZ '2026-12-28T01:02:00Z',
       next_attempt_at = TIMESTAMPTZ '2026-12-28T02:02:00Z',
       covered_through = DATE '2026-12-27',
       last_error_kind = 'auth',
       last_error_status = 401,
       last_error = 'HTTP 401 Unauthorized; check the token'
 WHERE id = 'openai';
RESET ROLE;
COMMIT;
