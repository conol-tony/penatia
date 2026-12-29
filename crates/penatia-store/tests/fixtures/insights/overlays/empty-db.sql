BEGIN;
SET ROLE penatia_insights_owner;
DELETE FROM ledger.duplicate_pair;
DELETE FROM ledger.subscription_decision;
UPDATE ledger.transaction SET duplicate_of = NULL, superseded_by = NULL;
DELETE FROM ledger.transaction;
DELETE FROM ledger.import_batch;
DELETE FROM ledger.rule;
DELETE FROM wealth.snapshot;
DELETE FROM wealth.valuation;
DELETE FROM wealth.position;
DELETE FROM wealth.holding;
DELETE FROM wealth.account;
ALTER TABLE activity.observation DISABLE TRIGGER observation_fixed_immutable;
DELETE FROM activity.observation;
ALTER TABLE activity.observation ENABLE TRIGGER observation_fixed_immutable;
DELETE FROM activity.event;
DELETE FROM activity.coverage;
DELETE FROM activity.budget;
ALTER TABLE activity.bill DISABLE TRIGGER bill_version_integrity;
DELETE FROM activity.bill;
ALTER TABLE activity.bill ENABLE TRIGGER bill_version_integrity;
DELETE FROM activity.repo;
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
       last_error = NULL;
RESET ROLE;
COMMIT;
