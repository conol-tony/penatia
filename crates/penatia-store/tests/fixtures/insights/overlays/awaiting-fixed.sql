BEGIN;
SET ROLE penatia_insights_owner;
ALTER TABLE activity.observation DISABLE TRIGGER observation_fixed_immutable;
DELETE FROM activity.observation WHERE source = 'fixed';
ALTER TABLE activity.observation ENABLE TRIGGER observation_fixed_immutable;
DELETE FROM activity.coverage WHERE source = 'fixed';
UPDATE activity.source
   SET configured = true,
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
 WHERE id = 'fixed';
RESET ROLE;
COMMIT;
