-- Penatia · schema `telemetry`: time series. No foreign keys.
--
-- A shell: the table, its day partitions and the rollup tables exist; the
-- writer (COPY), the rollup jobs and the retention job are not written yet.

SET ROLE penatia_telemetry;

-- Raw samples. `metric_id` is `app.capabilities.id`. `value` is a number:
-- booleans are 0/1, enums their integer code; text has no encoding here yet.
CREATE TABLE telemetry.telemetry (
    ts        timestamptz NOT NULL,
    device_id bigint NOT NULL,
    metric_id bigint NOT NULL,
    value     double precision NOT NULL
) PARTITION BY RANGE (ts);

CREATE INDEX telemetry_ts_brin ON telemetry.telemetry USING brin (ts);
CREATE INDEX telemetry_series ON telemetry.telemetry (device_id, metric_id, ts);

-- A row whose timestamp has no day partition (a wrong clock, a late sample)
-- lands here instead of failing the whole COPY batch.
CREATE TABLE telemetry.telemetry_default PARTITION OF telemetry.telemetry DEFAULT;

-- Create the partition for one UTC day: `telemetry_YYYYMMDD`. The core
-- scheduler calls this ahead of time (no pg_partman, no pg_cron). It takes a
-- lock on the parent, and fails if the default partition already holds rows
-- for that day.
CREATE FUNCTION telemetry.ensure_partition(day date) RETURNS text
    LANGUAGE plpgsql AS
$$
DECLARE
    name text := 'telemetry_' || to_char(day, 'YYYYMMDD');
BEGIN
    EXECUTE format(
        'CREATE TABLE IF NOT EXISTS telemetry.%I PARTITION OF telemetry.telemetry
             FOR VALUES FROM (%L) TO (%L)',
        name,
        day::timestamp AT TIME ZONE 'UTC',
        (day + 1)::timestamp AT TIME ZONE 'UTC');
    RETURN name;
END
$$;

-- Retention: drop the partition, never delete rows.
CREATE FUNCTION telemetry.drop_partition(day date) RETURNS void
    LANGUAGE plpgsql AS
$$
BEGIN
    EXECUTE format('DROP TABLE IF EXISTS telemetry.%I', 'telemetry_' || to_char(day, 'YYYYMMDD'));
END
$$;

-- Rollups, derived from raw. 1-minute is kept a year and partitioned by month
-- so it too expires by DROP; 1-hour is kept.
CREATE TABLE telemetry.telemetry_1m (
    bucket    timestamptz NOT NULL,
    device_id bigint NOT NULL,
    metric_id bigint NOT NULL,
    samples   integer NOT NULL,
    min       double precision NOT NULL,
    max       double precision NOT NULL,
    sum       double precision NOT NULL,
    PRIMARY KEY (device_id, metric_id, bucket)
) PARTITION BY RANGE (bucket);
CREATE TABLE telemetry.telemetry_1m_default PARTITION OF telemetry.telemetry_1m DEFAULT;

CREATE TABLE telemetry.telemetry_1h (
    bucket    timestamptz NOT NULL,
    device_id bigint NOT NULL,
    metric_id bigint NOT NULL,
    samples   integer NOT NULL,
    min       double precision NOT NULL,
    max       double precision NOT NULL,
    sum       double precision NOT NULL,
    PRIMARY KEY (device_id, metric_id, bucket)
);

RESET ROLE;
