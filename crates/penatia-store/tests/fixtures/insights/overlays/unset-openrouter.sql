BEGIN;
SET ROLE penatia_insights_owner;
DELETE FROM activity.observation WHERE source = 'openrouter';
DELETE FROM activity.coverage WHERE source = 'openrouter';
UPDATE activity.source
   SET configured = false,
       last_attempt_at = NULL,
       last_success_at = NULL,
       last_failure_at = NULL,
       last_incomplete_at = NULL,
       next_attempt_at = NULL,
       data_as_of = NULL,
       covered_through = NULL,
       last_error_kind = NULL,
       last_error_status = NULL,
       last_error = NULL
 WHERE id = 'openrouter';
RESET ROLE;
COMMIT;
