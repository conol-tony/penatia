BEGIN;
SET ROLE penatia_insights_owner;
INSERT INTO activity.event (source, external_id, kind, entity, occurred_at, title, url, attrs, fetched_at)
VALUES (
    'github',
    'pr:F9001',
    'pull_request',
    'fixture/penatia',
    TIMESTAMPTZ '2026-12-21T10:00:00Z',
    'Fixture PR 9001',
    'https://github.com/fixture/penatia/pull/9001',
    '{"closed_at":null,"merged_at":"2026-12-22T15:00:00Z","number":9001,"opened_at":"2026-12-21T10:00:00Z","reviewed":true,"state":"merged"}'::jsonb,
    TIMESTAMPTZ '2026-12-28T01:05:00Z'
);
RESET ROLE;
COMMIT;
