BEGIN;
SET ROLE penatia_insights_owner;
DELETE FROM ledger.duplicate_pair;
DELETE FROM ledger.subscription_decision;
UPDATE ledger.transaction SET duplicate_of = NULL, superseded_by = NULL;
DELETE FROM ledger.transaction;
DELETE FROM ledger.import_batch;
RESET ROLE;
COMMIT;
