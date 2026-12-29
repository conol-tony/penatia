//! What may move the stored position, and what an accepted gap or a missing holding leaves behind.

use super::outcomes::aws_toml;
use super::recovery::*;
use super::*;
use penatia_insights_collector::types::SourceId::{
    Aws, CoinGecko, Github, OpenAi, OpenRouter, Yahoo,
};

pub(crate) fn accept(source: &str, from: &str, to: &str) -> String {
    format!("[[accepted_gap]]\nsource = \"{source}\"\nfrom = \"{from}\"\nto = \"{to}\"\n")
}

/// The stored rows of one day.
async fn rows_on(rig: &Rig, source: SourceId, days: &str) -> Option<String> {
    text(
        &rig.owner,
        &format!(
            "SELECT string_agg(r, ';' ORDER BY r) FROM (
               SELECT o::text AS r FROM activity.observation o WHERE source = '{source}' AND day {days}
               UNION ALL SELECT c::text FROM activity.coverage c WHERE source = '{source}' AND day {days}) x"
        ),
    )
    .await
}

/// From now on the database refuses a statement that records a failure and moves the cursor.
async fn refuse_cursor_on_failure(rig: &Rig) {
    rig.owner
        .batch_execute(
            "CREATE FUNCTION refuse_cursor() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'a failure moved the cursor from % to %', OLD.cursor, NEW.cursor; END $$;
             CREATE TRIGGER refuse_cursor BEFORE UPDATE ON activity.source FOR EACH ROW
             WHEN (NEW.last_error_kind IS NOT NULL AND NEW.cursor IS DISTINCT FROM OLD.cursor)
             EXECUTE FUNCTION refuse_cursor();",
        )
        .await
        .unwrap();
}

/// The second long AWS request repairs one day and leaves out its verified neighbour: the
/// neighbour and every other verified day before the live window stay as they are (Astra R2.1).
#[tokio::test]
async fn a_combined_aws_answer_touches_only_open_and_live_days() {
    with_test_db("awscombined", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let mut rig = Rig::new(&db, &aws_toml(&dir)).await;
        let run: Switch = Arc::default();
        let r = run.clone();
        rig.serve(
            Aws,
            Router::new().route(
                "/",
                post(move |body: String| {
                    // The first answer leaves out 3 November, the second 4 November, the third 27 December.
                    let (omit, amount) = [
                        ("2026-11-03", "2.50"),
                        ("2026-11-04", "9.99"),
                        ("2026-12-27", "9.99"),
                    ][r.load(Ordering::SeqCst)];
                    async move {
                        let request: serde_json::Value = serde_json::from_str(&body).unwrap();
                        let day = |key: &str| parse_date(request["TimePeriod"][key].as_str().unwrap()).unwrap();
                        let days: Vec<_> = date_range_inclusive(day("Start"), sub_days(day("End"), 1))
                            .into_iter()
                            .filter(|d| format_date(*d) != omit)
                            .map(|d| serde_json::json!({
                                "TimePeriod":{"Start":format_date(d),"End":format_date(d.next_day().unwrap())},
                                "Groups":[{"Keys":["Amazon S3"],"Metrics":{"UnblendedCost":{"Amount":amount,"Unit":"USD"}}}],
                            }))
                            .collect();
                        serde_json::json!({ "ResultsByTime": days }).to_string()
                    }
                }),
            ),
        )
        .await;
        assert_eq!(rig.run(Aws, "2026-12-28T01:00:00Z").await.unwrap(), RunOutcome::Incomplete);
        let verified = "BETWEEN '2026-11-04' AND '2026-12-22'";
        let before = rows_on(&rig, Aws, verified).await;
        assert!(before.as_deref().unwrap().contains("2.5"));

        run.store(1, Ordering::SeqCst);
        let done = "2026-12-29T01:00:00Z";
        assert_eq!(rig.run(Aws, done).await.unwrap(), RunOutcome::Succeeded);
        assert_eq!(rig.coverage(Aws, "2026-11-03").await.as_deref(), Some("complete"));
        assert_eq!(rows_on(&rig, Aws, verified).await, before, "value and fetch time");
        assert_eq!(rig.time(Aws, "data_as_of").await.as_deref(), Some(done));

        // A day of the live window that is left out keeps success, freshness and cursor back.
        run.store(2, Ordering::SeqCst);
        rig.owner
            .batch_execute("UPDATE activity.coverage SET state = 'partial', reason = 'incomplete' WHERE day = '2026-11-20'")
            .await
            .unwrap();
        assert_eq!(rig.run(Aws, "2026-12-30T01:00:00Z").await.unwrap(), RunOutcome::Incomplete);
        assert_eq!(rig.time(Aws, "last_success_at").await.as_deref(), Some(done));
        assert_eq!(rig.time(Aws, "data_as_of").await.as_deref(), Some(done));
        assert_eq!(rig.status(Aws, "cursor->>'last_day'").await.as_deref(), Some("2026-12-26"));
    })
    .await;
}

/// Accepted days that were never collected stay named in the status, are no data, and are open
/// again once the entry is gone, also behind the cursor and after a failed run (Astra, new 1).
#[tokio::test]
async fn removing_an_accepted_gap_opens_its_days_again() {
    with_test_db("unaccept", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let toml = openai_toml(&dir);
        let accepted = format!("{toml}{}", accept("openai", "2026-03-10", "2026-03-14"));
        let mut rig = Rig::new(&db, &toml).await;
        rig.cfg = sync(&mut rig.cfg_store, &accepted, "2026-12-28T00:30:00Z").await;
        let mode: Switch = Arc::default();
        let m = mode.clone();
        rig.serve(
            OpenAi,
            openai_router(get(move |Query(q): Params| {
                let mode = m.load(Ordering::SeqCst);
                async move {
                    match mode {
                        0 => openai_costs(&q, "2026-05-05").into_response(),
                        1 => status(StatusCode::UNAUTHORIZED),
                        2 => openai_costs(&q, "2026-03-12").into_response(),
                        _ => openai_costs(&q, "").into_response(),
                    }
                }
            })),
        )
        .await;
        let recorded = "(cursor->'accepted_gaps')";
        let interval = Some("[[\"2026-03-10\", \"2026-03-14\"]]");
        let in_gap = "activity.coverage WHERE source = 'openai' AND day BETWEEN '2026-03-10' AND '2026-03-14'";

        // An unrelated day is open: only that one is reported as a gap.
        assert_eq!(rig.run(OpenAi, "2026-12-28T01:02:00Z").await.unwrap(), RunOutcome::Incomplete);
        assert!(rig.status(OpenAi, "last_error").await.unwrap().contains("2026-05-05"));
        assert_eq!(rig.status(OpenAi, recorded).await.as_deref(), interval);
        assert_eq!(rig.count(in_gap).await, 0, "neither complete nor zero");

        mode.store(3, Ordering::SeqCst);
        let good = "2026-12-29T01:02:00Z";
        let logs = LogBuffer::default();
        let guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(logs.clone())
                .with_ansi(false)
                .finish(),
        );
        assert_eq!(rig.run(OpenAi, good).await.unwrap(), RunOutcome::Succeeded);
        drop(guard);
        let logged = logs.contents();
        assert!(
            logged.lines().any(|line| line.contains("accepted gap") && line.contains("days=5")
                && line.contains("2026-03-10 to 2026-03-14") && line.contains("openai")),
            "{logged}"
        );
        // The position stays before the first day that is not collected.
        assert_eq!(rig.status(OpenAi, "cursor->>'last_day'").await.as_deref(), Some("2026-03-09"));
        assert_eq!(rig.status(OpenAi, recorded).await.as_deref(), interval);
        assert_eq!(rig.count(in_gap).await, 0);
        assert_eq!(rig.count("activity.coverage").await, 366 - 5);
        let note = rig.status(OpenAi, "note").await.unwrap();
        assert!(note.contains("Daily cost buckets, UTC"), "{note}");
        assert!(note.contains("accepted gap 2026-03-10 to 2026-03-14"), "{note}");

        // The entry is removed. A failed run in between does not lose the days.
        rig.cfg = sync(&mut rig.cfg_store, &toml, "2026-12-29T01:30:00Z").await;
        assert_eq!(rig.status(OpenAi, "note").await.as_deref(), Some("Daily cost buckets, UTC"));
        mode.store(1, Ordering::SeqCst);
        assert_eq!(rig.run(OpenAi, "2026-12-29T02:02:00Z").await.unwrap(), RunOutcome::Failed);
        mode.store(2, Ordering::SeqCst);
        assert_eq!(rig.run(OpenAi, "2026-12-29T03:02:00Z").await.unwrap(), RunOutcome::Incomplete);
        assert_eq!(rig.count(&format!("{in_gap} AND state = 'complete'")).await, 4);
        assert_eq!(rig.coverage(OpenAi, "2026-03-12").await.as_deref(), Some("incomplete"));
        assert!(rig.status(OpenAi, "last_error").await.unwrap().contains("2026-03-12"));
        assert_eq!(rig.status(OpenAi, "cursor->>'last_day'").await.as_deref(), Some("2026-03-11"));
        assert_eq!(rig.status(OpenAi, recorded).await, None);
        assert_eq!(rig.time(OpenAi, "last_success_at").await.as_deref(), Some(good));

        mode.store(3, Ordering::SeqCst);
        assert_eq!(rig.run(OpenAi, "2026-12-30T01:02:00Z").await.unwrap(), RunOutcome::Succeeded);
        assert_eq!(rig.count(&format!("{in_gap} AND state = 'complete'")).await, 5);
    })
    .await;
}

/// An empty answer for the whole history is a verified zero for ordinary days only. The live
/// window is always collected (Astra, new 2).
#[tokio::test]
async fn an_accepted_day_never_becomes_a_complete_zero() {
    with_test_db("acceptedzero", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let mut rig = Rig::new(&db, &openrouter_toml(&dir)).await;
        let toml = openrouter_toml(&dir)
            + &accept("openrouter", "2026-12-09", "2026-12-09")
            + &accept("openrouter", "2026-12-26", "2026-12-26");
        rig.cfg = sync(&mut rig.cfg_store, &toml, "2026-12-28T00:30:00Z").await;
        rig.serve(
            OpenRouter,
            Router::new().route("/api/v1/activity", get(|| async { r#"{"data":[]}"# })),
        )
        .await;
        assert_eq!(
            rig.run(OpenRouter, "2026-12-28T01:00:00Z").await.unwrap(),
            RunOutcome::Succeeded
        );
        for (day, state) in [
            ("2026-12-08", Some("complete")),
            ("2026-12-09", None),
            ("2026-12-10", Some("complete")),
            ("2026-12-26", Some("complete")),
        ] {
            assert_eq!(
                rig.coverage(OpenRouter, day).await.as_deref(),
                state,
                "{day}"
            );
        }
        assert_eq!(rig.count("activity.coverage").await, 30);
        assert_eq!(
            rig.status(OpenRouter, "(cursor->'accepted_gaps')")
                .await
                .as_deref(),
            Some("[[\"2026-12-09\", \"2026-12-09\"]]")
        );
        // The explicit command collects the day all the same, and then it is no gap any more.
        rig.backfill(
            OpenRouter,
            "2026-12-28T01:10:00Z",
            "2026-12-09",
            "2026-12-09",
        )
        .await
        .unwrap();
        assert_eq!(
            rig.run(OpenRouter, "2026-12-29T01:00:00Z").await.unwrap(),
            RunOutcome::Succeeded
        );
        assert_eq!(
            rig.coverage(OpenRouter, "2026-12-09").await.as_deref(),
            Some("complete")
        );
        assert_eq!(
            rig.status(OpenRouter, "(cursor->'accepted_gaps')").await,
            None
        );
    })
    .await;
}

/// Coverage of 1 to 10 December from before `newrepo` was added, everything else newer.
async fn old_github_days(rig: &Rig) {
    rig.owner
        .batch_execute(
            "INSERT INTO activity.coverage (source, day, state, reason, fetched_at)
             SELECT 'github', g::date, 'complete', NULL,
                    CASE WHEN g::date BETWEEN '2026-12-01' AND '2026-12-10' THEN '2026-12-27T01:05:00Z'::timestamptz ELSE '2026-12-30T00:00:00Z' END
             FROM generate_series('2025-12-29'::date, '2026-12-27'::date, interval '1 day') AS g;
             UPDATE activity.source SET last_success_at = '2026-12-27T01:05:00Z', covered_through = '2026-12-27',
                    cursor = '{\"last_day\":\"2026-12-27\"}' WHERE id = 'github';",
        )
        .await
        .unwrap();
}

/// GitHub without any activity; requests for old days of `newrepo` are recorded and garbled on demand.
fn quiet_github(seen: Seen, garbled: Arc<AtomicBool>) -> Router {
    Router::new()
        .route(
            "/repos/fixture/{repo}/commits",
            get(
                move |axum::extract::Path(repo): axum::extract::Path<String>, Query(q): Params| {
                    let since = q["since"][..10].to_owned();
                    let old = repo == "newrepo" && since.as_str() < "2026-12-15";
                    if old {
                        seen.lock().unwrap().push(since);
                    }
                    let garbled = garbled.load(Ordering::SeqCst);
                    async move { if old && garbled { "not json" } else { "[]" } }
                },
            ),
        )
        .route("/repos/fixture/{repo}/pulls", get(|| async { "[]" }))
        .route(
            "/repos/fixture/{repo}/actions/runs",
            get(|| async { r#"{"total_count":0,"workflow_runs":[]}"# }),
        )
}

/// The catch-up for a new repository leaves an accepted day alone (Astra, new 2).
#[tokio::test]
async fn an_accepted_day_is_not_fetched_for_a_new_repository() {
    with_test_db("acceptedrepo", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let mut rig = Rig::new(&db, &github_toml(&dir, "\"penatia\"")).await;
        old_github_days(&rig).await;
        rig.serve(Github, quiet_github(Arc::default(), Arc::default()))
            .await;
        let toml = github_toml(&dir, "\"penatia\", \"newrepo\"");
        rig.cfg = sync(
            &mut rig.cfg_store,
            &format!("{toml}{}", accept("github", "2026-12-03", "2026-12-03")),
            "2026-12-28T00:30:00Z",
        )
        .await;
        let before = rows_on(&rig, Github, "= '2026-12-03'").await;
        assert_eq!(
            rig.run(Github, "2026-12-28T01:05:00Z").await.unwrap(),
            RunOutcome::Incomplete
        );
        assert_eq!(
            rig.run(Github, "2026-12-28T02:05:00Z").await.unwrap(),
            RunOutcome::Succeeded
        );
        assert_eq!(rows_on(&rig, Github, "= '2026-12-03'").await, before);
        assert_eq!(
            rig.col
                .stale_github_days_for_new_repos()
                .await
                .unwrap()
                .len(),
            1
        );

        rig.cfg = sync(&mut rig.cfg_store, &toml, "2026-12-28T02:30:00Z").await;
        assert_eq!(
            rig.run(Github, "2026-12-28T03:05:00Z").await.unwrap(),
            RunOutcome::Succeeded
        );
        assert!(
            rig.col
                .stale_github_days_for_new_repos()
                .await
                .unwrap()
                .is_empty()
        );
    })
    .await;
}

/// A price source that is enabled before its first holding waits with an untouched status and
/// collects its whole initial history once there is a holding (Astra, new 3).
#[tokio::test]
async fn the_first_holding_gets_the_whole_initial_history() {
    with_test_db("firstholding", true, |db, _ctl| async move {
        let coins = |ids: &[&str]| coins_toml("+08:00", ids);
        for (source, days) in [(Yahoo, 365), (CoinGecko, 1)] {
            let toml = |ids: &[&str]| coins(ids).replace("coingecko", source.as_str());
            let mut rig = Rig::new(&db, &toml(&[])).await;
            let hits = Arc::new(AtomicUsize::new(0));
            let (y, c) = (hits.clone(), hits.clone());
            rig.serve(
                source,
                Router::new()
                    .route(
                        "/v8/finance/chart/{symbol}",
                        get(move |Query(q): Params| {
                            y.fetch_add(1, Ordering::SeqCst);
                            let at = q["period1"].parse::<i64>().unwrap() + 9 * 3600;
                            async move {
                                serde_json::json!({"chart":{"error":null,"result":[{
                                    "meta":{"symbol":"bitcoin","currency":"USD","gmtoffset":0},
                                    "timestamp":[at],"indicators":{"quote":[{"close":[60.5]}]}}]}})
                                .to_string()
                            }
                        }),
                    )
                    .route(
                        "/api/v3/simple/price",
                        get(move || {
                            c.fetch_add(1, Ordering::SeqCst);
                            async { r#"{"bitcoin":{"usd":60.5}}"# }
                        }),
                    ),
            )
            .await;
            let state = "concat_ws(',', cursor, backfill_cursor, last_attempt_at, last_success_at, last_failure_at, last_incomplete_at, data_as_of, covered_through, last_error)";
            for at in ["2026-12-26T23:00:00Z", "2026-12-27T23:00:00Z"] {
                let outcome = rig.run(source, at).await.unwrap();
                assert!(
                    !matches!(outcome, RunOutcome::Succeeded | RunOutcome::Incomplete | RunOutcome::Failed),
                    "{source}: {outcome:?} without a request"
                );
            }
            rig.backfill(source, "2026-12-27T23:00:00Z", "2026-12-01", "2026-12-28").await.unwrap_err();
            assert_eq!(rig.status(source, state).await.as_deref(), Some(""), "{source}");
            assert_eq!(hits.load(Ordering::SeqCst), 0);

            rig.cfg = sync(&mut rig.cfg_store, &toml(&["bitcoin"]), "2026-12-28T00:00:00Z").await;
            let at = "2026-12-28T00:10:00Z";
            assert_eq!(rig.run(source, at).await.unwrap(), RunOutcome::Succeeded);
            assert_eq!(rig.count(&format!("activity.coverage WHERE source = '{source}'")).await, days, "{source}");
            assert_eq!(rig.time(source, "last_success_at").await.as_deref(), Some(at));
        }
    })
    .await;
}

/// With an exhausted quota the later of the two waits counts, for the schedule and for a retry
/// inside the run (Astra, new 4).
#[tokio::test]
async fn an_exhausted_quota_waits_for_the_later_deadline() {
    with_test_db("twowaits", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let mut rig = Rig::new(
            &db,
            &(github_toml(&dir, "\"penatia\"") + &openai_toml(&dir)),
        )
        .await;
        let hits = Arc::new(AtomicUsize::new(0));
        let waits: Arc<Mutex<(i64, i64)>> = Arc::default();
        for (source, code) in [
            (Github, StatusCode::FORBIDDEN),
            (OpenAi, StatusCode::TOO_MANY_REQUESTS),
        ] {
            let (h, w) = (hits.clone(), waits.clone());
            rig.serve(
                source,
                Router::new().fallback(move || {
                    h.fetch_add(1, Ordering::SeqCst);
                    let (retry_after, reset_in) = *w.lock().unwrap();
                    let reset = time::OffsetDateTime::now_utc().unix_timestamp() + reset_in;
                    async move {
                        let headers = [
                            ("retry-after", retry_after.to_string()),
                            ("x-ratelimit-remaining", "0".to_owned()),
                            ("x-ratelimit-reset", reset.to_string()),
                        ];
                        (code, axum::response::AppendHeaders(headers), "limited")
                    }
                }),
            )
            .await;
        }
        for (source, answer, at, next) in [
            // 7000 s from 01:05 end behind the slot of 02:05.
            (
                Github,
                (60, 7000),
                "2026-12-28T01:05:00Z",
                "2026-12-28T03:05:00Z",
            ),
            (
                Github,
                (7000, 60),
                "2026-12-28T03:05:00Z",
                "2026-12-28T05:05:00Z",
            ),
            // A 403 waits for the next slot although both waits are shorter.
            (
                Github,
                (60, 120),
                "2026-12-28T05:05:00Z",
                "2026-12-28T06:05:00Z",
            ),
            // `Retry-After: 0` would be repeated inside the run.
            (
                OpenAi,
                (0, 7000),
                "2026-12-28T01:02:00Z",
                "2026-12-28T03:02:00Z",
            ),
            (
                OpenAi,
                (7000, 0),
                "2026-12-28T03:02:00Z",
                "2026-12-28T05:02:00Z",
            ),
        ] {
            *waits.lock().unwrap() = answer;
            hits.store(0, Ordering::SeqCst);
            assert_eq!(rig.run(source, at).await.unwrap(), RunOutcome::Failed);
            assert_eq!(
                rig.time(source, "next_attempt_at").await.as_deref(),
                Some(next),
                "{source} {answer:?}"
            );
            assert_eq!(
                hits.load(Ordering::SeqCst),
                1,
                "{source} {answer:?} repeated inline"
            );
        }
    })
    .await;
}

/// A failed older range leaves the whole committed cursor alone. It is still not requested every
/// hour, and the ranges behind it are collected (Astra, new 5).
#[tokio::test]
async fn a_failed_range_leaves_the_whole_cursor_alone() {
    with_test_db("wholecursor", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let mut rig = Rig::new(&db, &openai_toml(&dir)).await;
        refuse_cursor_on_failure(&rig).await;
        let garbled: Arc<Mutex<Vec<&str>>> = Arc::new(Mutex::new(vec!["2025-01-01", "2026-12-20"]));
        let seen: Seen = Arc::default();
        let (g, s) = (garbled.clone(), seen.clone());
        rig.serve(
            OpenAi,
            openai_router(get(move |Query(q): Params| {
                let from = openai_first_day(&q);
                s.lock().unwrap().push(from.clone());
                let bad = {
                    let range = g.lock().unwrap();
                    range[0] <= from.as_str() && from.as_str() < range[1]
                };
                async move {
                    if bad {
                        "not json".to_owned()
                    } else {
                        openai_costs(&q, "")
                    }
                }
            })),
        )
        .await;
        // Every older range is unusable: only the current days move the cursor.
        assert_eq!(
            rig.run(OpenAi, "2026-12-28T01:02:00Z").await.unwrap(),
            RunOutcome::Failed
        );
        assert_eq!(
            rig.status(OpenAi, "cursor").await.as_deref(),
            Some(r#"{"last_day": "2025-12-28", "resume_from": "2025-12-29"}"#)
        );
        assert_eq!(rig.count("activity.coverage").await, 3);
        let mut requests = Vec::new();
        for at in [
            "2026-12-28T02:02:00Z",
            "2026-12-28T03:02:00Z",
            "2026-12-28T04:02:00Z",
        ] {
            seen.lock().unwrap().clear();
            rig.run(OpenAi, at).await.unwrap();
            requests.push(seen.lock().unwrap().len());
        }
        assert!(requests[0] > 10, "{requests:?}");
        assert_eq!(requests[1..], [1, 1], "the ranges wait for the next day");
        assert_eq!(rig.time(OpenAi, "last_success_at").await, None);
        assert!(
            rig.status(OpenAi, "last_error")
                .await
                .unwrap()
                .contains("2025-12-29")
        );

        // The next day only the first range is unusable, and everything behind it is collected.
        *garbled.lock().unwrap() = vec!["2025-01-01", "2026-01-15"];
        assert_eq!(
            rig.run(OpenAi, "2026-12-29T01:02:00Z").await.unwrap(),
            RunOutcome::Failed
        );
        assert_eq!(
            rig.status(OpenAi, "last_error_kind").await.as_deref(),
            Some("parse")
        );
        assert!(
            rig.status(OpenAi, "last_error")
                .await
                .unwrap()
                .contains("2025-12-30")
        );
        assert_eq!(
            rig.status(OpenAi, "cursor->>'last_day'").await.as_deref(),
            Some("2025-12-29")
        );
        assert_eq!(
            rig.coverage(OpenAi, "2026-06-01").await.as_deref(),
            Some("complete")
        );
        assert_eq!(
            rig.time(OpenAi, "last_incomplete_at").await.as_deref(),
            Some("2026-12-28T04:02:00Z")
        );

        *garbled.lock().unwrap() = vec!["", ""];
        assert_eq!(
            rig.run(OpenAi, "2026-12-30T01:02:00Z").await.unwrap(),
            RunOutcome::Succeeded
        );
    })
    .await;
}

/// The same for the catch-up of a new repository, 7 days per run (Astra, new 5).
#[tokio::test]
async fn a_failed_catch_up_leaves_the_cursor_alone_and_goes_on() {
    with_test_db("catchupcursor", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let mut rig = Rig::new(&db, &github_toml(&dir, "\"penatia\"")).await;
        old_github_days(&rig).await;
        refuse_cursor_on_failure(&rig).await;
        let (seen, garbled) = (Seen::default(), Arc::new(AtomicBool::new(true)));
        rig.serve(Github, quiet_github(seen.clone(), garbled.clone()))
            .await;
        rig.cfg = sync(
            &mut rig.cfg_store,
            &github_toml(&dir, "\"penatia\", \"newrepo\""),
            "2026-12-28T00:30:00Z",
        )
        .await;
        for (at, asked, outcome) in [
            (
                "2026-12-28T01:05:00Z",
                Some("2026-12-01"),
                RunOutcome::Failed,
            ),
            (
                "2026-12-28T02:05:00Z",
                Some("2026-12-08"),
                RunOutcome::Failed,
            ),
            ("2026-12-28T03:05:00Z", None, RunOutcome::Incomplete),
            (
                "2026-12-29T01:05:00Z",
                Some("2026-12-01"),
                RunOutcome::Failed,
            ),
        ] {
            seen.lock().unwrap().clear();
            assert_eq!(rig.run(Github, at).await.unwrap(), outcome, "{at}");
            assert_eq!(
                seen.lock().unwrap().first().map(String::as_str),
                asked,
                "{at}"
            );
        }
        garbled.store(false, Ordering::SeqCst);
        rig.run(Github, "2026-12-30T01:05:00Z").await.unwrap();
        assert_eq!(
            rig.run(Github, "2026-12-30T02:05:00Z").await.unwrap(),
            RunOutcome::Succeeded
        );
    })
    .await;
}

/// An entry names days that are over. Anything else is refused before a request or a write
/// (Fable R4-2).
#[tokio::test]
async fn an_accepted_gap_must_lie_in_the_past() {
    with_test_db("pastgap", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let toml = openai_toml(&dir) + "[fx]\nenabled = true\n";
        let mut rig = Rig::new(&db, &toml).await;
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        rig.serve(
            OpenAi,
            openai_router(get(move |Query(q): Params| {
                h.fetch_add(1, Ordering::SeqCst);
                async move { openai_costs(&q, "") }
            })),
        )
        .await;
        let at = "2026-12-28T01:02:00Z";
        for (source, from, to, allowed) in [
            ("openai", "2000-01-01", "2999-12-31", false),
            ("openai", "2027-01-01", "2027-01-02", false),
            ("openai", "2026-12-28", "2026-12-28", false),
            ("openai", "2026-12-27", "2026-12-27", true),
            // The day of fx is local: 28 December begins at 16:00 UTC on the 27th.
            ("fx", "2026-12-28", "2026-12-28", false),
            ("fx", "2026-12-27", "2026-12-27", true),
        ] {
            let entry = format!("{toml}{}", accept(source, from, to));
            rig.cfg = InsightsConfig::parse_and_validate(&entry).unwrap().0;
            let synced = rig
                .cfg_store
                .sync_config(&rig.cfg, parse_rfc3339(at).unwrap())
                .await;
            let before = hits.load(Ordering::SeqCst);
            let ran = rig.run(OpenAi, at).await;
            if allowed {
                synced.unwrap();
                assert_eq!(ran.unwrap(), RunOutcome::Succeeded, "{source} {to}");
                continue;
            }
            for message in [
                synced.unwrap_err().to_string(),
                ran.unwrap_err().to_string(),
            ] {
                assert!(
                    message.contains("accepted_gap")
                        && message.contains(source)
                        && message.contains(to)
                        && message.contains("before the current day"),
                    "{message}"
                );
            }
            assert_eq!(hits.load(Ordering::SeqCst), before);
        }
    })
    .await;
}

/// Days without any row, accepted after the provider garbled them: removing the entry requests
/// them again, also when the pass over older days has finished today (Fable R4-1).
#[tokio::test]
async fn accepted_days_without_a_row_are_requested_after_removal() {
    with_test_db("norows", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let toml = openai_toml(&dir);
        let mut rig = Rig::new(&db, &toml).await;
        let garbled = Arc::new(AtomicBool::new(true));
        let flag = garbled.clone();
        rig.serve(
            OpenAi,
            openai_router(get(move |Query(q): Params| {
                let from = openai_first_day(&q);
                let bad = flag.load(Ordering::SeqCst)
                    && ("2026-02-27".."2026-03-31").contains(&from.as_str());
                async move {
                    if bad {
                        "not json".to_owned()
                    } else {
                        openai_costs(&q, "")
                    }
                }
            })),
        )
        .await;
        let first = "2026-12-28T01:02:00Z";
        assert_eq!(rig.run(OpenAi, first).await.unwrap(), RunOutcome::Failed);
        let missing = 365 - rig.count("activity.coverage").await;
        assert!(missing > 0);
        let (from, to) = ("2026-02-01", "2026-04-30");
        let entry = format!("{toml}{}", accept("openai", from, to));
        rig.cfg = sync(&mut rig.cfg_store, &entry, "2026-12-28T01:30:00Z").await;
        let accepted = "2026-12-28T02:02:00Z";
        assert_eq!(
            rig.run(OpenAi, accepted).await.unwrap(),
            RunOutcome::Succeeded
        );
        assert_eq!(365 - rig.count("activity.coverage").await, missing);

        rig.cfg = sync(&mut rig.cfg_store, &toml, "2026-12-28T02:30:00Z").await;
        assert_eq!(
            rig.run(OpenAi, "2026-12-28T03:02:00Z").await.unwrap(),
            RunOutcome::Failed
        );
        assert_eq!(
            rig.time(OpenAi, "last_success_at").await.as_deref(),
            Some(accepted)
        );
        garbled.store(false, Ordering::SeqCst);
        assert_eq!(
            rig.run(OpenAi, "2026-12-29T01:02:00Z").await.unwrap(),
            RunOutcome::Succeeded
        );
        assert_eq!(
            rig.count("activity.coverage WHERE state = 'complete'")
                .await,
            365
        );
    })
    .await;
}
