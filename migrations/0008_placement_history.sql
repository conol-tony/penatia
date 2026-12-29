-- Penatia · placement history intervals, cutover metadata, explicit unknown gaps,
-- and device removal timestamps (penatia#21).
-- Forward-only and idempotent (safe under public.penatia_migrations or direct re-run).

-- Capture the 0005 migration timestamp as the migration owner before switching to
-- penatia_app (which has no SELECT privilege on public.penatia_migrations).
DO $$
DECLARE
    v_m0005 timestamptz;
BEGIN
    PERFORM set_config('penatia.m0005_applied_at', '', true);
    IF to_regclass('public.penatia_migrations') IS NOT NULL THEN
        EXECUTE 'SELECT applied_at FROM public.penatia_migrations WHERE name = ''0005_locations.sql'''
            INTO v_m0005;
        IF v_m0005 IS NOT NULL THEN
            PERFORM set_config(
                'penatia.m0005_applied_at',
                to_char(
                    v_m0005 AT TIME ZONE 'UTC',
                    'YYYY-MM-DD"T"HH24:MI:SS.US"Z"'
                ),
                true
            );
        END IF;
    END IF;
END
$$;

SET ROLE penatia_app;

-- Assigned device placement intervals [from_at, to_at).
-- No foreign keys to sites/rooms so intervals outlive deleted places.
CREATE TABLE IF NOT EXISTS app.device_placements (
    id            bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    device_id     bigint NOT NULL REFERENCES app.devices (id),
    site_id       bigint NOT NULL,
    room_id       bigint,
    from_at       timestamptz NOT NULL,
    to_at         timestamptz,
    from_revision bigint,
    to_revision   bigint,
    provenance    text NOT NULL
                  CHECK (provenance IN ('audit', 'live', 'observed_at_cutover')),
    CHECK (to_at IS NULL OR to_at > from_at),
    CHECK (from_revision IS NOT NULL OR provenance = 'observed_at_cutover')
);

CREATE UNIQUE INDEX IF NOT EXISTS device_placements_open
    ON app.device_placements (device_id)
    WHERE to_at IS NULL;

CREATE INDEX IF NOT EXISTS device_placements_place_from
    ON app.device_placements (site_id, room_id, from_at);

CREATE INDEX IF NOT EXISTS device_placements_device_from
    ON app.device_placements (device_id, from_at);

-- Singleton cutover and history-start metadata. Written once.
CREATE TABLE IF NOT EXISTS app.placement_history_start (
    id                 boolean PRIMARY KEY DEFAULT true CHECK (id),
    known_since        timestamptz NOT NULL,
    cutover_at         timestamptz NOT NULL,
    known_since_source text NOT NULL
                       CHECK (known_since_source IN ('migration_record', 'cutover'))
);

-- Durable removal timestamps for retired devices (placed or unassigned).
CREATE TABLE IF NOT EXISTS app.device_removals (
    device_id  bigint PRIMARY KEY REFERENCES app.devices (id),
    removed_at timestamptz,
    provenance text NOT NULL CHECK (provenance IN ('recorded', 'audit', 'legacy')),
    CHECK ((removed_at IS NULL) = (provenance = 'legacy'))
);

-- Persisted reconciliation gaps where placement cannot be proven from audit.
CREATE TABLE IF NOT EXISTS app.placement_unknown (
    device_id bigint NOT NULL REFERENCES app.devices (id),
    from_at   timestamptz NOT NULL,
    to_at     timestamptz NOT NULL,
    PRIMARY KEY (device_id, from_at),
    CHECK (from_at < to_at)
);

-- Record history start and backfill intervals/removals/gaps exactly once.
DO $$
DECLARE
    v_cutover_at     timestamptz := date_trunc('milliseconds', clock_timestamp());
    v_m0005_text     text := NULLIF(current_setting('penatia.m0005_applied_at', true), '');
    v_known_since    timestamptz;
    v_source         text;
    v_inserted       boolean := false;
    v_dev            record;
    v_ev             record;
    v_created_ms     timestamptz;
    v_known_from     timestamptz;
    v_obs_at         timestamptz;
    v_clean          boolean;
    v_has_open       boolean;
    v_open_site      bigint;
    v_open_room      bigint;
    v_open_from      timestamptz;
    v_open_rev       bigint;
    v_cur_site       bigint;
    v_cur_room       bigint;
    v_last_at        timestamptz;
    v_saw_retired      boolean;
    v_retired_at       timestamptz;
    v_audit_retired_at timestamptz;
    v_ev_at            timestamptz;
    v_before_site    bigint;
    v_before_room    bigint;
    v_after_site     bigint;
    v_after_room     bigint;
    v_ord            integer;
    v_last_boundary  timestamptz;
BEGIN
    IF v_m0005_text IS NOT NULL THEN
        v_known_since := v_m0005_text::timestamptz;
        v_source := 'migration_record';
        IF v_cutover_at < v_known_since THEN
            v_cutover_at := v_known_since;
        END IF;
    ELSE
        v_known_since := v_cutover_at;
        v_source := 'cutover';
    END IF;

    INSERT INTO app.placement_history_start (id, known_since, cutover_at, known_since_source)
    VALUES (true, v_known_since, v_cutover_at, v_source)
    ON CONFLICT (id) DO NOTHING
    RETURNING true INTO v_inserted;

    -- Idempotent re-run: singleton already existed, so backfill already completed.
    IF NOT COALESCE(v_inserted, false) THEN
        RETURN;
    END IF;

    CREATE TEMP TABLE _penatia_m0008_stage (
        ord           integer NOT NULL,
        site_id       bigint NOT NULL,
        room_id       bigint,
        from_at       timestamptz NOT NULL,
        to_at         timestamptz NOT NULL,
        from_revision bigint NOT NULL,
        to_revision   bigint NOT NULL
    ) ON COMMIT DROP;

    FOR v_dev IN
        SELECT id, site_id, room_id, lifecycle, created_at
        FROM app.devices
        ORDER BY id
    LOOP
        TRUNCATE _penatia_m0008_stage;
        v_created_ms := date_trunc('milliseconds', v_dev.created_at);
        v_known_from := GREATEST(date_trunc('milliseconds', v_known_since), v_created_ms);
        v_obs_at := GREATEST(date_trunc('milliseconds', v_cutover_at), v_created_ms);

        v_clean := true;
        v_has_open := false;
        v_open_site := NULL;
        v_open_room := NULL;
        v_open_from := NULL;
        v_open_rev := NULL;
        v_cur_site := NULL;
        v_cur_room := NULL;
        v_last_at := NULL;
        v_saw_retired := false;
        v_retired_at := NULL;
        v_ord := 0;

        FOR v_ev IN
            SELECT seq, at, revision, before_snapshot, after_snapshot, reason
            FROM app.location_audit
            WHERE outcome = 'changed'
              AND op = 'place'
              AND target_kind = 'device'
              AND target_id = v_dev.id
            ORDER BY seq ASC
        LOOP
            v_ev_at := date_trunc('milliseconds', v_ev.at);

            -- Out-of-bounds event: stop before it.
            IF v_ev_at < v_known_from OR v_ev_at > v_obs_at THEN
                v_clean := false;
                EXIT;
            END IF;

            -- Decreasing timestamp: discard conflicting suffix including visits
            -- ending at or after v_ev_at, and stop.
            IF v_last_at IS NOT NULL AND v_ev_at < v_last_at THEN
                v_clean := false;
                DELETE FROM _penatia_m0008_stage WHERE to_at >= v_ev_at;
                v_has_open := false;
                EXIT;
            END IF;

            -- Any event after a retirement event is out of lifetime.
            IF v_saw_retired THEN
                v_clean := false;
                EXIT;
            END IF;

            v_before_site := (v_ev.before_snapshot -> 'site' ->> 'id')::bigint;
            v_before_room := (v_ev.before_snapshot -> 'room' ->> 'id')::bigint;
            v_after_site := (v_ev.after_snapshot -> 'site' ->> 'id')::bigint;
            v_after_room := (v_ev.after_snapshot -> 'room' ->> 'id')::bigint;

            IF (v_before_site IS NULL AND v_before_room IS NOT NULL)
               OR (v_after_site IS NULL AND v_after_room IS NOT NULL)
               OR (v_ev.reason = 'retired' AND (v_after_site IS NOT NULL OR v_after_room IS NOT NULL)) THEN
                v_clean := false;
                EXIT;
            END IF;

            -- Transition must match the replayed current state.
            IF v_before_site IS DISTINCT FROM v_cur_site
               OR v_before_room IS DISTINCT FROM v_cur_room THEN
                v_clean := false;
                EXIT;
            END IF;

            -- Close open visit; drop zero-length intervals.
            IF v_has_open THEN
                IF v_ev_at > v_open_from THEN
                    v_ord := v_ord + 1;
                    INSERT INTO _penatia_m0008_stage
                        (ord, site_id, room_id, from_at, to_at, from_revision, to_revision)
                    VALUES
                        (v_ord, v_open_site, v_open_room, v_open_from, v_ev_at, v_open_rev, v_ev.revision);
                END IF;
                v_has_open := false;
            END IF;

            -- Open new visit when after_snapshot names a site.
            IF v_after_site IS NOT NULL THEN
                v_has_open := true;
                v_open_site := v_after_site;
                v_open_room := v_after_room;
                v_open_from := v_ev_at;
                v_open_rev := v_ev.revision;
            END IF;

            v_cur_site := v_after_site;
            v_cur_room := v_after_room;
            v_last_at := v_ev_at;

            IF v_ev.reason = 'retired' THEN
                v_saw_retired := true;
                v_retired_at := v_ev_at;
            END IF;
        END LOOP;

        -- For every removed device, resolve the latest changed `place` (`reason = 'retired'`)
        -- audit event independently by sequence (whether replay was clean, stopped on a mismatch,
        -- or ran via direct SQL where known_since = cutover_at) so a recorded retirement time
        -- is never lost or downgraded to `legacy`.
        v_audit_retired_at := NULL;
        IF v_dev.lifecycle = 'removed' THEN
            IF v_clean AND v_saw_retired AND v_cur_site IS NULL AND v_cur_room IS NULL THEN
                v_audit_retired_at := v_retired_at;
            ELSE
                SELECT GREATEST(v_created_ms, date_trunc('milliseconds', at))
                INTO v_audit_retired_at
                FROM app.location_audit
                WHERE outcome = 'changed'
                  AND op = 'place'
                  AND target_kind = 'device'
                  AND target_id = v_dev.id
                  AND reason = 'retired'
                  AND date_trunc('milliseconds', at) <= v_obs_at
                ORDER BY seq DESC
                LIMIT 1;

                IF v_audit_retired_at IS NOT NULL THEN
                    DELETE FROM _penatia_m0008_stage WHERE to_at > v_audit_retired_at;
                END IF;
            END IF;
        END IF;

        -- Insert retained positive-duration closed visits from the valid prefix.
        INSERT INTO app.device_placements
            (device_id, site_id, room_id, from_at, to_at, from_revision, to_revision, provenance)
        SELECT v_dev.id, site_id, room_id, from_at, to_at, from_revision, to_revision, 'audit'
        FROM _penatia_m0008_stage
        ORDER BY ord;

        IF v_dev.lifecycle = 'removed' THEN
            IF v_clean AND v_saw_retired AND v_cur_site IS NULL AND v_cur_room IS NULL THEN
                INSERT INTO app.device_removals (device_id, removed_at, provenance)
                VALUES (v_dev.id, v_retired_at, 'audit');
            ELSIF v_audit_retired_at IS NOT NULL THEN
                SELECT COALESCE(MAX(to_at), v_known_from)
                INTO v_last_boundary
                FROM _penatia_m0008_stage;

                IF v_last_boundary < v_audit_retired_at THEN
                    INSERT INTO app.placement_unknown (device_id, from_at, to_at)
                    VALUES (v_dev.id, v_last_boundary, v_audit_retired_at);
                END IF;

                INSERT INTO app.device_removals (device_id, removed_at, provenance)
                VALUES (v_dev.id, v_audit_retired_at, 'audit');
            ELSE
                SELECT COALESCE(MAX(to_at), v_known_from)
                INTO v_last_boundary
                FROM _penatia_m0008_stage;

                IF v_last_boundary < v_obs_at THEN
                    INSERT INTO app.placement_unknown (device_id, from_at, to_at)
                    VALUES (v_dev.id, v_last_boundary, v_obs_at);
                END IF;

                INSERT INTO app.device_removals (device_id, removed_at, provenance)
                VALUES (v_dev.id, NULL, 'legacy');
            END IF;
        ELSE
            IF v_clean
               AND NOT v_saw_retired
               AND v_cur_site IS NOT DISTINCT FROM v_dev.site_id
               AND v_cur_room IS NOT DISTINCT FROM v_dev.room_id THEN
                IF v_has_open THEN
                    INSERT INTO app.device_placements
                        (device_id, site_id, room_id, from_at, to_at, from_revision, to_revision, provenance)
                    VALUES
                        (v_dev.id, v_open_site, v_open_room, v_open_from, NULL, v_open_rev, NULL, 'audit');
                END IF;
            ELSE
                -- Discard open tail, mark reconciliation gap unknown, and observe current placement.
                SELECT COALESCE(MAX(to_at), v_known_from)
                INTO v_last_boundary
                FROM _penatia_m0008_stage;

                IF v_last_boundary < v_obs_at THEN
                    INSERT INTO app.placement_unknown (device_id, from_at, to_at)
                    VALUES (v_dev.id, v_last_boundary, v_obs_at);
                END IF;

                IF v_dev.site_id IS NOT NULL THEN
                    INSERT INTO app.device_placements
                        (device_id, site_id, room_id, from_at, to_at, from_revision, to_revision, provenance)
                    VALUES
                        (v_dev.id, v_dev.site_id, v_dev.room_id, v_obs_at, NULL, NULL, NULL, 'observed_at_cutover');
                END IF;
            END IF;
        END IF;
    END LOOP;
END
$$;

-- Record a removal timestamp atomically when a device is first inserted already
-- `removed` (for example a late declaration arriving after pairing retirement).
-- Installed after the backfill so pre-0008 legacy removals are unaffected, and
-- uses ON CONFLICT DO NOTHING so existing removal rows are never overwritten.
CREATE OR REPLACE FUNCTION app.record_late_device_removal()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF NEW.lifecycle = 'removed' THEN
        INSERT INTO app.device_removals (device_id, removed_at, provenance)
        VALUES (
            NEW.id,
            GREATEST(
                date_trunc('milliseconds', clock_timestamp()),
                date_trunc('milliseconds', NEW.created_at)
            ),
            'recorded'
        )
        ON CONFLICT (device_id) DO NOTHING;
    END IF;
    RETURN NEW;
END;
$$;

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1
        FROM pg_trigger
        WHERE tgname = 'trg_devices_record_late_removal'
          AND tgrelid = 'app.devices'::regclass
    ) THEN
        CREATE TRIGGER trg_devices_record_late_removal
        AFTER INSERT ON app.devices
        FOR EACH ROW
        WHEN (NEW.lifecycle = 'removed')
        EXECUTE FUNCTION app.record_late_device_removal();
    END IF;
END
$$;

RESET ROLE;

-- Location-scoped bucket queries (penatia#21) aggregate every sample of a visit. With
-- `value` in the index they are answered from the index alone, so a request reads only
-- its own series and never the other devices' rows of the same days. The new index has
-- the same key as `telemetry_series` (0003) and serves every query that one served, so
-- it replaces it instead of adding a second index to every insert.
SET ROLE penatia_telemetry;
CREATE INDEX IF NOT EXISTS telemetry_series_value
    ON telemetry.telemetry (device_id, metric_id, ts) INCLUDE (value);
DROP INDEX IF EXISTS telemetry.telemetry_series;
RESET ROLE;

SET ROLE penatia_app;

-- Exact bucket aggregates of one series during one visit `[visit_from, visit_to)`.
-- `bucket_starts` holds the ascending bucket starts; bucket 0 starts at the first one.
-- With `denominator_id` the value is numerator / denominator per pair of samples with
-- the same timestamp and a denominator above zero, formed before aggregation.
-- `total` is a sum so that the caller can merge visits that share a bucket exactly.
-- A function, because PostgreSQL never runs an aggregating LATERAL subquery in a
-- parallel worker, and a PARALLEL SAFE function it does. COST reflects a visit of days.
CREATE OR REPLACE FUNCTION app.place_series_buckets(
    device bigint,
    series_id bigint,
    denominator_id bigint,
    visit_from timestamptz,
    visit_to timestamptz,
    bucket_starts timestamptz[]
) RETURNS TABLE (
    bucket_idx integer,
    total double precision,
    min_val double precision,
    max_val double precision,
    n bigint,
    peak_at bigint,
    last_at bigint
)
    LANGUAGE plpgsql STABLE PARALLEL SAFE ROWS 300 COST 2000000 AS
$$
BEGIN
    IF denominator_id IS NULL THEN
        RETURN QUERY
        SELECT width_bucket(t.ts, bucket_starts) - 1,
               sum(t.value),
               min(t.value),
               max(t.value),
               count(*),
               -- Of equal maxima, the latest: arrays compare by value, then by time.
               round((max(ARRAY[t.value, date_part('epoch', t.ts)]))[2] * 1000)::bigint,
               (extract(epoch FROM max(t.ts)) * 1000)::bigint
        FROM telemetry.telemetry t
        WHERE t.device_id = device
          AND t.metric_id = series_id
          AND t.ts >= visit_from
          AND t.ts <  visit_to
        GROUP BY 1;
    ELSE
        RETURN QUERY
        SELECT width_bucket(p.ts, bucket_starts) - 1,
               sum(p.ratio),
               min(p.ratio),
               max(p.ratio),
               count(*),
               round((max(ARRAY[p.ratio, date_part('epoch', p.ts)]))[2] * 1000)::bigint,
               (extract(epoch FROM max(p.ts)) * 1000)::bigint
        FROM (
            SELECT tn.ts, tn.value / td.value AS ratio
            FROM telemetry.telemetry tn
            JOIN telemetry.telemetry td ON td.ts = tn.ts
            WHERE tn.device_id = device
              AND tn.metric_id = series_id
              AND tn.ts >= visit_from
              AND tn.ts <  visit_to
              AND td.device_id = device
              AND td.metric_id = denominator_id
              AND td.ts >= visit_from
              AND td.ts <  visit_to
              AND td.value > 0
        ) p
        GROUP BY 1;
    END IF;
END;
$$;

RESET ROLE;
