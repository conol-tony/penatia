BEGIN;
SET ROLE penatia_insights_owner;
DELETE FROM wealth.valuation
 WHERE subject = 'px:QQQ' AND day > DATE '2026-12-18';
SELECT wealth.rebuild_snapshots(DATE '2025-12-23', DATE '2026-12-28');
DELETE FROM wealth.snapshot WHERE day IN (DATE '2026-05-29', DATE '2026-05-30', DATE '2026-05-31');
RESET ROLE;
COMMIT;
