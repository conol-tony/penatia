BEGIN;
SET ROLE penatia_insights_owner;
INSERT INTO activity.event (source, external_id, kind, entity, occurred_at, title, url, attrs, fetched_at)
VALUES
(
    'github',
    'run:7399000001',
    'ci_run',
    'fixture/penatia',
    TIMESTAMPTZ '2026-12-27T21:00:00Z',
    'web #49001',
    'https://github.com/fixture/penatia/actions/runs/7399000001',
    '{"conclusion":"timed_out","duration_s":3600,"run_number":49001,"workflow":"web"}'::jsonb,
    TIMESTAMPTZ '2026-12-28T01:05:00Z'
),
(
    'github',
    'run:7399000002',
    'ci_run',
    'fixture/penatia',
    TIMESTAMPTZ '2026-12-27T21:05:00Z',
    'web #49002',
    'https://github.com/fixture/penatia/actions/runs/7399000002',
    '{"conclusion":"skipped","duration_s":0,"run_number":49002,"workflow":"web"}'::jsonb,
    TIMESTAMPTZ '2026-12-28T01:05:00Z'
);
RESET ROLE;
COMMIT;
