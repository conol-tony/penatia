-- Penatia Insights: roles, schemas (`activity`, `ledger`, `wealth`), tables,
-- seeds, triggers, functions, grants, and default privileges (Contract B).
--
-- Forward-only and idempotent. Must apply with `psql --single-transaction` as
-- a superuser (or a role that is a member of `penatia_insights_owner`).
-- No column has a clock default and no SQL here calls `now()`, `CURRENT_DATE`,
-- or `clock_timestamp()`: every timestamp and local/UTC "today" is passed by
-- the caller.

DO $$
BEGIN
    IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'penatia_insights_owner') THEN
        CREATE ROLE penatia_insights_owner NOLOGIN;
    END IF;
    IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'insights_web') THEN
        CREATE ROLE insights_web NOLOGIN;
    END IF;
    IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'insights_config') THEN
        CREATE ROLE insights_config NOLOGIN;
    END IF;
    IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'insights_collector') THEN
        CREATE ROLE insights_collector NOLOGIN;
    END IF;
END
$$;

ALTER ROLE insights_web SET statement_timeout = '5s';
ALTER ROLE insights_config SET statement_timeout = '30s';
ALTER ROLE insights_collector SET statement_timeout = '30s';
-- The gateway's reads touch few rows, but their estimated cost can pass the JIT
-- threshold; compiling then takes hundreds of times longer than running them.
ALTER ROLE insights_web SET jit = off;

CREATE SCHEMA IF NOT EXISTS activity AUTHORIZATION penatia_insights_owner;
CREATE SCHEMA IF NOT EXISTS ledger AUTHORIZATION penatia_insights_owner;
CREATE SCHEMA IF NOT EXISTS wealth AUTHORIZATION penatia_insights_owner;

REVOKE ALL ON SCHEMA activity, ledger, wealth FROM PUBLIC;

SET ROLE penatia_insights_owner;

-- ============================================================================
-- Schema `activity`
-- ============================================================================

CREATE TABLE IF NOT EXISTS activity.source (
    id                 text PRIMARY KEY,
    name               text NOT NULL,
    kind               text NOT NULL CHECK (kind IN ('activity', 'work', 'fx', 'prices')),
    sort               int NOT NULL,
    configured         boolean NOT NULL DEFAULT false,
    interval_s         int NOT NULL CHECK (interval_s > 0),
    lag_s              int NOT NULL DEFAULT 0 CHECK (lag_s >= 0),
    day_basis          text NOT NULL CHECK (day_basis IN ('utc', 'local')),
    estimated          boolean NOT NULL DEFAULT false,
    note               text,
    cursor             jsonb,
    backfill_cursor    jsonb,
    last_attempt_at    timestamptz,
    last_success_at    timestamptz,
    last_failure_at    timestamptz,
    last_incomplete_at timestamptz,
    next_attempt_at    timestamptz,
    data_as_of         timestamptz,
    covered_through    date CHECK (covered_through BETWEEN DATE '1900-01-01' AND DATE '9999-12-31'),
    last_error_kind    text CHECK (last_error_kind IN ('auth', 'rate_limited', 'network', 'upstream', 'parse')),
    last_error_status  int,
    last_error         text CHECK (char_length(last_error) <= 300)
);

INSERT INTO activity.source (id, name, kind, sort, configured, interval_s, lag_s, day_basis, estimated, note)
VALUES
    ('github',     'GitHub',        'activity', 1, false,  3600,     0, 'utc',   false, NULL),
    ('anthropic',  'Anthropic',     'work',     2, false,  3600, 86400, 'utc',   false, 'Settles in about 4 h, up to 24 h'),
    ('openai',     'OpenAI',        'work',     3, false,  3600,     0, 'utc',   false, 'Daily cost buckets, UTC'),
    ('openrouter', 'OpenRouter',    'work',     4, false, 86400,     0, 'utc',   false, 'Today is pending until the UTC day closes'),
    ('aws',        'AWS',           'work',     5, false, 86400,     0, 'utc',   true,  'Estimated until the month is invoiced'),
    ('fixed',      'Fixed bills',   'work',     6, false, 86400,     0, 'utc',   false, 'Posted on the charge date, from config'),
    ('fx',         'USD / SGD',     'fx',       7, false, 86400,     0, 'local', false, NULL),
    ('yahoo',      'Yahoo Finance', 'prices',   8, false, 86400,     0, 'local', false, NULL),
    ('coingecko',  'CoinGecko',     'prices',   9, false, 86400,     0, 'local', false, NULL)
ON CONFLICT (id) DO NOTHING;

CREATE TABLE IF NOT EXISTS activity.repo (
    id       text PRIMARY KEY,
    name     text NOT NULL,
    slot     smallint CHECK (slot BETWEEN 1 AND 5),
    hidden   boolean NOT NULL DEFAULT false,
    added_at timestamptz NOT NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS activity_repo_slot_uniq
    ON activity.repo (slot) WHERE slot IS NOT NULL;

CREATE TABLE IF NOT EXISTS activity.observation (
    source     text NOT NULL REFERENCES activity.source (id),
    metric     text NOT NULL CHECK (metric IN ('commits', 'additions', 'deletions', 'reviews', 'cost', 'usage', 'level', 'rate')),
    entity     text NOT NULL,
    day        date NOT NULL,
    value      numeric NOT NULL,
    unit       text NOT NULL,
    estimated  boolean NOT NULL DEFAULT false,
    fetched_at timestamptz NOT NULL,
    PRIMARY KEY (source, metric, entity, day),
    CHECK (
        metric = 'cost'
        OR (metric = 'rate' AND value > 0)
        OR (metric NOT IN ('cost', 'rate') AND value >= 0)
    ),
    CHECK (metric <> 'cost' OR (unit = 'USD' AND value = round(value, 2)))
);

CREATE INDEX IF NOT EXISTS activity_observation_metric_day
    ON activity.observation (metric, day);

CREATE INDEX IF NOT EXISTS activity_observation_last_commit
    ON activity.observation (entity, day DESC)
    WHERE source = 'github' AND metric = 'commits' AND value > 0;

-- Since when there is a rate for a day. The collector replaces the rate of a day by
-- deleting and inserting it, so the row itself cannot tell. A replaced rate counts in
-- every report that knew the day's rate; a rate for a day without one counts only from
-- when it came.
CREATE TABLE IF NOT EXISTS activity.rate_day (
    entity      text NOT NULL,
    day         date NOT NULL,
    known_since timestamptz NOT NULL,
    PRIMARY KEY (entity, day)
);

CREATE INDEX IF NOT EXISTS activity_rate_day_known
    ON activity.rate_day (known_since);

CREATE OR REPLACE FUNCTION activity.rate_recorded()
RETURNS trigger
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = activity, pg_temp
AS $$
BEGIN
    INSERT INTO activity.rate_day AS r (entity, day, known_since)
    VALUES (NEW.entity, NEW.day, NEW.fetched_at)
    ON CONFLICT (entity, day) DO UPDATE
        SET known_since = EXCLUDED.known_since
        WHERE r.known_since > EXCLUDED.known_since;
    RETURN NULL;
END;
$$;

CREATE OR REPLACE TRIGGER observation_rate_recorded
    AFTER INSERT OR UPDATE ON activity.observation
    FOR EACH ROW WHEN (NEW.source = 'fx' AND NEW.metric = 'rate')
    EXECUTE FUNCTION activity.rate_recorded();

CREATE OR REPLACE FUNCTION activity.observation_fixed_guard()
RETURNS trigger
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = activity, pg_temp
AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        IF OLD.source = 'fixed' THEN
            RAISE EXCEPTION 'fixed observations cannot be deleted';
        END IF;
        RETURN OLD;
    ELSIF TG_OP = 'UPDATE' THEN
        IF OLD.source = 'fixed' OR NEW.source = 'fixed' THEN
            RAISE EXCEPTION 'fixed observations cannot be updated';
        END IF;
        RETURN NEW;
    END IF;
    RETURN NULL;
END;
$$;

CREATE OR REPLACE TRIGGER observation_fixed_immutable
    BEFORE UPDATE OR DELETE ON activity.observation
    FOR EACH ROW EXECUTE FUNCTION activity.observation_fixed_guard();

CREATE TABLE IF NOT EXISTS activity.coverage (
    source     text NOT NULL REFERENCES activity.source (id),
    day        date NOT NULL,
    state      text NOT NULL CHECK (state IN ('complete', 'partial')),
    reason     text CHECK (reason IN ('open', 'settling', 'pending', 'incomplete')),
    fetched_at timestamptz NOT NULL,
    PRIMARY KEY (source, day),
    CHECK (
        (state = 'partial' AND reason IS NOT NULL)
        OR (state = 'complete' AND reason IS NULL)
    )
);

CREATE OR REPLACE FUNCTION activity.event_link(
    p_source      text,
    p_entity      text,
    p_kind        text,
    p_external_id text,
    p_attrs       jsonb
)
RETURNS text
LANGUAGE plpgsql
IMMUTABLE
AS $$
DECLARE
    seg1 text;
    seg2 text;
    num_text text;
BEGIN
    IF p_source IS DISTINCT FROM 'github' THEN
        RETURN NULL;
    END IF;
    IF p_entity IS NULL OR p_entity !~ '^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$' THEN
        RETURN NULL;
    END IF;
    seg1 := split_part(p_entity, '/', 1);
    seg2 := split_part(p_entity, '/', 2);
    IF seg1 IN ('.', '..') OR seg2 IN ('.', '..') THEN
        RETURN NULL;
    END IF;

    IF p_kind = 'pull_request' THEN
        IF p_external_id IS NULL OR p_external_id NOT LIKE 'pr:%' OR char_length(p_external_id) <= 3 THEN
            RETURN NULL;
        END IF;
        IF p_attrs IS NULL OR jsonb_typeof(p_attrs -> 'number') IS DISTINCT FROM 'number' THEN
            RETURN NULL;
        END IF;
        num_text := p_attrs ->> 'number';
        IF num_text IS NULL OR num_text !~ '^[1-9][0-9]*$' THEN
            RETURN NULL;
        END IF;
        RETURN 'https://github.com/' || p_entity || '/pull/' || num_text;
    ELSIF p_kind = 'ci_run' THEN
        IF p_external_id IS NULL OR p_external_id !~ '^run:[1-9][0-9]*$' THEN
            RETURN NULL;
        END IF;
        RETURN 'https://github.com/' || p_entity || '/actions/runs/' || substring(p_external_id FROM 5);
    END IF;

    RETURN NULL;
END;
$$;

CREATE TABLE IF NOT EXISTS activity.event (
    source      text NOT NULL REFERENCES activity.source (id),
    external_id text NOT NULL,
    kind        text NOT NULL CHECK (kind IN ('pull_request', 'ci_run')),
    entity      text NOT NULL REFERENCES activity.repo (id),
    occurred_at timestamptz NOT NULL,
    title       text,
    url         text,
    attrs       jsonb NOT NULL DEFAULT '{}'::jsonb,
    fetched_at  timestamptz NOT NULL,
    PRIMARY KEY (source, external_id),
    CHECK (url IS NOT DISTINCT FROM activity.event_link(source, entity, kind, external_id, attrs))
);

CREATE INDEX IF NOT EXISTS activity_event_kind_occurred
    ON activity.event (kind, occurred_at DESC);

CREATE INDEX IF NOT EXISTS activity_event_source_kind_occurred
    ON activity.event (source, kind, occurred_at DESC);

CREATE INDEX IF NOT EXISTS activity_event_entity_occurred
    ON activity.event (entity, occurred_at);

-- Pull requests are also found by the date prefix of the instants in `attrs`.
CREATE INDEX IF NOT EXISTS activity_event_pr_opened
    ON activity.event (((attrs->>'opened_at') COLLATE "C"))
    WHERE kind = 'pull_request';

CREATE INDEX IF NOT EXISTS activity_event_pr_merged
    ON activity.event (((attrs->>'merged_at') COLLATE "C"))
    WHERE kind = 'pull_request';

CREATE INDEX IF NOT EXISTS activity_event_pr_closed
    ON activity.event (((attrs->>'closed_at') COLLATE "C"))
    WHERE kind = 'pull_request';

CREATE TABLE IF NOT EXISTS activity.bill (
    id            text NOT NULL,
    starts_on     date NOT NULL CHECK (starts_on BETWEEN DATE '1900-01-01' AND DATE '9999-12-31'),
    name          text NOT NULL,
    amount        numeric(14,2) NOT NULL CHECK (amount > 0),
    ccy           char(3) NOT NULL CHECK (ccy = 'USD'),
    interval      text NOT NULL CHECK (interval IN ('monthly', 'yearly')),
    day_of_month  smallint NOT NULL CHECK (day_of_month BETWEEN 1 AND 31),
    month_of_year smallint CHECK (month_of_year BETWEEN 1 AND 12),
    ends_on       date CHECK (ends_on <= DATE '9999-12-31'),
    PRIMARY KEY (id, starts_on),
    CHECK (
        (interval = 'yearly' AND month_of_year IS NOT NULL)
        OR (interval = 'monthly' AND month_of_year IS NULL)
    ),
    CHECK (ends_on IS NULL OR ends_on >= starts_on)
);

CREATE OR REPLACE FUNCTION activity.bill_due_dates(
    p_starts_on     date,
    p_ends_on       date,
    p_interval      text,
    p_day_of_month  int,
    p_month_of_year int,
    p_from_day      date,
    p_to_day        date
)
RETURNS SETOF date
LANGUAGE plpgsql
IMMUTABLE
AS $$
DECLARE
    eff_from date;
    eff_to   date;
    m        date;
    end_m    date;
    y        int;
    end_y    int;
    last_dom int;
    due      date;
BEGIN
    IF p_starts_on IS NULL OR p_from_day IS NULL OR p_to_day IS NULL THEN
        RETURN;
    END IF;
    IF p_ends_on IS NOT NULL AND p_ends_on < p_starts_on THEN
        RETURN;
    END IF;
    IF p_day_of_month IS NULL OR p_day_of_month < 1 OR p_day_of_month > 31 THEN
        RETURN;
    END IF;

    eff_from := GREATEST(p_starts_on, p_from_day);
    eff_to := CASE WHEN p_ends_on IS NULL THEN p_to_day ELSE LEAST(p_ends_on, p_to_day) END;
    IF eff_from > eff_to THEN
        RETURN;
    END IF;

    IF p_interval = 'monthly' THEN
        m := make_date(EXTRACT(YEAR FROM eff_from)::int, EXTRACT(MONTH FROM eff_from)::int, 1);
        end_m := make_date(EXTRACT(YEAR FROM eff_to)::int, EXTRACT(MONTH FROM eff_to)::int, 1);
        WHILE m <= end_m LOOP
            last_dom := EXTRACT(DAY FROM (m + INTERVAL '1 month - 1 day'))::int;
            due := make_date(
                EXTRACT(YEAR FROM m)::int,
                EXTRACT(MONTH FROM m)::int,
                LEAST(p_day_of_month, last_dom)
            );
            IF due >= eff_from AND due <= eff_to THEN
                RETURN NEXT due;
            END IF;
            m := (m + INTERVAL '1 month')::date;
        END LOOP;
    ELSIF p_interval = 'yearly' THEN
        IF p_month_of_year IS NULL OR p_month_of_year < 1 OR p_month_of_year > 12 THEN
            RETURN;
        END IF;
        y := EXTRACT(YEAR FROM eff_from)::int;
        end_y := EXTRACT(YEAR FROM eff_to)::int;
        WHILE y <= end_y LOOP
            m := make_date(y, p_month_of_year, 1);
            last_dom := EXTRACT(DAY FROM (m + INTERVAL '1 month - 1 day'))::int;
            due := make_date(y, p_month_of_year, LEAST(p_day_of_month, last_dom));
            IF due >= eff_from AND due <= eff_to THEN
                RETURN NEXT due;
            END IF;
            y := y + 1;
        END LOOP;
    END IF;
END;
$$;

CREATE OR REPLACE FUNCTION activity.bill_schedule(
    p_from_day date,
    p_to_day   date
)
RETURNS TABLE (
    bill_id text,
    name    text,
    day     date,
    amount  numeric(14,2)
)
LANGUAGE sql
STABLE
SET search_path = activity, pg_temp
AS $$
    SELECT b.id AS bill_id, b.name, d AS day, b.amount
    FROM activity.bill b
    CROSS JOIN LATERAL activity.bill_due_dates(
        b.starts_on,
        b.ends_on,
        b.interval,
        b.day_of_month::int,
        b.month_of_year::int,
        p_from_day,
        p_to_day
    ) AS d
    ORDER BY d, b.id;
$$;

CREATE OR REPLACE FUNCTION activity.bill_version_guard()
RETURNS trigger
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = activity, pg_temp
AS $$
DECLARE
    last_posted date;
    today_txt   text;
    bill_today  date;
    other       RECORD;
    e_starts    date;
    e_ends      date;
    e_interval  text;
    e_dom       int;
    e_moy       int;
    l_starts    date;
    l_ends      date;
    l_interval  text;
    l_dom       int;
    l_moy       int;
    p_start     date;
    p_end       date;
    e_has       boolean;
    l_has       boolean;
BEGIN
    PERFORM pg_advisory_xact_lock(7310018);

    IF TG_OP = 'DELETE' THEN
        SELECT max(o.day) INTO last_posted
        FROM activity.observation o
        WHERE o.source = 'fixed'
          AND o.metric = 'cost'
          AND o.entity = OLD.id
          AND o.day >= OLD.starts_on
          AND (OLD.ends_on IS NULL OR o.day <= OLD.ends_on);

        IF last_posted IS NOT NULL THEN
            RAISE EXCEPTION 'cannot delete posted bill version for %', OLD.id;
        END IF;

        today_txt := current_setting('penatia.bill_today', true);
        IF today_txt IS NULL OR today_txt = '' THEN
            RAISE EXCEPTION 'deleting a bill version requires penatia.bill_today';
        END IF;
        bill_today := today_txt::date;
        IF OLD.starts_on <= bill_today THEN
            RAISE EXCEPTION 'cannot delete bill version for % that has already started', OLD.id;
        END IF;
        RETURN OLD;
    END IF;

    IF TG_OP = 'UPDATE' THEN
        IF NEW.id IS DISTINCT FROM OLD.id THEN
            RAISE EXCEPTION 'cannot change bill id';
        END IF;

        SELECT max(o.day) INTO last_posted
        FROM activity.observation o
        WHERE o.source = 'fixed'
          AND o.metric = 'cost'
          AND o.entity = OLD.id
          AND o.day >= OLD.starts_on
          AND (OLD.ends_on IS NULL OR o.day <= OLD.ends_on);

        IF last_posted IS NOT NULL THEN
            IF NEW.amount IS DISTINCT FROM OLD.amount
                OR NEW.interval IS DISTINCT FROM OLD.interval
                OR NEW.day_of_month IS DISTINCT FROM OLD.day_of_month
                OR NEW.month_of_year IS DISTINCT FROM OLD.month_of_year
                OR NEW.starts_on IS DISTINCT FROM OLD.starts_on
                OR NEW.ccy IS DISTINCT FROM OLD.ccy
            THEN
                RAISE EXCEPTION 'cannot modify posted bill version for %', OLD.id;
            END IF;
            IF NEW.ends_on IS NOT NULL AND NEW.ends_on < last_posted THEN
                RAISE EXCEPTION 'ends_on cannot precede last posted charge for %', OLD.id;
            END IF;
        END IF;
    END IF;

    FOR other IN
        SELECT b.starts_on, b.ends_on, b.interval, b.day_of_month, b.month_of_year
        FROM activity.bill b
        WHERE b.id = NEW.id
          AND (
              (TG_OP = 'INSERT' AND b.starts_on <> NEW.starts_on)
              OR (TG_OP = 'UPDATE' AND b.starts_on <> OLD.starts_on)
          )
    LOOP
        IF other.interval <> NEW.interval THEN
            RAISE EXCEPTION 'cannot change interval for bill %', NEW.id;
        END IF;

        IF (NEW.ends_on IS NULL OR other.starts_on <= NEW.ends_on)
           AND (other.ends_on IS NULL OR NEW.starts_on <= other.ends_on)
        THEN
            RAISE EXCEPTION 'overlapping bill versions for %', NEW.id;
        END IF;

        -- Since the ranges do not overlap, order them earlier/later and check
        -- whether both produce a due date in the boundary period.
        IF NEW.starts_on < other.starts_on THEN
            e_starts   := NEW.starts_on;
            e_ends     := NEW.ends_on;
            e_interval := NEW.interval;
            e_dom      := NEW.day_of_month::int;
            e_moy      := NEW.month_of_year::int;
            l_starts   := other.starts_on;
            l_ends     := other.ends_on;
            l_interval := other.interval;
            l_dom      := other.day_of_month::int;
            l_moy      := other.month_of_year::int;
        ELSE
            e_starts   := other.starts_on;
            e_ends     := other.ends_on;
            e_interval := other.interval;
            e_dom      := other.day_of_month::int;
            e_moy      := other.month_of_year::int;
            l_starts   := NEW.starts_on;
            l_ends     := NEW.ends_on;
            l_interval := NEW.interval;
            l_dom      := NEW.day_of_month::int;
            l_moy      := NEW.month_of_year::int;
        END IF;

        IF e_interval = 'monthly'
           AND EXTRACT(YEAR FROM e_ends)::int = EXTRACT(YEAR FROM l_starts)::int
           AND EXTRACT(MONTH FROM e_ends)::int = EXTRACT(MONTH FROM l_starts)::int
        THEN
            p_start := make_date(EXTRACT(YEAR FROM e_ends)::int, EXTRACT(MONTH FROM e_ends)::int, 1);
            p_end := (p_start + INTERVAL '1 month - 1 day')::date;
            SELECT EXISTS (
                SELECT 1 FROM activity.bill_due_dates(e_starts, e_ends, e_interval, e_dom, e_moy, p_start, p_end)
            ) INTO e_has;
            SELECT EXISTS (
                SELECT 1 FROM activity.bill_due_dates(l_starts, l_ends, l_interval, l_dom, l_moy, p_start, p_end)
            ) INTO l_has;
            IF e_has AND l_has THEN
                RAISE EXCEPTION 'two bill versions due in the same month for %', NEW.id;
            END IF;
        ELSIF e_interval = 'yearly'
           AND EXTRACT(YEAR FROM e_ends)::int = EXTRACT(YEAR FROM l_starts)::int
        THEN
            p_start := make_date(EXTRACT(YEAR FROM e_ends)::int, 1, 1);
            p_end := make_date(EXTRACT(YEAR FROM e_ends)::int, 12, 31);
            SELECT EXISTS (
                SELECT 1 FROM activity.bill_due_dates(e_starts, e_ends, e_interval, e_dom, e_moy, p_start, p_end)
            ) INTO e_has;
            SELECT EXISTS (
                SELECT 1 FROM activity.bill_due_dates(l_starts, l_ends, l_interval, l_dom, l_moy, p_start, p_end)
            ) INTO l_has;
            IF e_has AND l_has THEN
                RAISE EXCEPTION 'two bill versions due in the same year for %', NEW.id;
            END IF;
        END IF;
    END LOOP;

    RETURN NEW;
END;
$$;

CREATE OR REPLACE TRIGGER bill_version_integrity
    BEFORE INSERT OR UPDATE OR DELETE ON activity.bill
    FOR EACH ROW EXECUTE FUNCTION activity.bill_version_guard();

CREATE TABLE IF NOT EXISTS activity.budget (
    scope          text NOT NULL CHECK (scope IN ('personal', 'anthropic', 'openai', 'openrouter', 'aws', 'fixed')),
    effective_from date NOT NULL CHECK (EXTRACT(DAY FROM effective_from) = 1),
    amount         numeric(14,2) CHECK (amount IS NULL OR amount > 0),
    ccy            char(3) NOT NULL,
    PRIMARY KEY (scope, effective_from),
    CHECK (
        (scope = 'personal' AND ccy = 'SGD')
        OR (scope <> 'personal' AND ccy = 'USD')
    )
);

CREATE TABLE IF NOT EXISTS activity.setting (
    key   text PRIMARY KEY,
    value text NOT NULL
);

INSERT INTO activity.setting (key, value)
VALUES
    ('local_utc_offset_minutes', '480'),
    ('base_ccy', 'SGD'),
    ('work_ccy', 'USD')
ON CONFLICT (key) DO NOTHING;

-- ============================================================================
-- Schema `ledger`
-- ============================================================================

CREATE TABLE IF NOT EXISTS ledger.state (
    id          boolean PRIMARY KEY DEFAULT true CHECK (id),
    -- The prepared evidence below covers the rows booked up to this day. Every
    -- ledger write moves it to its own today, so a row booked ahead costs nothing
    -- until its day has come.
    prepared_to date NOT NULL DEFAULT 'infinity'
);

INSERT INTO ledger.state (id) VALUES (true) ON CONFLICT (id) DO NOTHING;

CREATE TABLE IF NOT EXISTS ledger.category (
    name text PRIMARY KEY,
    sort int NOT NULL
);

INSERT INTO ledger.category (name, sort)
VALUES
    ('Groceries',     1),
    ('Dining',        2),
    ('Transport',     3),
    ('Utilities',     4),
    ('Subscriptions', 5),
    ('Health',        6),
    ('Shopping',      7),
    ('Travel',        8)
ON CONFLICT (name) DO NOTHING;

CREATE TABLE IF NOT EXISTS ledger.import_batch (
    id             bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    account        text NOT NULL,
    file_sha256    bytea NOT NULL CHECK (octet_length(file_sha256) = 32),
    parser         text NOT NULL,
    file_name      text NOT NULL CHECK (char_length(file_name) <= 120),
    period_from    date CHECK (period_from BETWEEN DATE '1900-01-01' AND DATE '9999-12-31'),
    period_to      date CHECK (period_to BETWEEN DATE '1900-01-01' AND DATE '9999-12-31'),
    rows_from      date,
    rows_to        date,
    rows_new       int NOT NULL CHECK (rows_new >= 0),
    rows_duplicate int NOT NULL CHECK (rows_duplicate >= 0),
    rows_rejected  int NOT NULL CHECK (rows_rejected >= 0),
    imported_at    timestamptz NOT NULL,
    UNIQUE (account, file_sha256),
    CHECK (
        (period_from IS NULL AND period_to IS NULL)
        OR (period_from IS NOT NULL AND period_to IS NOT NULL AND period_to >= period_from)
    )
);

CREATE INDEX IF NOT EXISTS ledger_import_batch_period_to
    ON ledger.import_batch (period_to);

CREATE INDEX IF NOT EXISTS ledger_import_batch_period_from
    ON ledger.import_batch (period_from);

CREATE INDEX IF NOT EXISTS ledger_import_batch_imported_at
    ON ledger.import_batch (imported_at);

CREATE INDEX IF NOT EXISTS ledger_import_batch_account_imported
    ON ledger.import_batch (account, imported_at);

CREATE TABLE IF NOT EXISTS ledger.rule (
    id          bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    priority    int NOT NULL,
    match_type  text NOT NULL CHECK (match_type IN ('contains', 'exact')),
    pattern     text NOT NULL,
    pattern_key text GENERATED ALWAYS AS (upper(pattern)) STORED,
    category    text REFERENCES ledger.category (name),
    flow        text CHECK (flow IN ('income', 'transfer', 'work')),
    enabled     boolean NOT NULL DEFAULT true,
    created_at  timestamptz NOT NULL,
    CHECK ((category IS NOT NULL) <> (flow IS NOT NULL)),
    UNIQUE (match_type, pattern_key)
);

CREATE TABLE IF NOT EXISTS ledger.transaction (
    id                    bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    version               int NOT NULL DEFAULT 1 CHECK (version >= 1),
    account               text NOT NULL,
    booked_on             date NOT NULL CHECK (booked_on BETWEEN DATE '1900-01-01' AND DATE '9999-12-31'),
    amount                numeric(14,2) NOT NULL CHECK (amount <> 0),
    ccy                   char(3) NOT NULL DEFAULT 'SGD' CHECK (ccy = 'SGD'),
    description           text NOT NULL,
    reference             text NOT NULL DEFAULT '',
    -- These two are in many indexes. Comparing bytes instead of words of a language
    -- halves the time a large import takes.
    merchant              text COLLATE "C" NOT NULL,
    category              text REFERENCES ledger.category (name),
    category_by           text CHECK (category_by IN ('rule', 'manual', 'bank')),
    rule_id               bigint REFERENCES ledger.rule (id) ON DELETE SET NULL,
    flow                  text NOT NULL DEFAULT 'spend' CHECK (flow IN ('spend', 'income', 'transfer', 'work')),
    origin                text NOT NULL CHECK (origin IN ('csv', 'manual')),
    status                text NOT NULL DEFAULT 'posted' CHECK (status IN ('provisional', 'posted', 'superseded')),
    duplicate_of          bigint REFERENCES ledger.transaction (id),
    superseded_by         bigint REFERENCES ledger.transaction (id),
    fingerprint           text COLLATE "C" NOT NULL UNIQUE,
    client_request_sha256 bytea CHECK (client_request_sha256 IS NULL OR octet_length(client_request_sha256) = 32),
    batch_id              bigint REFERENCES ledger.import_batch (id),
    note                  text NOT NULL DEFAULT '' CHECK (char_length(note) <= 500),
    created_at            timestamptz NOT NULL,
    updated_at            timestamptz NOT NULL,
    CHECK (category IS NULL OR flow = 'spend'),
    CHECK (flow <> 'income' OR amount > 0),
    CHECK (flow <> 'work' OR amount < 0)
);

CREATE INDEX IF NOT EXISTS ledger_transaction_booked_on
    ON ledger.transaction (booked_on DESC);

-- Reports leave out rows recorded after the instant they are made for.
CREATE INDEX IF NOT EXISTS ledger_transaction_created
    ON ledger.transaction (created_at);

CREATE INDEX IF NOT EXISTS ledger_transaction_account_created
    ON ledger.transaction (account, created_at);

-- Reads list months and accounts by stepping through these indexes from one
-- distinct value to the next.
CREATE INDEX IF NOT EXISTS ledger_transaction_live_booked
    ON ledger.transaction (booked_on DESC)
    WHERE status <> 'superseded';

CREATE INDEX IF NOT EXISTS ledger_transaction_bank_booked
    ON ledger.transaction (account, booked_on DESC)
    WHERE origin = 'csv' AND status <> 'superseded';

-- Entries that a bank row was paired with or has replaced.
CREATE INDEX IF NOT EXISTS ledger_transaction_linked_booked
    ON ledger.transaction (booked_on)
    WHERE duplicate_of IS NOT NULL OR superseded_by IS NOT NULL;

CREATE INDEX IF NOT EXISTS ledger_transaction_merchant_booked
    ON ledger.transaction (merchant, booked_on DESC, id DESC)
    WHERE status <> 'superseded';

CREATE INDEX IF NOT EXISTS ledger_transaction_spend_merchant_booked
    ON ledger.transaction (merchant, booked_on DESC, id DESC)
    INCLUDE (origin)
    WHERE status <> 'superseded' AND flow = 'spend';

CREATE INDEX IF NOT EXISTS ledger_transaction_charge_booked
    ON ledger.transaction (merchant, booked_on DESC, id DESC)
    INCLUDE (amount, category, origin)
    WHERE status <> 'superseded' AND flow = 'spend'
      AND duplicate_of IS NULL AND amount < 0;

CREATE INDEX IF NOT EXISTS ledger_transaction_category_booked
    ON ledger.transaction (category, booked_on);

-- Duplicate matching looks rows up by exact amount within a few days.
CREATE INDEX IF NOT EXISTS ledger_transaction_duplicate_lookup
    ON ledger.transaction (account, amount, booked_on);

-- A bank row has at most one pending duplicate (Contract §2.3).
CREATE UNIQUE INDEX IF NOT EXISTS ledger_transaction_duplicate_of_uniq
    ON ledger.transaction (duplicate_of) WHERE duplicate_of IS NOT NULL;

CREATE INDEX IF NOT EXISTS ledger_transaction_superseded_by
    ON ledger.transaction (superseded_by) WHERE superseded_by IS NOT NULL;

-- What a categorisation rule can apply to, by merchant.
CREATE INDEX IF NOT EXISTS ledger_transaction_waiting_merchant
    ON ledger.transaction (merchant, booked_on DESC, id DESC)
    WHERE status <> 'superseded' AND duplicate_of IS NULL
      AND flow = 'spend' AND category IS NULL;

CREATE TABLE IF NOT EXISTS ledger.duplicate_pair (
    manual_id  bigint NOT NULL REFERENCES ledger.transaction (id),
    bank_id    bigint NOT NULL REFERENCES ledger.transaction (id),
    decided_at timestamptz NOT NULL,
    PRIMARY KEY (manual_id, bank_id)
);

CREATE TABLE IF NOT EXISTS ledger.subscription_decision (
    merchant_key text COLLATE "C" PRIMARY KEY,
    decision     text NOT NULL CHECK (decision IN ('confirmed', 'dismissed')),
    decided_at   timestamptz NOT NULL
);

-- A report names the last decision, and the confirmed merchants by
-- `ledger_merchant_confirmed`.
CREATE INDEX IF NOT EXISTS ledger_subscription_decision_newest
    ON ledger.subscription_decision (decided_at DESC, merchant_key DESC);

-- Prepared evidence, so that a report does not read the whole ledger again. It
-- holds nothing that the rows above do not say, and leaves out the rows booked after
-- `ledger.state.prepared_to`. Two parts:
--
-- * `month_review` counts what waits for review; the triggers below keep it.
-- * `merchant`, `merchant_run`, `regular_merchant` and `month_coverage` are judged
--   by the gateway, which alone knows the merchant key and the coverage rules. The triggers only
--   queue what a change touches. A ledger write judges the queue under the
--   ledger lock; a read judges what is still queued itself and never waits.
CREATE TABLE IF NOT EXISTS ledger.month_review (
    month         date PRIMARY KEY CHECK (extract(day FROM month) = 1),
    uncategorised int NOT NULL CHECK (uncategorised >= 0),
    duplicates    int NOT NULL CHECK (duplicates >= 0)
);

-- Every spelling, its merchant key and its newest live spend row.
CREATE TABLE IF NOT EXISTS ledger.merchant (
    merchant        text COLLATE "C" PRIMARY KEY,
    merchant_key    text COLLATE "C" NOT NULL,
    last_spend_on   date,
    last_spend_id   bigint,
    -- The first charge, and whether the owner confirmed the key as a subscription;
    -- a trigger keeps `confirmed`.
    first_charge_on date,
    confirmed       boolean NOT NULL,
    -- Whether a row of this spelling waits for a category. A trigger keeps it.
    waiting         boolean NOT NULL,
    -- Every one, two and three characters in a row of the upper-cased spelling, as
    -- numbers. A text contains a pattern only if it has all of the pattern's.
    grams           bigint[] NOT NULL,
    CHECK ((last_spend_on IS NULL) = (last_spend_id IS NULL))
);

CREATE INDEX IF NOT EXISTS ledger_merchant_key
    ON ledger.merchant (merchant_key);

CREATE INDEX IF NOT EXISTS ledger_merchant_last_spend
    ON ledger.merchant (last_spend_on DESC, last_spend_id DESC)
    WHERE last_spend_on IS NOT NULL;

CREATE INDEX IF NOT EXISTS ledger_merchant_confirmed
    ON ledger.merchant (first_charge_on)
    WHERE confirmed AND first_charge_on IS NOT NULL;

-- The preview of a rule finds the spellings that contain its pattern here.
CREATE INDEX IF NOT EXISTS ledger_merchant_waiting_grams
    ON ledger.merchant USING gin (grams) WITH (gin_pending_list_limit = 256)
    WHERE waiting;

-- One row per month in which a merchant key was charged, as it was the month
-- before. `amount` and the days are set when a run of three qualifying charges
-- (Contract §2.3 Personal) ends in that month.
CREATE TABLE IF NOT EXISTS ledger.merchant_run (
    merchant_key text COLLATE "C" NOT NULL,
    month        date NOT NULL CHECK (extract(day FROM month) = 1),
    merchant     text,
    amount       numeric(14,2),
    first_on     date,
    second_on    date,
    third_on     date,
    PRIMARY KEY (merchant_key, month),
    CHECK (num_nulls(merchant, amount, first_on, second_on, third_on) IN (0, 5))
);

CREATE INDEX IF NOT EXISTS ledger_merchant_run_complete
    ON ledger.merchant_run (merchant_key, month)
    WHERE amount IS NOT NULL;

-- In which months a merchant key is listed as a subscription (it was charged in
-- consecutive months, and its newest charge is in the category Subscriptions), and
-- in which it can be offered as one (it had a complete run, and its newest charge is
-- in another category). `node` stands for a block of 1, 2, 4 … 131072 months, counted
-- like the nodes of a binary tree over the months from January 1900 on. Every month
-- lies in 18 blocks, one of each size, so a report for any month finds its merchants
-- in key order with one step per block and never steps over the others.
CREATE TABLE IF NOT EXISTS ledger.regular_merchant (
    merchant_key text COLLATE "C" NOT NULL,
    node         int NOT NULL CHECK (node BETWEEN 1 AND 262143),
    -- Listed in these months, or else offered.
    subscription boolean NOT NULL,
    -- Whether the owner has decided; a trigger keeps it.
    decided      boolean NOT NULL,
    PRIMARY KEY (merchant_key, node)
);

CREATE INDEX IF NOT EXISTS ledger_regular_merchant_undecided
    ON ledger.regular_merchant (node, subscription, merchant_key)
    WHERE NOT decided;

-- The last verified day of every month that has one.
CREATE TABLE IF NOT EXISTS ledger.month_coverage (
    month       date PRIMARY KEY CHECK (extract(day FROM month) = 1),
    verified_to date NOT NULL
);

CREATE TABLE IF NOT EXISTS ledger.merchant_queue (
    merchant text COLLATE "C" NOT NULL,
    month    date NOT NULL,
    PRIMARY KEY (merchant, month)
);

CREATE TABLE IF NOT EXISTS ledger.month_queue (
    month date PRIMARY KEY
);

CREATE OR REPLACE FUNCTION ledger.transaction_changed()
RETURNS trigger
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ledger, pg_temp
-- A plan made while a table was small must not read the whole of it later.
SET enable_seqscan = off
AS $$
DECLARE
    covered date;
BEGIN
    -- The day must not move before this change is committed: whoever moves it
    -- judges the rows between the old and the new day as it finds them.
    SELECT prepared_to INTO covered FROM ledger.state FOR SHARE;

    IF TG_OP <> 'INSERT' THEN
        UPDATE ledger.month_review r
        SET uncategorised = r.uncategorised - gone.uncategorised,
            duplicates = r.duplicates - gone.duplicates
        FROM (
            SELECT date_trunc('month', booked_on::timestamp)::date AS month,
                   count(*) FILTER (WHERE duplicate_of IS NULL) AS uncategorised,
                   count(*) FILTER (WHERE duplicate_of IS NOT NULL) AS duplicates
            FROM old_rows
            WHERE status <> 'superseded' AND booked_on <= covered
              AND (duplicate_of IS NOT NULL OR (flow = 'spend' AND category IS NULL))
            GROUP BY 1
        ) gone
        WHERE r.month = gone.month;
    END IF;

    IF TG_OP <> 'DELETE' THEN
        INSERT INTO ledger.month_review AS r (month, uncategorised, duplicates)
        SELECT date_trunc('month', booked_on::timestamp)::date,
               count(*) FILTER (WHERE duplicate_of IS NULL),
               count(*) FILTER (WHERE duplicate_of IS NOT NULL)
        FROM new_rows
        WHERE status <> 'superseded' AND booked_on <= covered
          AND (duplicate_of IS NOT NULL OR (flow = 'spend' AND category IS NULL))
        GROUP BY 1
        ON CONFLICT (month) DO UPDATE
            SET uncategorised = r.uncategorised + EXCLUDED.uncategorised,
                duplicates = r.duplicates + EXCLUDED.duplicates;
    END IF;

    IF TG_OP <> 'INSERT' THEN
        DELETE FROM ledger.month_review WHERE uncategorised = 0 AND duplicates = 0;
    END IF;

    IF TG_OP = 'INSERT' THEN
        INSERT INTO ledger.merchant_queue (merchant, month)
        SELECT DISTINCT merchant, date_trunc('month', booked_on::timestamp)::date
        FROM new_rows
        WHERE booked_on <= covered
        ON CONFLICT DO NOTHING;

        INSERT INTO ledger.month_queue (month)
        SELECT DISTINCT date_trunc('month', booked_on::timestamp)::date
        FROM new_rows
        WHERE origin = 'csv' AND booked_on <= covered
        ON CONFLICT DO NOTHING;
    ELSIF TG_OP = 'DELETE' THEN
        INSERT INTO ledger.merchant_queue (merchant, month)
        SELECT DISTINCT merchant, date_trunc('month', booked_on::timestamp)::date
        FROM old_rows
        WHERE booked_on <= covered
        ON CONFLICT DO NOTHING;

        INSERT INTO ledger.month_queue (month)
        SELECT DISTINCT date_trunc('month', booked_on::timestamp)::date
        FROM old_rows
        WHERE origin = 'csv' AND booked_on <= covered
        ON CONFLICT DO NOTHING;
    ELSE
        -- The rows before and after are compared as sets, never joined: a session keeps
        -- the plans it made for its first update, and a join planned for one row takes
        -- the square of the time for thousands. Each part gives what is gone and what
        -- is new.

        -- A note changes no evidence, and a category only if it is Subscriptions.
        INSERT INTO ledger.merchant_queue (merchant, month)
        SELECT DISTINCT merchant, date_trunc('month', booked_on::timestamp)::date
        FROM (
            (SELECT id, merchant, booked_on, amount, flow, status, duplicate_of,
                    category IS NOT DISTINCT FROM 'Subscriptions' FROM old_rows
             EXCEPT
             SELECT id, merchant, booked_on, amount, flow, status, duplicate_of,
                    category IS NOT DISTINCT FROM 'Subscriptions' FROM new_rows)
            UNION ALL
            (SELECT id, merchant, booked_on, amount, flow, status, duplicate_of,
                    category IS NOT DISTINCT FROM 'Subscriptions' FROM new_rows
             EXCEPT
             SELECT id, merchant, booked_on, amount, flow, status, duplicate_of,
                    category IS NOT DISTINCT FROM 'Subscriptions' FROM old_rows)
        ) side
        WHERE booked_on <= covered
        ON CONFLICT DO NOTHING;

        -- What else a category changes: whether the merchant still waits for one.
        UPDATE ledger.merchant m
        SET waiting = NOT m.waiting
        WHERE m.merchant = ANY (ARRAY(
                SELECT DISTINCT merchant
                FROM (
                    SELECT id, merchant, category IS NULL FROM new_rows
                    EXCEPT
                    SELECT id, merchant, category IS NULL FROM old_rows
                ) changed))
          AND m.waiting <> EXISTS (
                SELECT 1 FROM ledger.transaction t
                WHERE t.merchant = m.merchant AND t.booked_on <= covered
                  AND t.status <> 'superseded' AND t.duplicate_of IS NULL
                  AND t.flow = 'spend' AND t.category IS NULL);

        INSERT INTO ledger.month_queue (month)
        SELECT DISTINCT date_trunc('month', booked_on::timestamp)::date
        FROM (
            (SELECT id, account, booked_on, origin, status FROM old_rows
             EXCEPT
             SELECT id, account, booked_on, origin, status FROM new_rows)
            UNION ALL
            (SELECT id, account, booked_on, origin, status FROM new_rows
             EXCEPT
             SELECT id, account, booked_on, origin, status FROM old_rows)
        ) side
        WHERE origin = 'csv' AND booked_on <= covered
        ON CONFLICT DO NOTHING;
    END IF;
    RETURN NULL;
END;
$$;

CREATE OR REPLACE TRIGGER ledger_transaction_inserted
    AFTER INSERT ON ledger.transaction
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION ledger.transaction_changed();

CREATE OR REPLACE TRIGGER ledger_transaction_updated
    AFTER UPDATE ON ledger.transaction
    REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION ledger.transaction_changed();

CREATE OR REPLACE TRIGGER ledger_transaction_deleted
    AFTER DELETE ON ledger.transaction
    REFERENCING OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION ledger.transaction_changed();

-- A new day: count and queue the rows whose day has come. If the day moves back,
-- take out those that lie ahead again.
CREATE OR REPLACE FUNCTION ledger.prepared_day_changed()
RETURNS trigger
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ledger, pg_temp
AS $$
DECLARE
    after_day date := least(OLD.prepared_to, NEW.prepared_to);
    up_to     date := greatest(OLD.prepared_to, NEW.prepared_to);
BEGIN
    IF NEW.prepared_to > OLD.prepared_to THEN
        INSERT INTO ledger.month_review AS r (month, uncategorised, duplicates)
        SELECT date_trunc('month', booked_on::timestamp)::date,
               count(*) FILTER (WHERE duplicate_of IS NULL),
               count(*) FILTER (WHERE duplicate_of IS NOT NULL)
        FROM ledger.transaction
        WHERE booked_on > after_day AND booked_on <= up_to
          AND status <> 'superseded'
          AND (duplicate_of IS NOT NULL OR (flow = 'spend' AND category IS NULL))
        GROUP BY 1
        ON CONFLICT (month) DO UPDATE
            SET uncategorised = r.uncategorised + EXCLUDED.uncategorised,
                duplicates = r.duplicates + EXCLUDED.duplicates;
    ELSE
        UPDATE ledger.month_review r
        SET uncategorised = r.uncategorised - ahead.uncategorised,
            duplicates = r.duplicates - ahead.duplicates
        FROM (
            SELECT date_trunc('month', booked_on::timestamp)::date AS month,
                   count(*) FILTER (WHERE duplicate_of IS NULL) AS uncategorised,
                   count(*) FILTER (WHERE duplicate_of IS NOT NULL) AS duplicates
            FROM ledger.transaction
            WHERE booked_on > after_day AND booked_on <= up_to
              AND status <> 'superseded'
              AND (duplicate_of IS NOT NULL OR (flow = 'spend' AND category IS NULL))
            GROUP BY 1
        ) ahead
        WHERE r.month = ahead.month;
        DELETE FROM ledger.month_review WHERE uncategorised = 0 AND duplicates = 0;
    END IF;

    INSERT INTO ledger.merchant_queue (merchant, month)
    SELECT DISTINCT merchant, date_trunc('month', booked_on::timestamp)::date
    FROM ledger.transaction
    WHERE booked_on > after_day AND booked_on <= up_to
    ON CONFLICT DO NOTHING;

    INSERT INTO ledger.month_queue (month)
    SELECT DISTINCT date_trunc('month', booked_on::timestamp)::date
    FROM ledger.transaction
    WHERE booked_on > after_day AND booked_on <= up_to AND origin = 'csv'
    ON CONFLICT DO NOTHING;
    RETURN NULL;
END;
$$;

CREATE OR REPLACE TRIGGER ledger_state_prepared_day_changed
    AFTER UPDATE OF prepared_to ON ledger.state
    FOR EACH ROW WHEN (OLD.prepared_to <> NEW.prepared_to)
    EXECUTE FUNCTION ledger.prepared_day_changed();

-- A verified period decides its own months, and which accounts contribute to the
-- month after it.
CREATE OR REPLACE FUNCTION ledger.import_batch_changed()
RETURNS trigger
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ledger, pg_temp
AS $$
DECLARE
    batch ledger.import_batch;
BEGIN
    FOREACH batch IN ARRAY
        CASE TG_OP
            WHEN 'INSERT' THEN ARRAY[NEW]
            WHEN 'DELETE' THEN ARRAY[OLD]
            ELSE ARRAY[OLD, NEW]
        END
    LOOP
        INSERT INTO ledger.month_queue (month)
        SELECT m::date
        FROM generate_series(
            date_trunc('month', batch.period_from::timestamp),
            date_trunc('month', batch.period_to::timestamp) + INTERVAL '1 month',
            INTERVAL '1 month'
        ) m
        ON CONFLICT DO NOTHING;
    END LOOP;
    RETURN NULL;
END;
$$;

CREATE OR REPLACE TRIGGER ledger_import_batch_changed
    AFTER INSERT OR UPDATE OR DELETE ON ledger.import_batch
    FOR EACH ROW EXECUTE FUNCTION ledger.import_batch_changed();

CREATE OR REPLACE FUNCTION ledger.subscription_decision_changed()
RETURNS trigger
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = ledger, pg_temp
AS $$
DECLARE
    changed text;
    now_decided boolean;
    now_confirmed boolean;
BEGIN
    -- One key at a time, so that each is looked up and no table is read in full.
    FOR changed IN
        SELECT DISTINCT k FROM unnest(ARRAY[OLD.merchant_key, NEW.merchant_key]) AS k
        WHERE k IS NOT NULL
    LOOP
        now_decided := EXISTS (
            SELECT 1 FROM ledger.subscription_decision d WHERE d.merchant_key = changed);
        UPDATE ledger.regular_merchant r
        SET decided = now_decided
        WHERE r.merchant_key = changed AND r.decided <> now_decided;
        now_confirmed := EXISTS (
            SELECT 1 FROM ledger.subscription_decision d
            WHERE d.merchant_key = changed AND d.decision = 'confirmed');
        UPDATE ledger.merchant m
        SET confirmed = now_confirmed
        WHERE m.merchant_key = changed AND m.confirmed <> now_confirmed;
    END LOOP;
    RETURN NULL;
END;
$$;

CREATE OR REPLACE TRIGGER ledger_subscription_decision_changed
    AFTER INSERT OR UPDATE OR DELETE ON ledger.subscription_decision
    FOR EACH ROW EXECUTE FUNCTION ledger.subscription_decision_changed();

-- TRUNCATE runs none of the triggers above, so the evidence would be wrong.
CREATE OR REPLACE FUNCTION ledger.refuse_truncate()
RETURNS trigger
LANGUAGE plpgsql
SET search_path = ledger, pg_temp
AS $$
BEGIN
    RAISE EXCEPTION 'invalid: delete ledger rows instead of truncating the table' USING ERRCODE = '22023';
END;
$$;

CREATE OR REPLACE TRIGGER ledger_transaction_truncated
    BEFORE TRUNCATE ON ledger.transaction
    FOR EACH STATEMENT EXECUTE FUNCTION ledger.refuse_truncate();

CREATE OR REPLACE TRIGGER ledger_import_batch_truncated
    BEFORE TRUNCATE ON ledger.import_batch
    FOR EACH STATEMENT EXECUTE FUNCTION ledger.refuse_truncate();

CREATE OR REPLACE TRIGGER ledger_subscription_decision_truncated
    BEFORE TRUNCATE ON ledger.subscription_decision
    FOR EACH STATEMENT EXECUTE FUNCTION ledger.refuse_truncate();

-- ============================================================================
-- Schema `wealth`
-- ============================================================================

CREATE TABLE IF NOT EXISTS wealth.account (
    id   text PRIMARY KEY,
    name text NOT NULL,
    sort int NOT NULL
);

CREATE TABLE IF NOT EXISTS wealth.holding (
    id           text PRIMARY KEY,
    account_id   text NOT NULL REFERENCES wealth.account (id),
    name         text NOT NULL,
    class        text NOT NULL CHECK (class IN ('cash', 'equities', 'crypto', 'cpf', 'property', 'other')),
    ccy          char(3) NOT NULL CHECK (ccy IN ('SGD', 'USD')),
    liquid       boolean NOT NULL,
    kind         text NOT NULL CHECK (kind IN ('manual', 'market')),
    symbol       text,
    price_source text CHECK (price_source IN ('yahoo', 'coingecko', 'manual')),
    sort         int NOT NULL,
    opened_on    date NOT NULL CHECK (opened_on BETWEEN DATE '1900-01-01' AND DATE '9999-12-31'),
    closed_on    date CHECK (closed_on <= DATE '9999-12-31'),
    CHECK (
        (kind = 'market' AND symbol IS NOT NULL AND price_source IS NOT NULL)
        OR (kind = 'manual' AND symbol IS NULL AND price_source IS NULL)
    ),
    CHECK (closed_on IS NULL OR closed_on > opened_on)
);

CREATE TABLE IF NOT EXISTS wealth.position (
    holding_id text NOT NULL REFERENCES wealth.holding (id),
    as_of      date NOT NULL,
    quantity   numeric NOT NULL CHECK (quantity >= 0),
    cost_total numeric(14,2),
    PRIMARY KEY (holding_id, as_of)
);

CREATE OR REPLACE FUNCTION wealth.position_kind_guard()
RETURNS trigger
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = wealth, activity, pg_temp
AS $$
BEGIN
    -- The share lock waits for, and holds off, a concurrent change of `kind`
    -- (see wealth.holding_kind_guard).
    PERFORM 1
    FROM wealth.holding h
    WHERE h.id = NEW.holding_id
      AND h.kind = 'market'
    FOR SHARE;

    IF NOT FOUND THEN
        RAISE EXCEPTION 'invalid: positions apply only to market holdings' USING ERRCODE = '22023';
    END IF;
    RETURN NEW;
END;
$$;

CREATE OR REPLACE TRIGGER wealth_position_kind
    BEFORE INSERT OR UPDATE ON wealth.position
    FOR EACH ROW EXECUTE FUNCTION wealth.position_kind_guard();

-- The other direction: a holding with positions stays a market holding. The
-- update already holds the row lock that wealth.position_kind_guard waits for.
CREATE OR REPLACE FUNCTION wealth.holding_kind_guard()
RETURNS trigger
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = wealth, activity, pg_temp
AS $$
BEGIN
    IF NEW.kind <> 'market' AND EXISTS (
        SELECT 1
        FROM wealth.position p
        WHERE p.holding_id = NEW.id
    ) THEN
        RAISE EXCEPTION 'invalid: a holding with positions must stay a market holding' USING ERRCODE = '22023';
    END IF;
    RETURN NEW;
END;
$$;

CREATE OR REPLACE TRIGGER wealth_holding_kind
    BEFORE UPDATE ON wealth.holding
    FOR EACH ROW EXECUTE FUNCTION wealth.holding_kind_guard();

CREATE TABLE IF NOT EXISTS wealth.valuation (
    subject    text NOT NULL,
    ccy        char(3) NOT NULL CHECK (ccy IN ('SGD', 'USD')),
    day        date NOT NULL,
    source     text NOT NULL CHECK (source IN ('yahoo', 'coingecko', 'manual')),
    value      numeric NOT NULL,
    fetched_at timestamptz NOT NULL,
    -- When a value for this key was first recorded; a trigger keeps it. A correction
    -- replaces the value and counts in every report that knew the earlier one.
    known_since timestamptz NOT NULL,
    PRIMARY KEY (subject, ccy, day, source),
    CHECK (
        (subject LIKE 'px:%' AND value > 0)
        OR (subject LIKE 'bal:%' AND source = 'manual' AND value >= 0)
    )
);

CREATE INDEX IF NOT EXISTS wealth_valuation_source_day
    ON wealth.valuation (subject, ccy, source, day DESC);

CREATE INDEX IF NOT EXISTS wealth_valuation_known
    ON wealth.valuation (known_since);

CREATE OR REPLACE FUNCTION wealth.valuation_recorded()
RETURNS trigger
LANGUAGE plpgsql
SET search_path = wealth, pg_temp
AS $$
BEGIN
    NEW.known_since := NEW.fetched_at;
    IF TG_OP = 'UPDATE' THEN
        NEW.known_since := least(OLD.known_since, NEW.fetched_at);
    END IF;
    RETURN NEW;
END;
$$;

CREATE OR REPLACE TRIGGER wealth_valuation_recorded
    BEFORE INSERT OR UPDATE ON wealth.valuation
    FOR EACH ROW EXECUTE FUNCTION wealth.valuation_recorded();

CREATE TABLE IF NOT EXISTS wealth.snapshot (
    day          date NOT NULL,
    holding_id   text NOT NULL REFERENCES wealth.holding (id),
    value_native numeric(14,2),
    ccy          char(3) NOT NULL CHECK (ccy IN ('SGD', 'USD')),
    usd_sgd      numeric CHECK (usd_sgd IS NULL OR usd_sgd > 0),
    fx_day       date,
    input_day    date,
    state        text NOT NULL CHECK (state IN ('ok', 'price_missing', 'no_balance')),
    PRIMARY KEY (day, holding_id),
    CHECK (
        (state = 'ok' AND value_native IS NOT NULL)
        OR (state <> 'ok' AND value_native IS NULL)
    ),
    CHECK ((usd_sgd IS NULL) = (fx_day IS NULL))
);

CREATE OR REPLACE FUNCTION wealth.rebuild_snapshots(
    p_from_day date,
    p_to_day   date
)
RETURNS void
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = wealth, activity, pg_temp
AS $$
BEGIN
    PERFORM pg_advisory_xact_lock(hashtext('wealth.snapshot'));

    IF p_from_day IS NULL OR p_to_day IS NULL OR p_from_day > p_to_day THEN
        RETURN;
    END IF;

    DELETE FROM wealth.snapshot
    WHERE day BETWEEN p_from_day AND p_to_day;

    -- Manual holdings
    INSERT INTO wealth.snapshot (day, holding_id, value_native, ccy, usd_sgd, fx_day, input_day, state)
    SELECT
        d.day,
        h.id,
        CASE WHEN bal.value IS NOT NULL THEN round(bal.value, 2) ELSE NULL END,
        h.ccy,
        fx.usd_sgd,
        fx.fx_day,
        bal.day,
        CASE WHEN bal.value IS NOT NULL THEN 'ok' ELSE 'no_balance' END
    FROM generate_series(p_from_day, p_to_day, INTERVAL '1 day') AS gs(ts)
    CROSS JOIN LATERAL (SELECT gs.ts::date AS day) AS d
    JOIN wealth.holding h
      ON h.kind = 'manual'
     AND h.opened_on <= d.day
     AND (h.closed_on IS NULL OR d.day < h.closed_on)
    LEFT JOIN LATERAL (
        SELECT o.value AS usd_sgd, o.day AS fx_day
        FROM activity.observation o
        WHERE o.source = 'fx'
          AND o.metric = 'rate'
          AND o.entity = 'USD/SGD'
          AND o.day <= d.day
          AND d.day - o.day <= 5
        ORDER BY o.day DESC
        LIMIT 1
    ) fx ON true
    LEFT JOIN LATERAL (
        SELECT v.value, v.day
        FROM wealth.valuation v
        WHERE v.subject = 'bal:' || h.id
          AND v.ccy = h.ccy
          AND v.source = 'manual'
          AND v.day <= d.day
        ORDER BY v.day DESC
        LIMIT 1
    ) bal ON true;

    -- Market holdings (only while quantity > 0)
    INSERT INTO wealth.snapshot (day, holding_id, value_native, ccy, usd_sgd, fx_day, input_day, state)
    SELECT
        d.day,
        h.id,
        CASE WHEN px.value IS NOT NULL THEN round(pos.quantity * px.value, 2) ELSE NULL END,
        h.ccy,
        fx.usd_sgd,
        fx.fx_day,
        px.day,
        CASE WHEN px.value IS NOT NULL THEN 'ok' ELSE 'price_missing' END
    FROM generate_series(p_from_day, p_to_day, INTERVAL '1 day') AS gs(ts)
    CROSS JOIN LATERAL (SELECT gs.ts::date AS day) AS d
    JOIN wealth.holding h
      ON h.kind = 'market'
     AND h.opened_on <= d.day
     AND (h.closed_on IS NULL OR d.day < h.closed_on)
    JOIN LATERAL (
        SELECT p.quantity
        FROM wealth.position p
        WHERE p.holding_id = h.id
          AND p.as_of <= d.day
        ORDER BY p.as_of DESC
        LIMIT 1
    ) pos ON pos.quantity > 0
    LEFT JOIN LATERAL (
        SELECT o.value AS usd_sgd, o.day AS fx_day
        FROM activity.observation o
        WHERE o.source = 'fx'
          AND o.metric = 'rate'
          AND o.entity = 'USD/SGD'
          AND o.day <= d.day
          AND d.day - o.day <= 5
        ORDER BY o.day DESC
        LIMIT 1
    ) fx ON true
    LEFT JOIN LATERAL (
        SELECT v.value, v.day
        FROM wealth.valuation v
        WHERE v.subject = 'px:' || h.symbol
          AND v.ccy = h.ccy
          AND v.day <= d.day
          AND d.day - v.day <= 5
          AND (v.source = 'manual' OR v.source = h.price_source)
        ORDER BY v.day DESC, (v.source = 'manual') DESC
        LIMIT 1
    ) px ON true;
END;
$$;

CREATE OR REPLACE FUNCTION wealth.ensure_snapshots(p_today date)
RETURNS void
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = wealth, activity, pg_temp
AS $$
DECLARE
    latest_day date;
    first_day  date;
BEGIN
    PERFORM pg_advisory_xact_lock(hashtext('wealth.snapshot'));

    IF p_today IS NULL THEN
        RETURN;
    END IF;

    SELECT max(day) INTO latest_day FROM wealth.snapshot;
    IF latest_day IS NULL THEN
        SELECT min(opened_on) INTO first_day FROM wealth.holding;
        IF first_day IS NOT NULL AND first_day <= p_today THEN
            PERFORM wealth.rebuild_snapshots(first_day, p_today);
        END IF;
    ELSIF latest_day < p_today THEN
        PERFORM wealth.rebuild_snapshots(latest_day + 1, p_today);
    END IF;
END;
$$;

CREATE OR REPLACE FUNCTION wealth.set_manual_balance(
    p_holding_id  text,
    p_day         date,
    p_amount      numeric,
    p_today       date,
    p_recorded_at timestamptz
)
RETURNS void
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = wealth, activity, pg_temp
AS $$
DECLARE
    h RECORD;
BEGIN
    PERFORM pg_advisory_xact_lock(hashtext('wealth.snapshot'));

    IF p_today IS NULL OR p_recorded_at IS NULL THEN
        RAISE EXCEPTION 'invalid: today and recorded_at are required' USING ERRCODE = '22023';
    END IF;

    SELECT id, ccy, kind, opened_on, closed_on
      INTO h
      FROM wealth.holding
     WHERE id = p_holding_id;

    IF NOT FOUND
       OR h.kind <> 'manual'
       OR h.opened_on > p_today
       OR (h.closed_on IS NOT NULL AND h.closed_on <= p_today)
    THEN
        RAISE EXCEPTION 'not_found: holding is not an active manual holding' USING ERRCODE = 'P0002';
    END IF;

    IF p_amount IS NULL
       OR p_amount = 'NaN'::numeric
       OR p_amount = 'Infinity'::numeric
       OR p_amount = '-Infinity'::numeric
       OR p_amount < 0
       OR p_amount > 99999999.00
       OR scale(p_amount) > 2
       OR p_amount <> round(p_amount, 2)
    THEN
        RAISE EXCEPTION 'invalid: amount must be between 0 and 99999999.00 with at most 2 decimals' USING ERRCODE = '22023';
    END IF;

    IF p_day IS NULL OR p_day < h.opened_on OR p_day > p_today THEN
        RAISE EXCEPTION 'invalid: day must be between opened_on and today' USING ERRCODE = '22023';
    END IF;

    IF h.closed_on IS NOT NULL AND h.closed_on <= p_day THEN
        RAISE EXCEPTION 'not_found: holding is closed on day' USING ERRCODE = 'P0002';
    END IF;

    INSERT INTO wealth.valuation (subject, ccy, day, source, value, fetched_at)
    VALUES ('bal:' || h.id, h.ccy, p_day, 'manual', p_amount::numeric(14,2), p_recorded_at)
    ON CONFLICT (subject, ccy, day, source) DO UPDATE
        SET value = EXCLUDED.value,
            fetched_at = EXCLUDED.fetched_at;

    PERFORM wealth.rebuild_snapshots(p_day, p_today);
END;
$$;

CREATE OR REPLACE FUNCTION wealth.set_manual_price(
    p_holding_id  text,
    p_day         date,
    p_price       numeric,
    p_today       date,
    p_recorded_at timestamptz
)
RETURNS void
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = wealth, activity, pg_temp
AS $$
DECLARE
    h          RECORD;
    qty_today  numeric;
    qty_day    numeric;
BEGIN
    PERFORM pg_advisory_xact_lock(hashtext('wealth.snapshot'));

    IF p_today IS NULL OR p_recorded_at IS NULL THEN
        RAISE EXCEPTION 'invalid: today and recorded_at are required' USING ERRCODE = '22023';
    END IF;

    SELECT id, ccy, kind, symbol, opened_on, closed_on
      INTO h
      FROM wealth.holding
     WHERE id = p_holding_id;

    IF NOT FOUND
       OR h.kind <> 'market'
       OR h.opened_on > p_today
       OR (h.closed_on IS NOT NULL AND h.closed_on <= p_today)
    THEN
        RAISE EXCEPTION 'not_found: holding is not an active market holding' USING ERRCODE = 'P0002';
    END IF;

    SELECT p.quantity INTO qty_today
    FROM wealth.position p
    WHERE p.holding_id = h.id AND p.as_of <= p_today
    ORDER BY p.as_of DESC
    LIMIT 1;

    IF qty_today IS NULL OR qty_today <= 0 THEN
        RAISE EXCEPTION 'not_found: holding has no live position today' USING ERRCODE = 'P0002';
    END IF;

    IF p_price IS NULL
       OR p_price = 'NaN'::numeric
       OR p_price = 'Infinity'::numeric
       OR p_price = '-Infinity'::numeric
       OR p_price <= 0
       OR p_price > 99999999
       OR scale(p_price) > 8
    THEN
        RAISE EXCEPTION 'invalid: price must be positive, at most 99999999, with at most 8 decimals' USING ERRCODE = '22023';
    END IF;

    IF p_day IS NULL OR p_day < h.opened_on OR p_day > p_today THEN
        RAISE EXCEPTION 'invalid: day must be between opened_on and today' USING ERRCODE = '22023';
    END IF;

    IF h.closed_on IS NOT NULL AND h.closed_on <= p_day THEN
        RAISE EXCEPTION 'not_found: holding is closed on day' USING ERRCODE = 'P0002';
    END IF;

    SELECT p.quantity INTO qty_day
    FROM wealth.position p
    WHERE p.holding_id = h.id AND p.as_of <= p_day
    ORDER BY p.as_of DESC
    LIMIT 1;

    IF qty_day IS NULL OR qty_day <= 0 THEN
        RAISE EXCEPTION 'not_found: holding has no live position on day' USING ERRCODE = 'P0002';
    END IF;

    INSERT INTO wealth.valuation (subject, ccy, day, source, value, fetched_at)
    VALUES ('px:' || h.symbol, h.ccy, p_day, 'manual', p_price, p_recorded_at)
    ON CONFLICT (subject, ccy, day, source) DO UPDATE
        SET value = EXCLUDED.value,
            fetched_at = EXCLUDED.fetched_at;

    PERFORM wealth.rebuild_snapshots(p_day, p_today);
END;
$$;

CREATE OR REPLACE FUNCTION wealth.put_price(
    p_symbol     text,
    p_day        date,
    p_source     text,
    p_value      numeric,
    p_ccy        text,
    p_fetched_at timestamptz
)
RETURNS void
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = wealth, activity, pg_temp
AS $$
BEGIN
    PERFORM pg_advisory_xact_lock(hashtext('wealth.snapshot'));

    IF p_source IS NULL OR p_source NOT IN ('yahoo', 'coingecko') THEN
        RAISE EXCEPTION 'put_price accepts only yahoo or coingecko sources' USING ERRCODE = '22023';
    END IF;

    IF p_symbol IS NULL OR p_symbol = '' OR p_symbol LIKE 'bal:%' OR p_symbol LIKE 'px:%' THEN
        RAISE EXCEPTION 'invalid symbol for put_price' USING ERRCODE = '22023';
    END IF;

    IF p_value IS NULL
       OR p_value = 'NaN'::numeric
       OR p_value = 'Infinity'::numeric
       OR p_value = '-Infinity'::numeric
       OR p_value <= 0
    THEN
        RAISE EXCEPTION 'put_price requires a positive finite value' USING ERRCODE = '22023';
    END IF;

    IF p_day IS NULL OR p_ccy IS NULL OR p_ccy NOT IN ('SGD', 'USD') OR p_fetched_at IS NULL THEN
        RAISE EXCEPTION 'put_price requires valid day, ccy, and fetched_at' USING ERRCODE = '22023';
    END IF;

    IF NOT EXISTS (
        SELECT 1
        FROM wealth.holding h
        WHERE h.kind = 'market'
          AND h.symbol = p_symbol
          AND h.price_source = p_source
          AND h.ccy = p_ccy
    ) THEN
        RAISE EXCEPTION 'no market holding configured for symbol %, source %, ccy %', p_symbol, p_source, p_ccy
            USING ERRCODE = 'P0002';
    END IF;

    INSERT INTO wealth.valuation (subject, ccy, day, source, value, fetched_at)
    VALUES ('px:' || p_symbol, p_ccy, p_day, p_source, p_value, p_fetched_at)
    ON CONFLICT (subject, ccy, day, source) DO UPDATE
        SET value = EXCLUDED.value,
            fetched_at = EXCLUDED.fetched_at;
END;
$$;

CREATE OR REPLACE FUNCTION wealth.refresh_after_config(p_today date)
RETURNS void
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = wealth, activity, pg_temp
AS $$
DECLARE
    first_holding_day date;
    first_snap_day    date;
    first_day         date;
BEGIN
    PERFORM pg_advisory_xact_lock(hashtext('wealth.snapshot'));

    IF p_today IS NULL THEN
        RETURN;
    END IF;

    SELECT min(opened_on) INTO first_holding_day FROM wealth.holding;
    SELECT min(day) INTO first_snap_day FROM wealth.snapshot;
    first_day := LEAST(first_holding_day, first_snap_day);

    DELETE FROM wealth.snapshot WHERE day > p_today;

    IF first_holding_day IS NULL THEN
        DELETE FROM wealth.snapshot;
    ELSIF first_day IS NOT NULL AND first_day <= p_today THEN
        PERFORM wealth.rebuild_snapshots(first_day, p_today);
    ELSE
        DELETE FROM wealth.snapshot;
    END IF;
END;
$$;

-- ============================================================================
-- Grants and default privileges (Contract §3.2)
-- ============================================================================

REVOKE ALL ON ALL TABLES IN SCHEMA activity, ledger, wealth FROM PUBLIC;
REVOKE ALL ON ALL SEQUENCES IN SCHEMA activity, ledger, wealth FROM PUBLIC;
REVOKE ALL ON ALL FUNCTIONS IN SCHEMA activity, ledger, wealth FROM PUBLIC;

ALTER DEFAULT PRIVILEGES FOR ROLE penatia_insights_owner
    REVOKE EXECUTE ON FUNCTIONS FROM PUBLIC;

ALTER DEFAULT PRIVILEGES FOR ROLE penatia_insights_owner IN SCHEMA activity, ledger, wealth
    GRANT SELECT ON TABLES TO insights_web;

ALTER DEFAULT PRIVILEGES FOR ROLE penatia_insights_owner IN SCHEMA ledger
    GRANT USAGE, SELECT ON SEQUENCES TO insights_web;

-- activity
GRANT USAGE ON SCHEMA activity TO insights_web, insights_config, insights_collector;

GRANT SELECT ON activity.source TO insights_web, insights_config, insights_collector;
GRANT UPDATE (configured, interval_s, lag_s, estimated, note)
    ON activity.source TO insights_config;
GRANT UPDATE (
    cursor, backfill_cursor, last_attempt_at, last_success_at, last_failure_at,
    last_incomplete_at, next_attempt_at, data_as_of, covered_through,
    last_error_kind, last_error_status, last_error
) ON activity.source TO insights_collector;

GRANT SELECT ON activity.repo, activity.budget, activity.setting TO insights_web, insights_collector;
GRANT SELECT, INSERT, UPDATE ON activity.repo, activity.budget, activity.setting TO insights_config;

GRANT SELECT ON activity.bill TO insights_web, insights_collector;
GRANT SELECT, INSERT, UPDATE, DELETE ON activity.bill TO insights_config;

GRANT SELECT ON activity.observation, activity.coverage, activity.rate_day TO insights_web;
GRANT SELECT, INSERT, UPDATE, DELETE ON activity.observation, activity.coverage TO insights_collector;

GRANT SELECT ON activity.event TO insights_web;
GRANT SELECT, INSERT, UPDATE ON activity.event TO insights_collector;

GRANT EXECUTE ON FUNCTION activity.bill_schedule(date, date) TO insights_web, insights_collector;
GRANT EXECUTE ON FUNCTION activity.bill_due_dates(date, date, text, int, int, date, date) TO insights_web, insights_collector;
GRANT EXECUTE ON FUNCTION activity.event_link(text, text, text, text, jsonb) TO insights_web, insights_collector;

-- ledger (`insights_web` only)
GRANT USAGE ON SCHEMA ledger TO insights_web;
GRANT SELECT ON ledger.category TO insights_web;
GRANT SELECT, UPDATE ON ledger.state TO insights_web;
GRANT SELECT, INSERT, UPDATE ON ledger.transaction, ledger.rule, ledger.import_batch TO insights_web;
GRANT SELECT, INSERT ON ledger.duplicate_pair TO insights_web;
GRANT SELECT, INSERT, UPDATE, DELETE ON ledger.subscription_decision TO insights_web;
GRANT SELECT ON ledger.month_review TO insights_web;
GRANT SELECT, INSERT, UPDATE ON ledger.merchant TO insights_web;
GRANT SELECT, INSERT, DELETE ON ledger.merchant_run, ledger.regular_merchant, ledger.month_coverage TO insights_web;
GRANT SELECT, DELETE ON ledger.merchant_queue, ledger.month_queue TO insights_web;
GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA ledger TO insights_web;

-- wealth
GRANT USAGE ON SCHEMA wealth TO insights_web, insights_config, insights_collector;
GRANT SELECT ON wealth.account, wealth.holding, wealth.position TO insights_web, insights_collector;
GRANT SELECT, INSERT, UPDATE ON wealth.account, wealth.holding, wealth.position TO insights_config;
GRANT SELECT ON wealth.valuation, wealth.snapshot TO insights_web;

GRANT EXECUTE ON FUNCTION wealth.set_manual_balance(text, date, numeric, date, timestamptz) TO insights_web;
GRANT EXECUTE ON FUNCTION wealth.set_manual_price(text, date, numeric, date, timestamptz) TO insights_web;
GRANT EXECUTE ON FUNCTION wealth.ensure_snapshots(date) TO insights_web;
GRANT EXECUTE ON FUNCTION wealth.put_price(text, date, text, numeric, text, timestamptz) TO insights_collector;
GRANT EXECUTE ON FUNCTION wealth.rebuild_snapshots(date, date) TO insights_collector;
GRANT EXECUTE ON FUNCTION wealth.refresh_after_config(date) TO insights_config;

RESET ROLE;
