-- Test-only copy of Contract B (§3 of CONTRACT.md, migration 0007_insights.sql).
-- Never read by the production collector binary; used only by penatia-insights-collector
-- integration tests until penatia#22 switches them to the real migrations/0007_insights.sql.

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
ALTER ROLE insights_web SET search_path = '';
ALTER ROLE insights_config SET statement_timeout = '30s';
ALTER ROLE insights_collector SET statement_timeout = '30s';

CREATE SCHEMA IF NOT EXISTS activity AUTHORIZATION penatia_insights_owner;
CREATE SCHEMA IF NOT EXISTS ledger AUTHORIZATION penatia_insights_owner;
CREATE SCHEMA IF NOT EXISTS wealth AUTHORIZATION penatia_insights_owner;

REVOKE ALL ON SCHEMA activity, ledger, wealth FROM PUBLIC;

SET ROLE penatia_insights_owner;

-- ============================================================================
-- Schema: activity
-- ============================================================================

CREATE TABLE IF NOT EXISTS activity.source (
    id text PRIMARY KEY,
    name text NOT NULL,
    kind text NOT NULL CHECK (kind IN ('activity', 'work', 'fx', 'prices')),
    sort int NOT NULL,
    configured boolean NOT NULL DEFAULT false,
    interval_s int NOT NULL CHECK (interval_s > 0),
    lag_s int NOT NULL DEFAULT 0 CHECK (lag_s >= 0),
    day_basis text NOT NULL CHECK (day_basis IN ('utc', 'local')),
    estimated boolean NOT NULL DEFAULT false,
    note text,
    cursor jsonb,
    backfill_cursor jsonb,
    last_attempt_at timestamptz,
    last_success_at timestamptz,
    last_failure_at timestamptz,
    last_incomplete_at timestamptz,
    next_attempt_at timestamptz,
    data_as_of timestamptz,
    covered_through date,
    last_error_kind text CHECK (last_error_kind IN ('auth', 'rate_limited', 'network', 'upstream', 'parse')),
    last_error_status int,
    last_error text CHECK (last_error IS NULL OR char_length(last_error) <= 300)
);

INSERT INTO activity.source (id, name, kind, sort, configured, interval_s, lag_s, day_basis, estimated, note)
VALUES
    ('github',     'GitHub',        'activity', 1, false,  3600,     0, 'utc',   false, NULL),
    ('anthropic',  'Anthropic',     'work',     2, false,  3600, 86400, 'utc',   false, 'Settles in about 4 h, up to 24 h'),
    ('openai',     'OpenAI',        'work',     3, false,  3600,     0, 'utc',   false, 'Daily cost buckets, UTC'),
    ('openrouter', 'OpenRouter',    'work',     4, false, 86400, 86400, 'utc',   false, 'Today is pending until the UTC day closes'),
    ('aws',        'AWS',           'work',     5, false, 86400,     0, 'utc',   true,  'Estimated until the month is invoiced'),
    ('fixed',      'Fixed bills',   'work',     6, false, 86400,     0, 'utc',   false, 'Posted on the charge date, from config'),
    ('fx',         'USD / SGD',     'fx',       7, false, 86400,     0, 'local', false, NULL),
    ('yahoo',      'Yahoo Finance', 'prices',   8, false, 86400,     0, 'local', false, NULL),
    ('coingecko',  'CoinGecko',     'prices',   9, false, 86400,     0, 'local', false, NULL)
ON CONFLICT (id) DO NOTHING;

CREATE TABLE IF NOT EXISTS activity.repo (
    id text PRIMARY KEY,
    name text NOT NULL,
    slot smallint CHECK (slot BETWEEN 1 AND 5),
    hidden boolean NOT NULL DEFAULT false,
    added_at timestamptz NOT NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS repo_slot_unique
    ON activity.repo (slot) WHERE slot IS NOT NULL;

CREATE TABLE IF NOT EXISTS activity.observation (
    source text NOT NULL REFERENCES activity.source (id),
    metric text NOT NULL CHECK (metric IN ('commits', 'additions', 'deletions', 'reviews', 'cost', 'usage', 'level', 'rate')),
    entity text NOT NULL,
    day date NOT NULL,
    value numeric NOT NULL,
    unit text NOT NULL,
    estimated boolean NOT NULL DEFAULT false,
    fetched_at timestamptz NOT NULL,
    PRIMARY KEY (source, metric, entity, day),
    CHECK (
        metric = 'cost'
        OR (metric = 'rate' AND value > 0)
        OR (metric NOT IN ('cost', 'rate') AND value >= 0)
    ),
    CHECK (metric <> 'cost' OR (unit = 'USD' AND value <> 'NaN'::numeric AND scale(value) <= 2))
);

CREATE INDEX IF NOT EXISTS observation_metric_day_idx
    ON activity.observation (metric, day);

CREATE TABLE IF NOT EXISTS activity.coverage (
    source text NOT NULL REFERENCES activity.source (id),
    day date NOT NULL,
    state text NOT NULL CHECK (state IN ('complete', 'partial')),
    reason text,
    fetched_at timestamptz NOT NULL,
    PRIMARY KEY (source, day),
    CHECK (
        (state = 'complete' AND reason IS NULL)
        OR (state = 'partial' AND reason IS NOT NULL AND reason IN ('open', 'settling', 'pending', 'incomplete'))
    )
);

CREATE OR REPLACE FUNCTION activity.event_link(
    p_source text,
    p_entity text,
    p_kind text,
    p_external_id text,
    p_attrs jsonb
) RETURNS text
LANGUAGE plpgsql
IMMUTABLE
AS $$
DECLARE
    v_seg1 text;
    v_seg2 text;
    v_num text;
BEGIN
    IF p_source IS DISTINCT FROM 'github' THEN
        RETURN NULL;
    END IF;
    IF p_entity IS NULL OR p_entity !~ '^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$' THEN
        RETURN NULL;
    END IF;
    v_seg1 := split_part(p_entity, '/', 1);
    v_seg2 := split_part(p_entity, '/', 2);
    IF v_seg1 IN ('.', '..') OR v_seg2 IN ('.', '..') THEN
        RETURN NULL;
    END IF;

    IF p_kind = 'pull_request' THEN
        IF p_external_id IS NULL OR p_external_id NOT LIKE 'pr:%' OR char_length(p_external_id) <= 3 THEN
            RETURN NULL;
        END IF;
        IF p_attrs IS NULL OR jsonb_typeof(p_attrs->'number') <> 'number' THEN
            RETURN NULL;
        END IF;
        v_num := p_attrs->>'number';
        IF v_num IS NULL OR v_num !~ '^[1-9][0-9]*$' THEN
            RETURN NULL;
        END IF;
        RETURN 'https://github.com/' || p_entity || '/pull/' || v_num;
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
    source text NOT NULL REFERENCES activity.source (id),
    external_id text NOT NULL,
    kind text NOT NULL CHECK (kind IN ('pull_request', 'ci_run')),
    entity text NOT NULL REFERENCES activity.repo (id),
    occurred_at timestamptz NOT NULL,
    title text,
    url text,
    attrs jsonb NOT NULL DEFAULT '{}',
    fetched_at timestamptz NOT NULL,
    PRIMARY KEY (source, external_id),
    CHECK (url IS NOT DISTINCT FROM activity.event_link(source, entity, kind, external_id, attrs))
);

CREATE INDEX IF NOT EXISTS event_kind_occurred_idx
    ON activity.event (kind, occurred_at DESC);

CREATE INDEX IF NOT EXISTS event_entity_occurred_idx
    ON activity.event (entity, occurred_at);

CREATE TABLE IF NOT EXISTS activity.bill (
    id text NOT NULL,
    starts_on date NOT NULL,
    name text NOT NULL,
    amount numeric(14,2) NOT NULL CHECK (amount > 0),
    ccy char(3) NOT NULL CHECK (ccy = 'USD'),
    interval text NOT NULL CHECK (interval IN ('monthly', 'yearly')),
    day_of_month smallint NOT NULL CHECK (day_of_month BETWEEN 1 AND 31),
    month_of_year smallint,
    ends_on date,
    PRIMARY KEY (id, starts_on),
    CHECK (
        (interval = 'monthly' AND month_of_year IS NULL)
        OR (interval = 'yearly' AND month_of_year IS NOT NULL AND month_of_year BETWEEN 1 AND 12)
    ),
    CHECK (ends_on IS NULL OR ends_on >= starts_on)
);

CREATE TABLE IF NOT EXISTS activity.budget (
    scope text NOT NULL CHECK (scope IN ('anthropic', 'openai', 'openrouter', 'aws', 'fixed', 'personal')),
    effective_from date NOT NULL CHECK (extract(day FROM effective_from) = 1),
    amount numeric(14,2) CHECK (amount IS NULL OR amount > 0),
    ccy char(3) NOT NULL,
    PRIMARY KEY (scope, effective_from),
    CHECK (
        (scope = 'personal' AND ccy = 'SGD')
        OR (scope <> 'personal' AND ccy = 'USD')
    )
);

CREATE TABLE IF NOT EXISTS activity.setting (
    key text PRIMARY KEY,
    value text NOT NULL
);

INSERT INTO activity.setting (key, value)
VALUES
    ('local_utc_offset_minutes', '480'),
    ('base_ccy', 'SGD'),
    ('work_ccy', 'USD')
ON CONFLICT (key) DO NOTHING;

-- Pure schedule rule: due dates of one version inside [p_from_day, p_to_day].
CREATE OR REPLACE FUNCTION activity.bill_due_dates(
    p_starts_on date,
    p_ends_on date,
    p_interval text,
    p_day_of_month int,
    p_month_of_year int,
    p_from_day date,
    p_to_day date
) RETURNS SETOF date
LANGUAGE plpgsql
IMMUTABLE
AS $$
DECLARE
    v_from date;
    v_to date;
    v_cur date;
    v_end_month date;
    v_last_dom int;
    v_due date;
    v_y int;
    v_y_end int;
    v_m_start date;
BEGIN
    IF p_starts_on IS NULL OR p_from_day IS NULL OR p_to_day IS NULL THEN
        RETURN;
    END IF;
    v_from := GREATEST(p_starts_on, p_from_day);
    v_to := LEAST(COALESCE(p_ends_on, p_to_day), p_to_day);
    IF v_from > v_to THEN
        RETURN;
    END IF;

    IF p_interval = 'monthly' THEN
        v_cur := make_date(extract(year FROM v_from)::int, extract(month FROM v_from)::int, 1);
        v_end_month := make_date(extract(year FROM v_to)::int, extract(month FROM v_to)::int, 1);
        WHILE v_cur <= v_end_month LOOP
            v_last_dom := extract(day FROM ((v_cur + interval '1 month') - interval '1 day'))::int;
            v_due := make_date(
                extract(year FROM v_cur)::int,
                extract(month FROM v_cur)::int,
                LEAST(p_day_of_month, v_last_dom)
            );
            IF v_due >= v_from AND v_due <= v_to THEN
                RETURN NEXT v_due;
            END IF;
            v_cur := (v_cur + interval '1 month')::date;
        END LOOP;
    ELSIF p_interval = 'yearly' THEN
        IF p_month_of_year IS NULL THEN
            RETURN;
        END IF;
        v_y := extract(year FROM v_from)::int;
        v_y_end := extract(year FROM v_to)::int;
        WHILE v_y <= v_y_end LOOP
            v_m_start := make_date(v_y, p_month_of_year, 1);
            v_last_dom := extract(day FROM ((v_m_start + interval '1 month') - interval '1 day'))::int;
            v_due := make_date(v_y, p_month_of_year, LEAST(p_day_of_month, v_last_dom));
            IF v_due >= v_from AND v_due <= v_to THEN
                RETURN NEXT v_due;
            END IF;
            v_y := v_y + 1;
        END LOOP;
    END IF;
END;
$$;

CREATE OR REPLACE FUNCTION activity.bill_schedule(
    p_from_day date,
    p_to_day date
) RETURNS TABLE (
    bill_id text,
    name text,
    day date,
    amount numeric(14,2)
)
LANGUAGE sql
STABLE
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

CREATE OR REPLACE FUNCTION activity.bill_guard()
RETURNS trigger
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = activity, pg_temp
AS $$
DECLARE
    v_today_text text;
    v_today date;
    v_last_posted date;
    v_other record;
    v_period_start date;
    v_period_end date;
    v_other_due boolean;
    v_new_due boolean;
BEGIN
    IF TG_OP = 'DELETE' THEN
        v_today_text := current_setting('penatia.bill_today', true);
        IF v_today_text IS NULL OR v_today_text = '' THEN
            RAISE EXCEPTION 'penatia.bill_today must be set before deleting a bill version';
        END IF;
        v_today := v_today_text::date;

        SELECT MAX(o.day) INTO v_last_posted
        FROM activity.observation o
        WHERE o.source = 'fixed'
          AND o.metric = 'cost'
          AND o.entity = OLD.id
          AND o.day >= OLD.starts_on
          AND (OLD.ends_on IS NULL OR o.day <= OLD.ends_on);

        IF v_last_posted IS NOT NULL THEN
            RAISE EXCEPTION 'cannot delete posted bill version % (%)', OLD.id, OLD.starts_on;
        END IF;
        IF OLD.starts_on <= v_today THEN
            RAISE EXCEPTION 'cannot delete bill version % (%) that has already started', OLD.id, OLD.starts_on;
        END IF;
        RETURN OLD;
    END IF;

    IF TG_OP = 'UPDATE' THEN
        IF NEW.id IS DISTINCT FROM OLD.id THEN
            RAISE EXCEPTION 'cannot change bill id from % to %', OLD.id, NEW.id;
        END IF;

        SELECT MAX(o.day) INTO v_last_posted
        FROM activity.observation o
        WHERE o.source = 'fixed'
          AND o.metric = 'cost'
          AND o.entity = OLD.id
          AND o.day >= OLD.starts_on
          AND (OLD.ends_on IS NULL OR o.day <= OLD.ends_on);

        IF v_last_posted IS NOT NULL THEN
            IF NEW.amount IS DISTINCT FROM OLD.amount
               OR NEW.interval IS DISTINCT FROM OLD.interval
               OR NEW.day_of_month IS DISTINCT FROM OLD.day_of_month
               OR NEW.month_of_year IS DISTINCT FROM OLD.month_of_year
               OR NEW.starts_on IS DISTINCT FROM OLD.starts_on
               OR NEW.ccy IS DISTINCT FROM OLD.ccy
            THEN
                RAISE EXCEPTION 'cannot modify posted bill version % (%)', OLD.id, OLD.starts_on;
            END IF;
            IF NEW.ends_on IS NOT NULL AND NEW.ends_on < v_last_posted THEN
                RAISE EXCEPTION 'cannot end bill version % (%) before last posted charge %', OLD.id, OLD.starts_on, v_last_posted;
            END IF;
        END IF;
    END IF;

    -- Validate against all other versions of the same bill id.
    FOR v_other IN
        SELECT * FROM activity.bill b
        WHERE b.id = NEW.id
          AND (TG_OP = 'INSERT' OR b.starts_on <> OLD.starts_on)
    LOOP
        IF v_other.interval <> NEW.interval THEN
            RAISE EXCEPTION 'bill % cannot change interval across versions', NEW.id;
        END IF;

        IF daterange(v_other.starts_on, v_other.ends_on, '[]') && daterange(NEW.starts_on, NEW.ends_on, '[]') THEN
            RAISE EXCEPTION 'bill % has overlapping versions', NEW.id;
        END IF;

        -- Check boundary period for double charge in one period.
        IF v_other.ends_on IS NOT NULL AND v_other.ends_on < NEW.starts_on THEN
            IF NEW.interval = 'monthly'
               AND extract(year FROM v_other.ends_on) = extract(year FROM NEW.starts_on)
               AND extract(month FROM v_other.ends_on) = extract(month FROM NEW.starts_on)
            THEN
                v_period_start := make_date(extract(year FROM NEW.starts_on)::int, extract(month FROM NEW.starts_on)::int, 1);
                v_period_end := ((v_period_start + interval '1 month') - interval '1 day')::date;
                SELECT EXISTS (
                    SELECT 1 FROM activity.bill_due_dates(
                        v_other.starts_on, v_other.ends_on, v_other.interval,
                        v_other.day_of_month::int, v_other.month_of_year::int,
                        v_period_start, v_period_end
                    )
                ) INTO v_other_due;
                SELECT EXISTS (
                    SELECT 1 FROM activity.bill_due_dates(
                        NEW.starts_on, NEW.ends_on, NEW.interval,
                        NEW.day_of_month::int, NEW.month_of_year::int,
                        v_period_start, v_period_end
                    )
                ) INTO v_new_due;
                IF v_other_due AND v_new_due THEN
                    RAISE EXCEPTION 'bill % has two versions due in the same month', NEW.id;
                END IF;
            ELSIF NEW.interval = 'yearly'
                  AND extract(year FROM v_other.ends_on) = extract(year FROM NEW.starts_on)
            THEN
                v_period_start := make_date(extract(year FROM NEW.starts_on)::int, 1, 1);
                v_period_end := make_date(extract(year FROM NEW.starts_on)::int, 12, 31);
                SELECT EXISTS (
                    SELECT 1 FROM activity.bill_due_dates(
                        v_other.starts_on, v_other.ends_on, v_other.interval,
                        v_other.day_of_month::int, v_other.month_of_year::int,
                        v_period_start, v_period_end
                    )
                ) INTO v_other_due;
                SELECT EXISTS (
                    SELECT 1 FROM activity.bill_due_dates(
                        NEW.starts_on, NEW.ends_on, NEW.interval,
                        NEW.day_of_month::int, NEW.month_of_year::int,
                        v_period_start, v_period_end
                    )
                ) INTO v_new_due;
                IF v_other_due AND v_new_due THEN
                    RAISE EXCEPTION 'bill % has two versions due in the same year', NEW.id;
                END IF;
            END IF;
        ELSIF NEW.ends_on IS NOT NULL AND NEW.ends_on < v_other.starts_on THEN
            IF NEW.interval = 'monthly'
               AND extract(year FROM NEW.ends_on) = extract(year FROM v_other.starts_on)
               AND extract(month FROM NEW.ends_on) = extract(month FROM v_other.starts_on)
            THEN
                v_period_start := make_date(extract(year FROM v_other.starts_on)::int, extract(month FROM v_other.starts_on)::int, 1);
                v_period_end := ((v_period_start + interval '1 month') - interval '1 day')::date;
                SELECT EXISTS (
                    SELECT 1 FROM activity.bill_due_dates(
                        v_other.starts_on, v_other.ends_on, v_other.interval,
                        v_other.day_of_month::int, v_other.month_of_year::int,
                        v_period_start, v_period_end
                    )
                ) INTO v_other_due;
                SELECT EXISTS (
                    SELECT 1 FROM activity.bill_due_dates(
                        NEW.starts_on, NEW.ends_on, NEW.interval,
                        NEW.day_of_month::int, NEW.month_of_year::int,
                        v_period_start, v_period_end
                    )
                ) INTO v_new_due;
                IF v_other_due AND v_new_due THEN
                    RAISE EXCEPTION 'bill % has two versions due in the same month', NEW.id;
                END IF;
            ELSIF NEW.interval = 'yearly'
                  AND extract(year FROM NEW.ends_on) = extract(year FROM v_other.starts_on)
            THEN
                v_period_start := make_date(extract(year FROM v_other.starts_on)::int, 1, 1);
                v_period_end := make_date(extract(year FROM v_other.starts_on)::int, 12, 31);
                SELECT EXISTS (
                    SELECT 1 FROM activity.bill_due_dates(
                        v_other.starts_on, v_other.ends_on, v_other.interval,
                        v_other.day_of_month::int, v_other.month_of_year::int,
                        v_period_start, v_period_end
                    )
                ) INTO v_other_due;
                SELECT EXISTS (
                    SELECT 1 FROM activity.bill_due_dates(
                        NEW.starts_on, NEW.ends_on, NEW.interval,
                        NEW.day_of_month::int, NEW.month_of_year::int,
                        v_period_start, v_period_end
                    )
                ) INTO v_new_due;
                IF v_other_due AND v_new_due THEN
                    RAISE EXCEPTION 'bill % has two versions due in the same year', NEW.id;
                END IF;
            END IF;
        END IF;
    END LOOP;

    RETURN NEW;
END;
$$;

DROP TRIGGER IF EXISTS bill_guard_trg ON activity.bill;
CREATE TRIGGER bill_guard_trg
    BEFORE INSERT OR UPDATE OR DELETE ON activity.bill
    FOR EACH ROW EXECUTE FUNCTION activity.bill_guard();

CREATE OR REPLACE FUNCTION activity.observation_fixed_guard()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        IF OLD.source = 'fixed' THEN
            RAISE EXCEPTION 'fixed observations cannot be deleted';
        END IF;
        RETURN OLD;
    END IF;
    IF TG_OP = 'UPDATE' THEN
        IF OLD.source = 'fixed' OR NEW.source = 'fixed' THEN
            RAISE EXCEPTION 'fixed observations cannot be updated';
        END IF;
        RETURN NEW;
    END IF;
    RETURN NEW;
END;
$$;

DROP TRIGGER IF EXISTS observation_fixed_guard_trg ON activity.observation;
CREATE TRIGGER observation_fixed_guard_trg
    BEFORE UPDATE OR DELETE ON activity.observation
    FOR EACH ROW EXECUTE FUNCTION activity.observation_fixed_guard();

-- ============================================================================
-- Schema: ledger
-- ============================================================================

CREATE TABLE IF NOT EXISTS ledger.state (
    id boolean PRIMARY KEY DEFAULT true CHECK (id)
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
    id bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    account text NOT NULL,
    file_sha256 bytea NOT NULL CHECK (octet_length(file_sha256) = 32),
    parser text NOT NULL,
    file_name text NOT NULL CHECK (char_length(file_name) <= 120),
    period_from date,
    period_to date,
    rows_from date,
    rows_to date,
    rows_new int NOT NULL,
    rows_duplicate int NOT NULL,
    rows_rejected int NOT NULL,
    imported_at timestamptz NOT NULL,
    UNIQUE (account, file_sha256),
    CHECK ((period_from IS NULL AND period_to IS NULL) OR (period_from IS NOT NULL AND period_to IS NOT NULL AND period_to >= period_from))
);

CREATE TABLE IF NOT EXISTS ledger.rule (
    id bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    priority int NOT NULL,
    match_type text NOT NULL CHECK (match_type IN ('contains', 'exact')),
    pattern text NOT NULL,
    pattern_key text GENERATED ALWAYS AS (upper(pattern)) STORED,
    category text REFERENCES ledger.category (name),
    flow text CHECK (flow IN ('income', 'transfer', 'work')),
    enabled boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL,
    UNIQUE (match_type, pattern_key),
    CHECK ((category IS NOT NULL) <> (flow IS NOT NULL))
);

CREATE TABLE IF NOT EXISTS ledger.transaction (
    id bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    version int NOT NULL DEFAULT 1 CHECK (version >= 1),
    account text NOT NULL,
    booked_on date NOT NULL,
    amount numeric(14,2) NOT NULL CHECK (amount <> 0),
    ccy char(3) NOT NULL DEFAULT 'SGD' CHECK (ccy = 'SGD'),
    description text NOT NULL,
    reference text NOT NULL DEFAULT '',
    merchant text NOT NULL,
    category text REFERENCES ledger.category (name),
    category_by text CHECK (category_by IN ('rule', 'manual', 'bank')),
    rule_id bigint REFERENCES ledger.rule (id) ON DELETE SET NULL,
    flow text NOT NULL DEFAULT 'spend' CHECK (flow IN ('spend', 'income', 'transfer', 'work')),
    origin text NOT NULL CHECK (origin IN ('csv', 'manual')),
    status text NOT NULL DEFAULT 'posted' CHECK (status IN ('provisional', 'posted', 'superseded')),
    duplicate_of bigint REFERENCES ledger.transaction (id),
    superseded_by bigint REFERENCES ledger.transaction (id),
    fingerprint text NOT NULL UNIQUE,
    client_request_sha256 bytea,
    batch_id bigint REFERENCES ledger.import_batch (id),
    note text NOT NULL DEFAULT '' CHECK (char_length(note) <= 500),
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,
    CHECK (category IS NULL OR flow = 'spend'),
    CHECK (flow <> 'income' OR amount > 0),
    CHECK (flow <> 'work' OR amount < 0)
);

CREATE INDEX IF NOT EXISTS transaction_booked_on_idx
    ON ledger.transaction (booked_on DESC);

CREATE INDEX IF NOT EXISTS transaction_category_booked_idx
    ON ledger.transaction (category, booked_on);

CREATE TABLE IF NOT EXISTS ledger.duplicate_pair (
    manual_id bigint NOT NULL REFERENCES ledger.transaction (id),
    bank_id bigint NOT NULL REFERENCES ledger.transaction (id),
    decided_at timestamptz NOT NULL,
    PRIMARY KEY (manual_id, bank_id)
);

CREATE TABLE IF NOT EXISTS ledger.subscription_decision (
    merchant_key text PRIMARY KEY,
    decision text NOT NULL CHECK (decision IN ('confirmed', 'dismissed')),
    decided_at timestamptz NOT NULL
);

-- ============================================================================
-- Schema: wealth
-- ============================================================================

CREATE TABLE IF NOT EXISTS wealth.account (
    id text PRIMARY KEY,
    name text NOT NULL,
    sort int NOT NULL
);

CREATE TABLE IF NOT EXISTS wealth.holding (
    id text PRIMARY KEY,
    account_id text NOT NULL REFERENCES wealth.account (id),
    name text NOT NULL,
    class text NOT NULL CHECK (class IN ('cash', 'equities', 'crypto', 'cpf', 'property', 'other')),
    ccy char(3) NOT NULL CHECK (ccy IN ('SGD', 'USD')),
    liquid boolean NOT NULL,
    kind text NOT NULL CHECK (kind IN ('manual', 'market')),
    symbol text,
    price_source text,
    sort int NOT NULL,
    opened_on date NOT NULL,
    closed_on date,
    CHECK (
        (kind = 'manual' AND symbol IS NULL AND price_source IS NULL)
        OR (kind = 'market' AND symbol IS NOT NULL AND price_source IS NOT NULL AND price_source IN ('yahoo', 'coingecko', 'manual'))
    ),
    CHECK (closed_on IS NULL OR closed_on > opened_on)
);

CREATE TABLE IF NOT EXISTS wealth.position (
    holding_id text NOT NULL REFERENCES wealth.holding (id),
    as_of date NOT NULL,
    quantity numeric NOT NULL CHECK (quantity >= 0),
    cost_total numeric(14,2),
    PRIMARY KEY (holding_id, as_of)
);

CREATE TABLE IF NOT EXISTS wealth.valuation (
    subject text NOT NULL,
    ccy char(3) NOT NULL CHECK (ccy IN ('SGD', 'USD')),
    day date NOT NULL,
    source text NOT NULL CHECK (source IN ('yahoo', 'coingecko', 'manual')),
    value numeric NOT NULL,
    fetched_at timestamptz NOT NULL,
    PRIMARY KEY (subject, ccy, day, source),
    CHECK (
        (subject LIKE 'px:%' AND value > 0)
        OR (subject LIKE 'bal:%' AND source = 'manual' AND value >= 0)
    )
);

CREATE TABLE IF NOT EXISTS wealth.snapshot (
    day date NOT NULL,
    holding_id text NOT NULL REFERENCES wealth.holding (id),
    value_native numeric(14,2),
    ccy char(3) NOT NULL CHECK (ccy IN ('SGD', 'USD')),
    usd_sgd numeric,
    fx_day date,
    input_day date,
    state text NOT NULL CHECK (state IN ('ok', 'price_missing', 'no_balance')),
    PRIMARY KEY (day, holding_id),
    CHECK ((state = 'ok') = (value_native IS NOT NULL)),
    CHECK ((usd_sgd IS NULL) = (fx_day IS NULL))
);

CREATE OR REPLACE FUNCTION wealth.rebuild_snapshots(
    p_from date,
    p_to date
) RETURNS void
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = wealth, activity, pg_temp
AS $$
DECLARE
    v_day date;
    v_fx_rate numeric;
    v_fx_day date;
    v_h record;
    v_qty numeric;
    v_val numeric;
    v_val_day date;
BEGIN
    PERFORM pg_advisory_xact_lock(hashtext('wealth.snapshot'));
    IF p_from IS NULL OR p_to IS NULL OR p_from > p_to THEN
        RETURN;
    END IF;

    DELETE FROM wealth.snapshot WHERE day BETWEEN p_from AND p_to;

    FOR v_day IN SELECT g::date FROM generate_series(p_from, p_to, interval '1 day') AS g LOOP
        v_fx_rate := NULL;
        v_fx_day := NULL;
        SELECT o.value, o.day INTO v_fx_rate, v_fx_day
        FROM activity.observation o
        WHERE o.source = 'fx'
          AND o.metric = 'rate'
          AND o.entity = 'USD/SGD'
          AND o.day <= v_day
          AND (v_day - o.day) <= 5
        ORDER BY o.day DESC
        LIMIT 1;

        FOR v_h IN
            SELECT * FROM wealth.holding h
            WHERE h.opened_on <= v_day
              AND (h.closed_on IS NULL OR v_day < h.closed_on)
            ORDER BY h.sort, h.id
        LOOP
            IF v_h.kind = 'manual' THEN
                v_val := NULL;
                v_val_day := NULL;
                SELECT v.value, v.day INTO v_val, v_val_day
                FROM wealth.valuation v
                WHERE v.subject = 'bal:' || v_h.id
                  AND v.ccy = v_h.ccy
                  AND v.source = 'manual'
                  AND v.day <= v_day
                ORDER BY v.day DESC
                LIMIT 1;

                IF v_val IS NOT NULL THEN
                    INSERT INTO wealth.snapshot (day, holding_id, value_native, ccy, usd_sgd, fx_day, input_day, state)
                    VALUES (v_day, v_h.id, round(v_val, 2), v_h.ccy, v_fx_rate, v_fx_day, v_val_day, 'ok');
                ELSE
                    INSERT INTO wealth.snapshot (day, holding_id, value_native, ccy, usd_sgd, fx_day, input_day, state)
                    VALUES (v_day, v_h.id, NULL, v_h.ccy, v_fx_rate, v_fx_day, NULL, 'no_balance');
                END IF;
            ELSE
                v_qty := NULL;
                SELECT p.quantity INTO v_qty
                FROM wealth.position p
                WHERE p.holding_id = v_h.id
                  AND p.as_of <= v_day
                ORDER BY p.as_of DESC
                LIMIT 1;

                IF v_qty IS NULL OR v_qty <= 0 THEN
                    CONTINUE;
                END IF;

                v_val := NULL;
                v_val_day := NULL;
                SELECT v.value, v.day INTO v_val, v_val_day
                FROM wealth.valuation v
                WHERE v.subject = 'px:' || v_h.symbol
                  AND v.ccy = v_h.ccy
                  AND v.day <= v_day
                  AND (v_day - v.day) <= 5
                  AND (
                      v.source = 'manual'
                      OR (v_h.price_source <> 'manual' AND v.source = v_h.price_source)
                  )
                ORDER BY v.day DESC, (v.source = 'manual') DESC
                LIMIT 1;

                IF v_val IS NOT NULL THEN
                    INSERT INTO wealth.snapshot (day, holding_id, value_native, ccy, usd_sgd, fx_day, input_day, state)
                    VALUES (v_day, v_h.id, round(v_qty * v_val, 2), v_h.ccy, v_fx_rate, v_fx_day, v_val_day, 'ok');
                ELSE
                    INSERT INTO wealth.snapshot (day, holding_id, value_native, ccy, usd_sgd, fx_day, input_day, state)
                    VALUES (v_day, v_h.id, NULL, v_h.ccy, v_fx_rate, v_fx_day, NULL, 'price_missing');
                END IF;
            END IF;
        END LOOP;
    END LOOP;
END;
$$;

CREATE OR REPLACE FUNCTION wealth.ensure_snapshots(
    p_today date
) RETURNS void
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = wealth, activity, pg_temp
AS $$
DECLARE
    v_max date;
    v_from date;
BEGIN
    PERFORM pg_advisory_xact_lock(hashtext('wealth.snapshot'));
    IF p_today IS NULL THEN
        RETURN;
    END IF;
    SELECT MAX(day) INTO v_max FROM wealth.snapshot;
    IF v_max IS NULL THEN
        SELECT MIN(opened_on) INTO v_from FROM wealth.holding;
    ELSIF v_max < p_today THEN
        v_from := v_max + 1;
    ELSE
        RETURN;
    END IF;
    IF v_from IS NOT NULL AND v_from <= p_today THEN
        PERFORM wealth.rebuild_snapshots(v_from, p_today);
    END IF;
END;
$$;

CREATE OR REPLACE FUNCTION wealth.put_price(
    p_symbol text,
    p_day date,
    p_source text,
    p_value numeric,
    p_ccy text,
    p_fetched_at timestamptz
) RETURNS void
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = wealth, activity, pg_temp
AS $$
BEGIN
    PERFORM pg_advisory_xact_lock(hashtext('wealth.snapshot'));
    IF p_source IS NULL OR p_source NOT IN ('yahoo', 'coingecko') THEN
        RAISE EXCEPTION 'put_price accepts only yahoo or coingecko sources';
    END IF;
    IF p_symbol IS NULL OR p_symbol = '' OR p_symbol LIKE 'bal:%' THEN
        RAISE EXCEPTION 'invalid symbol for put_price';
    END IF;
    IF p_day IS NULL OR p_fetched_at IS NULL THEN
        RAISE EXCEPTION 'day and fetched_at are required';
    END IF;
    IF p_value IS NULL OR p_value <= 0 OR p_value = 'NaN'::numeric OR p_value = 'Infinity'::numeric OR p_value = '-Infinity'::numeric THEN
        RAISE EXCEPTION 'price must be positive and finite';
    END IF;
    IF p_ccy IS NULL OR p_ccy NOT IN ('SGD', 'USD') THEN
        RAISE EXCEPTION 'unsupported currency';
    END IF;
    IF NOT EXISTS (
        SELECT 1 FROM wealth.holding h
        WHERE h.kind = 'market'
          AND h.symbol = p_symbol
          AND h.price_source = p_source
          AND h.ccy = p_ccy::char(3)
    ) THEN
        RAISE EXCEPTION 'no market holding matches symbol %, source %, ccy %', p_symbol, p_source, p_ccy;
    END IF;

    INSERT INTO wealth.valuation (subject, ccy, day, source, value, fetched_at)
    VALUES ('px:' || p_symbol, p_ccy::char(3), p_day, p_source, p_value, p_fetched_at)
    ON CONFLICT (subject, ccy, day, source)
    DO UPDATE SET value = EXCLUDED.value, fetched_at = EXCLUDED.fetched_at;
END;
$$;

CREATE OR REPLACE FUNCTION wealth.refresh_after_config(
    p_today date
) RETURNS void
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = wealth, activity, pg_temp
AS $$
DECLARE
    v_from date;
BEGIN
    PERFORM pg_advisory_xact_lock(hashtext('wealth.snapshot'));
    IF p_today IS NULL THEN
        RETURN;
    END IF;
    SELECT MIN(opened_on) INTO v_from FROM wealth.holding;
    IF v_from IS NOT NULL AND v_from <= p_today THEN
        PERFORM wealth.rebuild_snapshots(v_from, p_today);
    END IF;
END;
$$;

CREATE OR REPLACE FUNCTION wealth.set_manual_balance(
    p_holding_id text,
    p_day date,
    p_amount numeric,
    p_today date,
    p_recorded_at timestamptz
) RETURNS void
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = wealth, activity, pg_temp
AS $$
DECLARE
    v_h record;
BEGIN
    PERFORM pg_advisory_xact_lock(hashtext('wealth.snapshot'));
    IF p_amount IS NULL OR p_amount = 'NaN'::numeric OR p_amount = 'Infinity'::numeric OR p_amount = '-Infinity'::numeric
       OR p_amount < 0 OR p_amount > 99999999.00 OR scale(p_amount) > 2 OR p_amount <> round(p_amount, 2)
    THEN
        RAISE EXCEPTION 'invalid balance amount';
    END IF;
    IF p_day IS NULL OR p_today IS NULL OR p_recorded_at IS NULL OR p_day > p_today THEN
        RAISE EXCEPTION 'invalid balance date';
    END IF;

    SELECT * INTO v_h FROM wealth.holding WHERE id = p_holding_id;
    IF NOT FOUND OR v_h.kind <> 'manual' OR (v_h.closed_on IS NOT NULL AND v_h.closed_on <= p_today) THEN
        RAISE EXCEPTION 'holding not found or ineligible';
    END IF;
    IF p_day < v_h.opened_on THEN
        RAISE EXCEPTION 'balance date precedes opened_on';
    END IF;

    INSERT INTO wealth.valuation (subject, ccy, day, source, value, fetched_at)
    VALUES ('bal:' || v_h.id, v_h.ccy, p_day, 'manual', p_amount, p_recorded_at)
    ON CONFLICT (subject, ccy, day, source)
    DO UPDATE SET value = EXCLUDED.value, fetched_at = EXCLUDED.fetched_at;

    PERFORM wealth.rebuild_snapshots(p_day, p_today);
END;
$$;

CREATE OR REPLACE FUNCTION wealth.set_manual_price(
    p_holding_id text,
    p_day date,
    p_price numeric,
    p_today date,
    p_recorded_at timestamptz
) RETURNS void
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = wealth, activity, pg_temp
AS $$
DECLARE
    v_h record;
    v_qty_day numeric;
    v_qty_today numeric;
BEGIN
    PERFORM pg_advisory_xact_lock(hashtext('wealth.snapshot'));
    IF p_price IS NULL OR p_price = 'NaN'::numeric OR p_price = 'Infinity'::numeric OR p_price = '-Infinity'::numeric
       OR p_price <= 0 OR p_price > 99999999 OR scale(p_price) > 8 OR p_price <> round(p_price, 8)
    THEN
        RAISE EXCEPTION 'invalid price';
    END IF;
    IF p_day IS NULL OR p_today IS NULL OR p_recorded_at IS NULL OR p_day > p_today THEN
        RAISE EXCEPTION 'invalid price date';
    END IF;

    SELECT * INTO v_h FROM wealth.holding WHERE id = p_holding_id;
    IF NOT FOUND OR v_h.kind <> 'market' OR (v_h.closed_on IS NOT NULL AND v_h.closed_on <= p_today) THEN
        RAISE EXCEPTION 'holding not found or ineligible';
    END IF;
    IF p_day < v_h.opened_on THEN
        RAISE EXCEPTION 'price date precedes opened_on';
    END IF;

    SELECT p.quantity INTO v_qty_day
    FROM wealth.position p WHERE p.holding_id = v_h.id AND p.as_of <= p_day ORDER BY p.as_of DESC LIMIT 1;
    SELECT p.quantity INTO v_qty_today
    FROM wealth.position p WHERE p.holding_id = v_h.id AND p.as_of <= p_today ORDER BY p.as_of DESC LIMIT 1;
    IF v_qty_day IS NULL OR v_qty_day <= 0 OR v_qty_today IS NULL OR v_qty_today <= 0 THEN
        RAISE EXCEPTION 'holding has no live position on requested dates';
    END IF;

    INSERT INTO wealth.valuation (subject, ccy, day, source, value, fetched_at)
    VALUES ('px:' || v_h.symbol, v_h.ccy, p_day, 'manual', p_price, p_recorded_at)
    ON CONFLICT (subject, ccy, day, source)
    DO UPDATE SET value = EXCLUDED.value, fetched_at = EXCLUDED.fetched_at;

    PERFORM wealth.rebuild_snapshots(p_day, p_today);
END;
$$;

-- ============================================================================
-- Grants and default privileges (§3.2, line for line)
-- ============================================================================

REVOKE ALL ON ALL FUNCTIONS IN SCHEMA activity, wealth FROM PUBLIC;
ALTER DEFAULT PRIVILEGES FOR ROLE penatia_insights_owner REVOKE EXECUTE ON FUNCTIONS FROM PUBLIC;

ALTER DEFAULT PRIVILEGES FOR ROLE penatia_insights_owner IN SCHEMA activity, ledger, wealth
    GRANT SELECT ON TABLES TO insights_web;
ALTER DEFAULT PRIVILEGES FOR ROLE penatia_insights_owner IN SCHEMA ledger
    GRANT USAGE, SELECT ON SEQUENCES TO insights_web;

-- insights_web
GRANT USAGE ON SCHEMA activity, ledger, wealth TO insights_web;
GRANT SELECT ON activity.source, activity.repo, activity.budget, activity.setting,
    activity.bill, activity.observation, activity.coverage, activity.event TO insights_web;
GRANT EXECUTE ON FUNCTION activity.bill_schedule(date, date) TO insights_web;
GRANT EXECUTE ON FUNCTION activity.bill_due_dates(date, date, text, int, int, date, date) TO insights_web;
GRANT EXECUTE ON FUNCTION activity.event_link(text, text, text, text, jsonb) TO insights_web;

GRANT SELECT ON ledger.category TO insights_web;
GRANT SELECT, UPDATE ON ledger.state TO insights_web;
GRANT SELECT, INSERT, UPDATE ON ledger.transaction, ledger.rule, ledger.import_batch TO insights_web;
GRANT SELECT, INSERT ON ledger.duplicate_pair TO insights_web;
GRANT SELECT, INSERT, UPDATE, DELETE ON ledger.subscription_decision TO insights_web;
GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA ledger TO insights_web;

GRANT SELECT ON wealth.account, wealth.holding, wealth.position, wealth.valuation, wealth.snapshot TO insights_web;
GRANT EXECUTE ON FUNCTION wealth.set_manual_balance(text, date, numeric, date, timestamptz) TO insights_web;
GRANT EXECUTE ON FUNCTION wealth.set_manual_price(text, date, numeric, date, timestamptz) TO insights_web;
GRANT EXECUTE ON FUNCTION wealth.ensure_snapshots(date) TO insights_web;

-- insights_config
GRANT USAGE ON SCHEMA activity, wealth TO insights_config;
GRANT SELECT ON activity.source TO insights_config;
GRANT UPDATE (configured, interval_s, lag_s, estimated, note) ON activity.source TO insights_config;
GRANT SELECT, INSERT, UPDATE ON activity.repo, activity.budget, activity.setting TO insights_config;
GRANT SELECT, INSERT, UPDATE, DELETE ON activity.bill TO insights_config;
GRANT SELECT, INSERT, UPDATE ON wealth.account, wealth.holding, wealth.position TO insights_config;
GRANT EXECUTE ON FUNCTION wealth.refresh_after_config(date) TO insights_config;

-- insights_collector
GRANT USAGE ON SCHEMA activity, wealth TO insights_collector;
GRANT SELECT ON activity.source TO insights_collector;
GRANT UPDATE (
    cursor, backfill_cursor, last_attempt_at, last_success_at, last_failure_at,
    last_incomplete_at, next_attempt_at, data_as_of, covered_through,
    last_error_kind, last_error_status, last_error
) ON activity.source TO insights_collector;
GRANT SELECT ON activity.repo, activity.budget, activity.setting, activity.bill TO insights_collector;
GRANT SELECT, INSERT, UPDATE, DELETE ON activity.observation, activity.coverage TO insights_collector;
GRANT SELECT, INSERT, UPDATE ON activity.event TO insights_collector;
GRANT EXECUTE ON FUNCTION activity.bill_schedule(date, date) TO insights_collector;
GRANT EXECUTE ON FUNCTION activity.bill_due_dates(date, date, text, int, int, date, date) TO insights_collector;
GRANT EXECUTE ON FUNCTION activity.event_link(text, text, text, text, jsonb) TO insights_collector;
GRANT SELECT ON wealth.account, wealth.holding, wealth.position TO insights_collector;
GRANT EXECUTE ON FUNCTION wealth.put_price(text, date, text, numeric, text, timestamptz) TO insights_collector;
GRANT EXECUTE ON FUNCTION wealth.rebuild_snapshots(date, date) TO insights_collector;

RESET ROLE;
