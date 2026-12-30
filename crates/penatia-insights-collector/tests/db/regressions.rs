//! Cases of the first version of the database suite, run against the current code. Where an
//! expectation differs from that version, a comment gives the reason.

use super::*;

/// Bill `test-30` (§8.9): posting, rerun, posted-row and version guards, removal, successor, and
/// posting before and after an amount change.
#[tokio::test]
async fn fixed_bill_posting_guards_removal_and_successor() {
    with_test_db("bill30", true, |db, _ctl| async move {
        let col = pg_connect(&db.collector_url()).await;
        let cfg = pg_connect(&db.config_url()).await;
        let owner = db.connect_owner().await;
        // 3. Bill test-30 posting, rerun idempotency, removal, and edit guards (§8.9).
        let mut cfg_store = ConfigStore::connect(&db.config_url(), fast_startup())
            .await
            .unwrap();
        let mut col_store = CollectorStore::connect(&db.collector_url(), fast_startup())
            .await
            .unwrap();

        let t30_toml = r#"
    [fixed]
    enabled = true

    [[bill]]
    id = "test-30"
    name = "Test 30"
    starts_on = "2026-01-01"
    amount = "10.00"
    ccy = "USD"
    interval = "monthly"
    day_of_month = 30
    "#;
        let parsed = InsightsConfig::parse_and_validate(t30_toml).unwrap().0;
        let at_dec28 = parse_rfc3339("2026-12-28T00:00:00Z").unwrap();
        cfg_store.sync_config(&parsed, at_dec28).await.unwrap();

        let next_slot = compute_next_slot(SourceId::Fixed, at_dec28, 480, 0);
        let inserted1 = col_store
            .post_fixed_bills(at_dec28, next_slot, None)
            .await
            .unwrap();
        assert_eq!(inserted1, 11); // 30 Jan, 28 Feb, 30 Mar .. 30 Nov (NOT 30 Dec!)

        // Rerun at a later instant inserts 0 and preserves fetched_at!
        let at_later = parse_rfc3339("2026-12-28T01:00:00Z").unwrap();
        let inserted2 = col_store
            .post_fixed_bills(at_later, next_slot, None)
            .await
            .unwrap();
        assert_eq!(inserted2, 0);
        let fetched_at: String = owner
            .query_one(
                "SELECT to_char(fetched_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')
                 FROM activity.observation WHERE source = 'fixed' AND entity = 'test-30' AND day = '2026-02-28'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(fetched_at, "2026-12-28T00:00:00Z");

        // Guard: reject UPDATE/DELETE of posted fixed observations.
        assert!(
            col.batch_execute("UPDATE activity.observation SET value = 99.00 WHERE source = 'fixed' AND entity = 'test-30'")
                .await
                .is_err()
        );
        assert!(
            col.batch_execute(
                "DELETE FROM activity.observation WHERE source = 'fixed' AND entity = 'test-30'"
            )
            .await
            .is_err()
        );
        // Guard: reject ID change on bill.
        assert!(
            cfg.batch_execute("UPDATE activity.bill SET id = 'renamed' WHERE id = 'test-30'")
                .await
                .is_err()
        );
        // Guard: changing amount of posted version is rejected by sync-config.
        let edited_posted = t30_toml.replace("10.00", "15.00");
        let parsed_bad = InsightsConfig::parse_and_validate(&edited_posted)
            .unwrap()
            .0;
        assert!(cfg_store.sync_config(&parsed_bad, at_dec28).await.is_err());

        // Removing test-30 from config on 28 Dec end-dates it to 2026-12-28 and keeps 11 posted rows.
        let empty_bills = "[fixed]\nenabled = true\n";
        let parsed_removed = InsightsConfig::parse_and_validate(empty_bills).unwrap().0;
        cfg_store
            .sync_config(&parsed_removed, at_dec28)
            .await
            .unwrap();
        let ends_on: String = owner
            .query_one(
                "SELECT ends_on::text FROM activity.bill WHERE id = 'test-30'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(ends_on, "2026-12-28");
        let kept: i64 = owner
            .query_one(
                "SELECT count(*) FROM activity.observation WHERE source = 'fixed' AND entity = 'test-30'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(kept, 11);
        let count_dec30: i64 = col
            .query_one(
                "SELECT count(*) FROM activity.bill_schedule('2026-12-30', '2027-01-31') WHERE bill_id = 'test-30'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(count_dec30, 0);

        // New successor version starting 2027-01-01 is accepted, and deleting an unstarted version succeeds.
        let with_successor = r#"
    [fixed]
    enabled = true

    [[bill]]
    id = "test-30"
    name = "Test 30"
    starts_on = "2026-01-01"
    ends_on = "2026-12-28"
    amount = "10.00"
    ccy = "USD"
    interval = "monthly"
    day_of_month = 30

    [[bill]]
    id = "test-30"
    name = "Test 30"
    starts_on = "2027-01-01"
    amount = "15.00"
    ccy = "USD"
    interval = "monthly"
    day_of_month = 30
    "#;
        let parsed_succ = InsightsConfig::parse_and_validate(with_successor)
            .unwrap()
            .0;
        cfg_store.sync_config(&parsed_succ, at_dec28).await.unwrap();
        // Removing the unstarted 2027-01-01 version deletes it cleanly.
        cfg_store
            .sync_config(&parsed_removed, at_dec28)
            .await
            .unwrap();
        let count_2027: i64 = owner
            .query_one(
                "SELECT count(*) FROM activity.bill WHERE id = 'test-30' AND starts_on = '2027-01-01'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(count_2027, 0);

        // Guard: reject deleting a started but unposted version.
        cfg.batch_execute(
            "INSERT INTO activity.bill (id, starts_on, name, amount, ccy, interval, day_of_month)
             VALUES ('started-unposted', '2026-12-01', 'SU', 5.00, 'USD', 'monthly', 29);
             SELECT set_config('penatia.bill_today', '2026-12-28', false);",
        )
        .await
        .unwrap();
        assert!(
            cfg.batch_execute("DELETE FROM activity.bill WHERE id = 'started-unposted'")
                .await
                .is_err()
        );

        // 4. Concurrency race: first posting vs amount change in BOTH orders (§8.9).
        // Order A: posting wins -> edit fails.
        owner
            .batch_execute("TRUNCATE activity.observation, activity.coverage, activity.bill;")
            .await
            .unwrap();
        let race_a_initial = r#"
    [fixed]
    enabled = true

    [[bill]]
    id = "race-a"
    name = "Race A"
    starts_on = "2026-12-01"
    amount = "10.00"
    ccy = "USD"
    interval = "monthly"
    day_of_month = 5
    "#;
        let race_a_edit = race_a_initial.replace("10.00", "12.00");
        cfg_store
            .sync_config(
                &InsightsConfig::parse_and_validate(race_a_initial)
                    .unwrap()
                    .0,
                at_dec28,
            )
            .await
            .unwrap();
        col_store
            .post_fixed_bills(at_dec28, next_slot, None)
            .await
            .unwrap();
        assert!(
            cfg_store
                .sync_config(
                    &InsightsConfig::parse_and_validate(&race_a_edit).unwrap().0,
                    at_dec28
                )
                .await
                .is_err()
        );

        // Order B: edit wins -> posting inserts exactly one charge at the new amount.
        owner
            .batch_execute("TRUNCATE activity.observation, activity.coverage, activity.bill;")
            .await
            .unwrap();
        cfg_store
            .sync_config(
                &InsightsConfig::parse_and_validate(race_a_initial)
                    .unwrap()
                    .0,
                at_dec28,
            )
            .await
            .unwrap();
        cfg_store
            .sync_config(
                &InsightsConfig::parse_and_validate(&race_a_edit).unwrap().0,
                at_dec28,
            )
            .await
            .unwrap();
        let inserted_b = col_store
            .post_fixed_bills(at_dec28, next_slot, None)
            .await
            .unwrap();
        assert_eq!(inserted_b, 1);
        let posted_amt: String = owner
            .query_one(
                "SELECT value::text FROM activity.observation WHERE source = 'fixed' AND entity = 'race-a' AND day = '2026-12-05'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(posted_amt, "12.00");
    })
    .await;
}

/// Activation, idempotent reruns, replacement, first failure and credential loss.
#[tokio::test]
async fn activation_idempotency_replacement_and_first_failure() {
    with_test_db("activation", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let http = build_offline_client(Duration::from_secs(5)).unwrap();
        let (_tx, cancel) = watch::channel(false);
        let mut cfg_store = ConfigStore::connect(&db.config_url(), fast_startup())
            .await
            .unwrap();
        let mut col_store = CollectorStore::connect(&db.collector_url(), fast_startup())
            .await
            .unwrap();

        // 1. Missing required secret at sync-config -> configured = false, runner skips with 0 HTTP requests.
        let missing_gh_toml = fixture_config_toml(&dir, false);
        let cfg_missing = InsightsConfig::parse_and_validate(&missing_gh_toml)
            .unwrap()
            .0;
        let t0 = parse_rfc3339("2025-12-01T00:00:00Z").unwrap();
        cfg_store.sync_config(&cfg_missing, t0).await.unwrap();

        let gh_row = col_store.load_source(SourceId::Github).await.unwrap();
        assert!(!gh_row.configured);

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_c = hits.clone();
        let stub_zero = spawn_stub(Router::new().fallback(move || {
            let h = hits_c.clone();
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                StatusCode::OK
            }
        }))
        .await;
        let mut ep = ProviderEndpoints::offline_unconfigured();
        ep.set_loopback_override(SourceId::Github, &stub_zero)
            .unwrap();
        let outcome = run_once(
            &mut col_store,
            &http,
            &cfg_missing,
            &ep,
            &FixedClock(parse_rfc3339("2026-12-28T01:05:00Z").unwrap()),
            test_runner_opts(),
            SourceId::Github,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(outcome, RunOutcome::SkippedUnconfigured);
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // 2. Activate OpenRouter, run successfully twice (idempotency), then vanish an entity on window replace.
        let mode = Arc::new(AtomicUsize::new(0));
        let mode_c = mode.clone();
        let or_stub = spawn_stub(Router::new().route(
            "/api/v1/activity",
            get(move || {
                let m = mode_c.load(Ordering::SeqCst);
                async move {
                    match m {
                        0 => (
                            StatusCode::OK,
                            r#"{"data":[{"date":"2026-12-27","model":"m1","usage":1.20},{"date":"2026-12-27","model":"m2","usage":0.30}]}"#,
                        )
                            .into_response(),
                        1 => (
                            StatusCode::OK,
                            r#"{"data":[{"date":"2026-12-27","model":"m1","usage":1.25}]}"#,
                        )
                            .into_response(),
                        _ => (StatusCode::INTERNAL_SERVER_ERROR, "upstream error").into_response(),
                    }
                }
            }),
        ))
        .await;
        ep.set_loopback_override(SourceId::OpenRouter, &or_stub)
            .unwrap();
        let t_run = parse_rfc3339("2026-12-28T01:00:00Z").unwrap();
        assert_eq!(
            run_once(
                &mut col_store,
                &http,
                &cfg_missing,
                &ep,
                &FixedClock(t_run),
                test_runner_opts(),
                SourceId::OpenRouter,
                &cancel,
            )
            .await
            .unwrap(),
            RunOutcome::Succeeded
        );
        // Repeat identically -> idempotent.
        assert_eq!(
            run_once(
                &mut col_store,
                &http,
                &cfg_missing,
                &ep,
                &FixedClock(t_run),
                test_runner_opts(),
                SourceId::OpenRouter,
                &cancel,
            )
            .await
            .unwrap(),
            RunOutcome::Succeeded
        );
        let owner = db.connect_owner().await;
        let count_m2_before: i64 = owner
            .query_one(
                "SELECT count(*) FROM activity.observation WHERE source = 'openrouter' AND entity = 'm2' AND day = '2026-12-27'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(count_m2_before, 1);

        // Mode 1: m2 vanished -> window replacement removes m2.
        mode.store(1, Ordering::SeqCst);
        assert_eq!(
            run_once(
                &mut col_store,
                &http,
                &cfg_missing,
                &ep,
                &FixedClock(t_run),
                test_runner_opts(),
                SourceId::OpenRouter,
                &cancel,
            )
            .await
            .unwrap(),
            RunOutcome::Succeeded
        );
        let count_m2_after: i64 = owner
            .query_one(
                "SELECT count(*) FROM activity.observation WHERE source = 'openrouter' AND entity = 'm2' AND day = '2026-12-27'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(count_m2_after, 0);

        // 3. Failure preserves last good observations/coverage and sets last_failure_at (NOT last_incomplete_at).
        mode.store(2, Ordering::SeqCst);
        let t_fail = parse_rfc3339("2026-12-29T01:00:00Z").unwrap();
        assert_eq!(
            run_once(
                &mut col_store,
                &http,
                &cfg_missing,
                &ep,
                &FixedClock(t_fail),
                test_runner_opts(),
                SourceId::OpenRouter,
                &cancel,
            )
            .await
            .unwrap(),
            RunOutcome::Failed
        );
        let or_after_fail = col_store.load_source(SourceId::OpenRouter).await.unwrap();
        assert_eq!(or_after_fail.last_failure_at, Some(t_fail));
        assert!(or_after_fail.last_incomplete_at.is_none());
        assert_eq!(or_after_fail.last_success_at, Some(t_run));
        let m1_val: String = owner
            .query_one(
                "SELECT value::text FROM activity.observation WHERE source = 'openrouter' AND entity = 'm1' AND day = '2026-12-27'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(m1_val, "1.25");

        // 4. Losing required credential AFTER activation -> auth failure with zero network requests.
        let or_secret_path = dir.path().join("openrouter");
        fs::remove_file(&or_secret_path).unwrap();
        let t_cred_loss = parse_rfc3339("2026-12-29T02:00:00Z").unwrap();
        assert_eq!(
            run_once(
                &mut col_store,
                &http,
                &cfg_missing,
                &ep,
                &FixedClock(t_cred_loss),
                test_runner_opts(),
                SourceId::OpenRouter,
                &cancel,
            )
            .await
            .unwrap(),
            RunOutcome::Failed
        );
        let err_kind: String = owner
            .query_one(
                "SELECT last_error_kind FROM activity.source WHERE id = 'openrouter'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(err_kind, "auth");

        // 5. Page 2 of 3 fails on Anthropic -> staged rows discarded, last_failure_at set, last_incomplete_at NULL.
        let ant_p2_stub = spawn_stub(Router::new().route(
            "/v1/organizations/cost_report",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                if q.get("page").map(String::as_str) == Some("p2") {
                    (StatusCode::INTERNAL_SERVER_ERROR, "page 2 died").into_response()
                } else {
                    (
                        StatusCode::OK,
                        r#"{"has_more":true,"next_page":"p2","data":[{"starting_at":"2026-12-27T00:00:00Z","results":[{"amount":"500","currency":"USD","model":"claude-opus"}]}]}"#,
                    )
                        .into_response()
                }
            }),
        ))
        .await;
        ep.set_loopback_override(SourceId::Anthropic, &ant_p2_stub)
            .unwrap();
        let t_ant_fail = parse_rfc3339("2026-12-28T01:02:00Z").unwrap();
        assert_eq!(
            run_once(
                &mut col_store,
                &http,
                &cfg_missing,
                &ep,
                &FixedClock(t_ant_fail),
                test_runner_opts(),
                SourceId::Anthropic,
                &cancel,
            )
            .await
            .unwrap(),
            RunOutcome::Failed
        );
        let ant_obs_count: i64 = owner
            .query_one(
                "SELECT count(*) FROM activity.observation WHERE source = 'anthropic'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(ant_obs_count, 0, "first failure must write no observations");
        let ant_cov_count: i64 = owner
            .query_one(
                "SELECT count(*) FROM activity.coverage WHERE source = 'anthropic'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(ant_cov_count, 0, "first failure must write no coverage");
        let ant_row = col_store.load_source(SourceId::Anthropic).await.unwrap();
        assert!(ant_row.last_failure_at.is_some());
        assert!(ant_row.last_incomplete_at.is_none());
    })
    .await;
}

/// First incomplete run, a complete day under later incomplete runs, and an isolated backfill.
#[tokio::test]
async fn first_incomplete_run_and_isolated_backfill() {
    with_test_db("firstinc", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let http = build_offline_client(Duration::from_secs(5)).unwrap();
        let (_tx, cancel) = watch::channel(false);
        let cfg_missing = InsightsConfig::parse_and_validate(&fixture_config_toml(&dir, false))
            .unwrap()
            .0;
        ConfigStore::connect(&db.config_url(), fast_startup())
            .await
            .unwrap()
            .sync_config(&cfg_missing, parse_rfc3339("2025-12-01T00:00:00Z").unwrap())
            .await
            .unwrap();
        let mut col_store = CollectorStore::connect(&db.collector_url(), fast_startup())
            .await
            .unwrap();
        let owner = db.connect_owner().await;
        let mut ep = ProviderEndpoints::offline_unconfigured();

        // The provider leaves out the bucket of 27 Dec (and later of 26 Dec). The first version
        // used an `incomplete` flag that OpenAI does not have.
        let omit_26 = Arc::new(AtomicBool::new(false));
        let omit = omit_26.clone();
        let stub = spawn_stub(
            Router::new()
                .route(
                    "/v1/organization/costs",
                    get(move |Query(q): Query<HashMap<String, String>>| {
                        let omit_26 = omit.load(Ordering::SeqCst);
                        async move {
                            openai_page(&q, |day| match format_date(day).as_str() {
                                "2026-12-27" => None,
                                "2026-12-26" if omit_26 => None,
                                _ => Some(serde_json::json!([])),
                            })
                        }
                    }),
                )
                .route(
                    "/v1/organization/usage/completions",
                    get(openai_empty_usage),
                )
                .route(
                    "/v1/organization/usage/embeddings",
                    get(openai_empty_usage),
                ),
        )
        .await;
        ep.set_loopback_override(SourceId::OpenAi, &stub).unwrap();
        let t_oai_inc = parse_rfc3339("2026-12-28T01:02:00Z").unwrap();
        assert_eq!(
            run_once(
                &mut col_store,
                &http,
                &cfg_missing,
                &ep,
                &FixedClock(t_oai_inc),
                test_runner_opts(),
                SourceId::OpenAi,
                &cancel,
            )
            .await
            .unwrap(),
            RunOutcome::Incomplete
        );
        let oai_row = col_store.load_source(SourceId::OpenAi).await.unwrap();
        assert_eq!(oai_row.last_incomplete_at, Some(t_oai_inc));
        assert!(oai_row.last_success_at.is_none());
        assert_eq!(
            text(
                &owner,
                "SELECT reason FROM activity.coverage WHERE source = 'openai' AND day = '2026-12-27'"
            )
            .await
            .as_deref(),
            Some("incomplete")
        );

        // Pre-existing `complete` day (2026-12-26) stays untouched when a later run returns Incomplete!
        owner
            .batch_execute(
                "INSERT INTO activity.observation (source, metric, entity, day, value, unit, estimated, fetched_at)
                 VALUES ('openai', 'cost', 'gpt-5', '2026-12-26', 9.99, 'USD', false, '2026-12-27T01:02:00Z');
                 INSERT INTO activity.coverage (source, day, state, reason, fetched_at)
                 VALUES ('openai', '2026-12-26', 'complete', NULL, '2026-12-27T01:02:00Z')
                 ON CONFLICT (source, day) DO UPDATE SET state = 'complete', reason = NULL, fetched_at = EXCLUDED.fetched_at;",
            )
            .await
            .unwrap();
        omit_26.store(true, Ordering::SeqCst);
        assert_eq!(
            run_once(
                &mut col_store,
                &http,
                &cfg_missing,
                &ep,
                &FixedClock(t_oai_inc),
                test_runner_opts(),
                SourceId::OpenAi,
                &cancel,
            )
            .await
            .unwrap(),
            RunOutcome::Incomplete
        );
        let kept_state: String = owner
            .query_one(
                "SELECT state FROM activity.coverage WHERE source = 'openai' AND day = '2026-12-26'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(
            kept_state, "complete",
            "complete day must stay untouched on incomplete run"
        );
        let kept_val: String = owner
            .query_one(
                "SELECT value::text FROM activity.observation WHERE source = 'openai' AND entity = 'gpt-5' AND day = '2026-12-26'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(kept_val, "9.99");

        // 7. Backfill moves ONLY backfill_cursor, never live fields, and respects 30d OpenRouter cap.
        let fx_stub = spawn_stub(Router::new().route(
            "/v1/{range}",
            get(|| async { include_str!("../fixtures/fx/rates.json") }),
        ))
        .await;
        ep.set_loopback_override(SourceId::Fx, &fx_stub).unwrap();
        run_backfill(
            &mut col_store,
            &http,
            &cfg_missing,
            &ep,
            &FixedClock(parse_rfc3339("2026-12-27T22:30:00Z").unwrap()),
            test_runner_opts(),
            SourceId::Fx,
            parse_date("2026-12-24").unwrap(),
            parse_date("2026-12-26").unwrap(),
            &cancel,
        )
        .await
        .unwrap();
        let fx_row = col_store.load_source(SourceId::Fx).await.unwrap();
        // A finished range clears its checkpoint, so that the same range can be repaired again.
        assert!(fx_row.backfill_cursor.is_none());
        assert_eq!(
            text(&owner, "SELECT count(*)::text FROM activity.coverage WHERE source = 'fx'")
                .await
                .as_deref(),
            Some("3")
        );
        assert!(fx_row.last_success_at.is_none());
        assert!(fx_row.covered_through.is_none());
        assert!(fx_row.cursor.is_none());
        assert!(fx_row.data_as_of.is_none());
    })
    .await;
}

/// A repository added later is fetched for days collected before it; switching the source off
/// keeps its history.
#[tokio::test]
async fn new_repository_is_fetched_for_earlier_days_and_history_survives_removal() {
    with_test_db("newrepo", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let http = build_offline_client(Duration::from_secs(5)).unwrap();
        let (_tx, cancel) = watch::channel(false);
        let mut cfg_store = ConfigStore::connect(&db.config_url(), fast_startup())
            .await
            .unwrap();
        let mut col_store = CollectorStore::connect(&db.collector_url(), fast_startup())
            .await
            .unwrap();
        let owner = db.connect_owner().await;
        let mut ep = ProviderEndpoints::offline_unconfigured();
        // 8. Adding a new repository triggers re-fetch of earlier covered GitHub days, and
        //    removing a source marks it configured = false while keeping its history.
        let gh_tok_path = write_secret(&dir, "gh_new", "ghp_newrepo_token");
        let gh_v1 = format!(
            r#"
    [github]
    enabled = true
    actor = "fixture"
    pinned_repos = ["fixture/penatia"]

    [[github.owner]]
    login = "fixture"
    token_file = "{gh_tok_path}"
    repos = ["penatia"]
    "#
        );
        let gh_v2 = format!(
            r#"
    [github]
    enabled = true
    actor = "fixture"
    pinned_repos = ["fixture/penatia"]

    [[github.owner]]
    login = "fixture"
    token_file = "{gh_tok_path}"
    repos = ["penatia", "newrepo"]
    "#
        );
        // One commit on 14 Dec in every repository; the list honours the requested range.
        let gh_stub = spawn_stub(
            Router::new()
                .route(
                    "/repos/{owner}/{repo}/commits",
                    get(|Query(q): Query<HashMap<String, String>>| async move {
                        let at = "2026-12-14T10:00:00Z";
                        if q["since"].as_str() <= at && at <= q["until"].as_str() {
                            format!(
                                r#"[{{"sha":"c1","commit":{{"committer":{{"date":"{at}"}}}},"stats":{{"additions":5,"deletions":1}}}}]"#
                            )
                        } else {
                            "[]".to_owned()
                        }
                    }),
                )
                .route("/repos/{owner}/{repo}/pulls", get(|| async { "[]" }))
                .route(
                    "/repos/{owner}/{repo}/actions/runs",
                    get(|| async { r#"{"total_count":0,"workflow_runs":[]}"# }),
                ),
        )
        .await;
        ep.set_loopback_override(SourceId::Github, &gh_stub)
            .unwrap();

        let cfg_gh1 = InsightsConfig::parse_and_validate(&gh_v1).unwrap().0;
        cfg_store
            .sync_config(&cfg_gh1, parse_rfc3339("2025-12-01T00:00:00Z").unwrap())
            .await
            .unwrap();
        // Collected up to 19 Dec before, so the first run fetches only 14 to 20 Dec.
        owner
            .batch_execute(
                "UPDATE activity.source SET last_success_at = '2026-12-19T01:05:00Z', cursor = '{\"last_day\":\"2026-12-19\"}' WHERE id = 'github'",
            )
            .await
            .unwrap();
        assert_eq!(
            run_once(
                &mut col_store,
                &http,
                &cfg_gh1,
                &ep,
                &FixedClock(parse_rfc3339("2026-12-20T01:05:00Z").unwrap()),
                test_runner_opts(),
                SourceId::Github,
                &cancel,
            )
            .await
            .unwrap(),
            RunOutcome::Succeeded
        );
        // Add fixture/newrepo on 28 Dec -> 20 Dec (and 14..19 Dec) become stale for new repo!
        let cfg_gh2 = InsightsConfig::parse_and_validate(&gh_v2).unwrap().0;
        cfg_store
            .sync_config(&cfg_gh2, parse_rfc3339("2026-12-28T01:00:00Z").unwrap())
            .await
            .unwrap();
        let stale_days = col_store.stale_github_days_for_new_repos().await.unwrap();
        assert!(stale_days.contains(&parse_date("2026-12-14").unwrap()));
        assert_eq!(
            run_once(
                &mut col_store,
                &http,
                &cfg_gh2,
                &ep,
                &FixedClock(parse_rfc3339("2026-12-28T01:05:00Z").unwrap()),
                test_runner_opts(),
                SourceId::Github,
                &cancel,
            )
            .await
            .unwrap(),
            RunOutcome::Succeeded
        );
        assert!(
            col_store
                .stale_github_days_for_new_repos()
                .await
                .unwrap()
                .is_empty()
        );
        let newrepo_old_day: i64 = owner
            .query_one(
                "SELECT count(*) FROM activity.observation WHERE source = 'github' AND entity = 'fixture/newrepo' AND day = '2026-12-14'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert!(
            newrepo_old_day > 0,
            "new repo must be backfilled on previously covered days"
        );

        // Removing github from config marks it unconfigured and preserves its history.
        let cfg_off = InsightsConfig::parse_and_validate("").unwrap().0;
        cfg_store
            .sync_config(&cfg_off, parse_rfc3339("2026-12-28T02:00:00Z").unwrap())
            .await
            .unwrap();
        assert!(
            !col_store
                .load_source(SourceId::Github)
                .await
                .unwrap()
                .configured
        );
        let kept_gh_obs: i64 = owner
            .query_one(
                "SELECT count(*) FROM activity.observation WHERE source = 'github'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert!(kept_gh_obs > 0);
    })
    .await;
}

/// Start-up against a database whose role can log in before the schema exists, a disabled login,
/// a wrong password and wrong roles.
#[tokio::test]
async fn startup_waits_for_schema_login_password_and_refuses_owner_role() {
    with_test_db("startwait", false, |db, ctl| async move {
        // 2. Owner URL refused IMMEDIATELY as WrongRole (never connects as owner!).
        let owner_err = CollectorStore::connect(&db.owner_url, fast_startup())
            .await
            .err()
            .expect("owner URL must be rejected");
        assert!(matches!(owner_err, StoreError::WrongRole { .. }));

        // 3. Schema missing (0007 not yet applied, even if role exists with LOGIN): times out cleanly.
        let owner = db.connect_owner().await;
        owner
            .batch_execute(&format!(
                "DO $$ BEGIN
                    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'insights_collector') THEN
                        CREATE ROLE insights_collector LOGIN PASSWORD '{COLLECTOR_PW}';
                    ELSE
                        ALTER ROLE insights_collector LOGIN PASSWORD '{COLLECTOR_PW}';
                    END IF;
                 END $$;"
            ))
            .await
            .unwrap();
        let missing_schema_err = CollectorStore::connect(&db.collector_url(), fast_startup())
            .await
            .err()
            .expect("missing schema must time out");
        assert!(matches!(
            missing_schema_err,
            StoreError::StartupTimeout { .. }
        ));

        // 4. Disabled login (NOLOGIN): retries politely and fails without leaking password.
        owner.batch_execute(INSIGHTS_MIGRATION).await.unwrap();
        ctl.disable_all_logins().await.unwrap();
        let nologin_err = CollectorStore::connect(&db.collector_url(), fast_startup())
            .await
            .err()
            .expect("NOLOGIN must fail");
        assert!(matches!(nologin_err, StoreError::StartupTimeout { .. }));
        assert!(!nologin_err.to_string().contains(COLLECTOR_PW));

        // 5. Wrong password: retries politely and fails without leaking wrong password.
        ctl.enable_test_logins().await;
        let wrong_pw = "SUPER_WRONG_PASSWORD_DO_NOT_ECHO";
        let bad_url = role_url(&db.owner_url, "insights_collector", wrong_pw);
        let bad_pw_err = CollectorStore::connect(&bad_url, fast_startup())
            .await
            .err()
            .expect("wrong password must fail");
        assert!(matches!(bad_pw_err, StoreError::StartupTimeout { .. }));
        assert!(!bad_pw_err.to_string().contains(wrong_pw));

        // 6. Wrong Insights role (insights_config passed to CollectorStore): refused immediately.
        let wrong_role_err = CollectorStore::connect(&db.config_url(), fast_startup())
            .await
            .err()
            .expect("insights_config must be refused by CollectorStore");
        assert!(matches!(wrong_role_err, StoreError::WrongRole { .. }));
    })
    .await;
}

/// OpenRouter serves 30 days, so an older backfill start is clamped; CoinGecko starts today.
#[tokio::test]
async fn backfill_and_first_run_depths_are_clamped() {
    with_test_db("depths", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let http = build_offline_client(Duration::from_secs(5)).unwrap();
        let (_tx, cancel) = watch::channel(false);
        let cfg = InsightsConfig::parse_and_validate(&fixture_config_toml(&dir, true))
            .unwrap()
            .0;
        ConfigStore::connect(&db.config_url(), fast_startup())
            .await
            .unwrap()
            .sync_config(&cfg, parse_rfc3339("2025-12-01T00:00:00Z").unwrap())
            .await
            .unwrap();
        let mut col_store = CollectorStore::connect(&db.collector_url(), fast_startup())
            .await
            .unwrap();
        let owner = db.connect_owner().await;
        let ds = Arc::new(common::fixture_gen::FixtureDataset::generate());
        let stub = spawn_stub(common::fixture_gen::build_section8_router(ds)).await;
        let mut ep = ProviderEndpoints::offline_unconfigured();
        for src in [SourceId::OpenRouter, SourceId::CoinGecko] {
            ep.set_loopback_override(src, &stub).unwrap();
        }
        // Verify fresh-install backfill depth clamping on an empty coverage window:
        // OpenRouter clamps to at most 30 days back from today; CoinGecko live run writes only local today.
        owner
            .batch_execute("TRUNCATE activity.observation, activity.coverage")
            .await
            .unwrap();
        run_backfill(
            &mut col_store,
            &http,
            &cfg,
            &ep,
            &FixedClock(parse_rfc3339("2026-12-28T01:00:00Z").unwrap()),
            test_runner_opts(),
            SourceId::OpenRouter,
            parse_date("2026-01-01").unwrap(),
            parse_date("2026-12-28").unwrap(),
            &cancel,
        )
        .await
        .unwrap();
        let min_or_cov: String = owner
            .query_one(
                "SELECT MIN(day)::text FROM activity.coverage WHERE source = 'openrouter'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(
            min_or_cov, "2026-11-28",
            "OpenRouter backfill must clamp to 30 days max"
        );

        run_once(
            &mut col_store,
            &http,
            &cfg,
            &ep,
            &FixedClock(parse_rfc3339("2026-12-27T23:00:00Z").unwrap()),
            test_runner_opts(),
            SourceId::CoinGecko,
            &cancel,
        )
        .await
        .unwrap();
        let cg_cov_days: i64 = owner
            .query_one(
                "SELECT count(*) FROM activity.coverage WHERE source = 'coingecko'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(
            cg_cov_days, 1,
            "CoinGecko fresh run collects only local today"
        );
    })
    .await;
}
