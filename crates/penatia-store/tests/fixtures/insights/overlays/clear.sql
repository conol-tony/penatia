BEGIN;
SET ROLE penatia_insights_owner;
UPDATE activity.budget SET amount = 40.00 WHERE scope = 'aws' AND effective_from = DATE '2026-01-01';
UPDATE activity.budget SET amount = 500.00 WHERE scope = 'anthropic' AND effective_from = DATE '2026-01-01';
UPDATE ledger.transaction
   SET category = 'Shopping', category_by = 'manual', version = version + 1, updated_at = TIMESTAMPTZ '2026-12-28T01:12:00Z'
 WHERE flow = 'spend' AND category IS NULL AND status <> 'superseded';
UPDATE ledger.transaction
   SET note = 'Birthday dinner', version = version + 1, updated_at = TIMESTAMPTZ '2026-12-28T01:12:00Z'
 WHERE id = 117;
UPDATE ledger.transaction
   SET status = 'superseded', duplicate_of = NULL, superseded_by = 117, version = version + 1, updated_at = TIMESTAMPTZ '2026-12-28T01:12:00Z'
 WHERE id = 116;
SELECT wealth.set_manual_balance('cpf', DATE '2026-12-28', 52000.00, DATE '2026-12-28', TIMESTAMPTZ '2026-12-28T01:12:00Z');
RESET ROLE;
COMMIT;
