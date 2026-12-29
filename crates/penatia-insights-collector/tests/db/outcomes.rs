//! Every chunk of a run is stored together with what it says about the run: an unusable answer
//! removes nothing, an open range is never a success, and an error decides the next attempt.

use super::recovery::*;
use super::*;
use penatia_insights_collector::types::SourceId::{Aws, Fx, Github, OpenAi};

/// All stored rows of a source before `day`.
async fn rows_before(rig: &Rig, source: SourceId, day: &str) -> Option<String> {
    text(
        &rig.owner,
        &format!(
            "SELECT string_agg(r, ';' ORDER BY r) FROM (
               SELECT o::text AS r FROM activity.observation o WHERE source = '{source}' AND day < '{day}'
               UNION ALL SELECT c::text FROM activity.coverage c WHERE source = '{source}' AND day < '{day}'
               UNION ALL SELECT e::text FROM activity.event e WHERE source = '{source}' AND occurred_at < '{day}') x"
        ),
    )
    .await
}

/// Mark the whole history of a source as collected at `at`, with `cursor` at `through`.
pub(crate) async fn seed_history(rig: &Rig, source: SourceId, from: &str, through: &str, at: &str) {
    rig.owner
        .batch_execute(&format!(
            "INSERT INTO activity.coverage (source, day, state, reason, fetched_at)
             SELECT '{source}', g::date, 'complete', NULL, '{at}'
             FROM generate_series('{from}'::date, '{through}'::date, interval '1 day') AS g;
             UPDATE activity.source SET last_success_at = '{at}', data_as_of = '{at}',
                    covered_through = '{through}', cursor = '{{\"last_day\":\"{through}\"}}' WHERE id = '{source}';"
        ))
        .await
        .unwrap();
}

async fn open_day(rig: &Rig, source: SourceId, day: &str) {
    rig.owner
        .batch_execute(&format!(
            "UPDATE activity.coverage SET state = 'partial', reason = 'incomplete' WHERE source = '{source}' AND day = '{day}'"
        ))
        .await
        .unwrap();
}

pub(crate) fn aws_toml(dir: &TempDir) -> String {
    let credentials = write_secret(
        dir,
        "aws",
        "access_key_id = AKIAFIXTURE123\nsecret_access_key = OPAQUE_AWS_5530\n",
    );
    format!("[aws]\nenabled = true\ncredentials_file = \"{credentials}\"\nregion = \"us-east-1\"\n")
}

/// A usage result without its totals is not a day without usage (Astra R1.3).
#[tokio::test]
async fn a_malformed_usage_result_removes_and_certifies_nothing() {
    with_test_db("badusage", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let mut rig = Rig::new(&db, &openai_toml(&dir)).await;
        let mode: Switch = Arc::default();
        let m = mode.clone();
        rig.serve(
            OpenAi,
            Router::new()
                .route(
                    "/v1/organization/costs",
                    get(|Query(q): Params| async move { openai_costs(&q, "") }),
                )
                .route("/v1/organization/usage/embeddings", get(openai_empty_usage))
                .route(
                    "/v1/organization/usage/completions",
                    get(move |Query(q): Params| {
                        let mode = m.load(Ordering::SeqCst);
                        async move {
                            openai_page(&q, |_| {
                                Some(match mode {
                                    0 => serde_json::json!([{"model":"gpt-5","input_tokens":100,"output_tokens":3}]),
                                    1 => serde_json::json!([{"model":"gpt-5","input_cached_tokens":20}]),
                                    2 => serde_json::json!([{"model":"gpt-5","input_tokens":100}]),
                                    _ => serde_json::json!([]),
                                })
                            })
                        }
                    }),
                ),
        )
        .await;
        let good = "2026-12-28T01:02:00Z";
        assert_eq!(rig.run(OpenAi, good).await.unwrap(), RunOutcome::Succeeded);
        let before = rows_before(&rig, OpenAi, "2026-12-28").await;
        let today = "activity.observation WHERE source = 'openai' AND metric = 'usage' AND day = '2026-12-28'";
        assert_eq!(rig.count(today).await, 1);

        for (answer, at) in [(1, "2026-12-28T02:02:00Z"), (2, "2026-12-28T03:02:00Z")] {
            mode.store(answer, Ordering::SeqCst);
            assert_eq!(rig.run(OpenAi, at).await.unwrap(), RunOutcome::Incomplete);
            assert_eq!(rows_before(&rig, OpenAi, "2026-12-28").await, before);
            assert_eq!(rig.count(today).await, 1, "the value of today stays too");
            assert_eq!(rig.time(OpenAi, "last_success_at").await.as_deref(), Some(good));
            assert_eq!(rig.time(OpenAi, "data_as_of").await.as_deref(), Some(good));
            assert_eq!(rig.time(OpenAi, "last_incomplete_at").await.as_deref(), Some(at));
        }

        // An empty list says that there was no usage: verified, and it replaces the old value.
        mode.store(3, Ordering::SeqCst);
        assert_eq!(rig.run(OpenAi, "2026-12-28T04:02:00Z").await.unwrap(), RunOutcome::Succeeded);
        let recent = "activity.observation WHERE source = 'openai' AND metric = 'usage' AND day >= '2026-12-26'";
        assert_eq!(rig.count(recent).await, 0);
        assert_eq!(rig.coverage(OpenAi, "2026-12-27").await.as_deref(), Some("complete"));
    })
    .await;
}

/// The first request fails: the status names the requested days (Astra R2.1).
#[tokio::test]
async fn a_failed_first_request_names_its_days() {
    with_test_db("firstdays", true, |db, _ctl| async move {
        let mut rig = Rig::new(&db, "[fx]\nenabled = true\n").await;
        rig.serve(
            Fx,
            Router::new().route(
                "/v1/{range}",
                get(|| async { status(StatusCode::UNAUTHORIZED) }),
            ),
        )
        .await;
        assert_eq!(
            rig.run(Fx, "2026-12-27T22:30:00Z").await.unwrap(),
            RunOutcome::Failed
        );
        let message = rig.status(Fx, "last_error").await.unwrap();
        assert!(
            message.starts_with("days 2026-12-22 to 2026-12-28: HTTP 401"),
            "{message}"
        );
        assert_eq!(rig.count("activity.coverage").await, 0);
    })
    .await;
}

/// A gap is requested with its neighbours. Only the gap decides the outcome, and an outcome with
/// an open day is never a success (Astra R2.1).
#[tokio::test]
async fn a_repair_is_judged_by_the_day_it_repairs() {
    with_test_db("neighbour", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let mut rig = Rig::new(&db, &openai_toml(&dir)).await;
        seed_history(
            &rig,
            OpenAi,
            "2025-12-29",
            "2026-12-27",
            "2026-12-28T00:02:00Z",
        )
        .await;
        open_day(&rig, OpenAi, "2026-03-10").await;
        let omit_gap = Arc::new(AtomicBool::new(true));
        let flag = omit_gap.clone();
        rig.serve(
            OpenAi,
            openai_router(get(move |Query(q): Params| {
                let omit = if flag.load(Ordering::SeqCst) {
                    "2026-03-10"
                } else {
                    "2026-03-09"
                };
                async move { openai_costs(&q, omit) }
            })),
        )
        .await;
        let ninth =
            "SELECT c::text FROM activity.coverage c WHERE source = 'openai' AND day = '2026-03-09'";
        let before = text(&rig.owner, ninth).await;
        assert_eq!(
            rig.run(OpenAi, "2026-12-28T01:02:00Z").await.unwrap(),
            RunOutcome::Incomplete
        );
        assert_eq!(
            rig.time(OpenAi, "last_success_at").await.as_deref(),
            Some("2026-12-28T00:02:00Z")
        );
        // The neighbours were certified by an earlier run and are left alone.
        assert_eq!(text(&rig.owner, ninth).await, before);

        omit_gap.store(false, Ordering::SeqCst);
        let at = "2026-12-29T01:02:00Z";
        let logs = LogBuffer::default();
        let guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(logs.clone())
                .with_ansi(false)
                .finish(),
        );
        assert_eq!(rig.run(OpenAi, at).await.unwrap(), RunOutcome::Succeeded);
        drop(guard);
        assert!(
            !logs.contents().contains("incomplete=true"),
            "a successful run must not have an incomplete part: {}",
            logs.contents()
        );
        assert_eq!(
            rig.coverage(OpenAi, "2026-03-10").await.as_deref(),
            Some("complete")
        );
        assert_eq!(text(&rig.owner, ninth).await, before);
        assert_eq!(rig.time(OpenAi, "last_success_at").await.as_deref(), Some(at));
        assert_eq!(rig.time(OpenAi, "data_as_of").await.as_deref(), Some(at));
    })
    .await;
}

/// Data, coverage, checkpoint and outcome of a chunk are one transaction (Astra R2.1, Fable R3-2).
#[tokio::test]
async fn the_outcome_of_a_chunk_is_stored_with_its_data() {
    with_test_db("atomic", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let mut rig = Rig::new(&db, &openai_toml(&dir)).await;
        let good = "2026-12-28T00:02:00Z";
        seed_history(&rig, OpenAi, "2025-12-29", "2026-12-27", good).await;
        open_day(&rig, OpenAi, "2026-03-10").await;
        let (asked, resume) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let (a, r) = (asked.clone(), resume.clone());
        rig.serve(
            OpenAi,
            openai_router(get(move |Query(q): Params| {
                let (a, r) = (a.clone(), r.clone());
                async move {
                    if openai_first_day(&q).as_str() < "2026-12-01" {
                        a.notify_one();
                        r.notified().await;
                    }
                    openai_costs(&q, "")
                }
            })),
        )
        .await;
        // The database refuses every success.
        rig.owner
            .batch_execute(
                "CREATE FUNCTION refuse_success() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN RAISE EXCEPTION 'success refused'; END $$;
                 CREATE TRIGGER refuse_success BEFORE UPDATE ON activity.source FOR EACH ROW
                 WHEN (NEW.last_success_at IS DISTINCT FROM OLD.last_success_at)
                 EXECUTE FUNCTION refuse_success();",
            )
            .await
            .unwrap();
        let watcher = db.connect_owner().await;
        let status_sql = "SELECT concat_ws(' ', to_char(last_success_at AT TIME ZONE 'UTC', 'HH24:MI'), to_char(last_incomplete_at AT TIME ZONE 'UTC', 'HH24:MI'), to_char(data_as_of AT TIME ZONE 'UTC', 'HH24:MI'), last_error LIKE '%2026-03-10%') FROM activity.source WHERE id = 'openai'";
        let at = "2026-12-28T01:02:00Z";
        let during = async {
            asked.notified().await;
            // The current days are readable, and the status says that the run is not whole.
            let current = text(&watcher, "SELECT state FROM activity.coverage WHERE source = 'openai' AND day = '2026-12-28'").await;
            let state = text(&watcher, status_sql).await;
            resume.notify_one();
            (current, state)
        };
        let (ran, (current, state)) = tokio::join!(rig.run(OpenAi, at), during);
        assert_eq!(current.as_deref(), Some("partial"));
        assert_eq!(state.as_deref(), Some("00:02 01:02 00:02 t"));

        // The last chunk went back as a whole, and the run is a failure. Current data stays.
        assert_eq!(ran.unwrap(), RunOutcome::Failed);
        assert_eq!(rig.coverage(OpenAi, "2026-03-10").await.as_deref(), Some("incomplete"));
        assert_eq!(rig.coverage(OpenAi, "2026-12-28").await.as_deref(), Some("open"));
        assert_eq!(rig.time(OpenAi, "last_success_at").await.as_deref(), Some(good));
        assert_eq!(rig.time(OpenAi, "data_as_of").await.as_deref(), Some(good));
        assert_eq!(rig.time(OpenAi, "last_failure_at").await.as_deref(), Some(at));
        assert_eq!(
            rig.time(OpenAi, "last_incomplete_at").await, None,
            "the outcome of this run is the failure, not both"
        );

        rig.owner
            .batch_execute("DROP TRIGGER refuse_success ON activity.source")
            .await
            .unwrap();
        resume.notify_one();
        let done = "2026-12-28T01:07:00Z";
        assert_eq!(rig.run(OpenAi, done).await.unwrap(), RunOutcome::Succeeded);
        assert_eq!(rig.time(OpenAi, "data_as_of").await.as_deref(), Some(done));
        assert_eq!(rig.time(OpenAi, "last_failure_at").await, None);
    })
    .await;
}

/// Two repositories added on different dates: the verified one keeps its rows while the other is
/// incomplete, and each day asks only for the repositories it misses (Astra R2.2).
#[tokio::test]
async fn an_incomplete_new_repository_leaves_a_verified_one_alone() {
    with_test_db("staggered", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let mut rig = Rig::new(&db, &github_toml(&dir, "\"penatia\"")).await;
        seed_history(&rig, Github, "2025-12-29", "2026-12-27", "2026-12-27T01:05:00Z").await;
        for (repos, at) in [
            ("\"penatia\", \"first\"", "2026-12-28T00:10:00Z"),
            ("\"penatia\", \"first\", \"second\"", "2026-12-28T00:30:00Z"),
        ] {
            rig.cfg = sync(&mut rig.cfg_store, &github_toml(&dir, repos), at).await;
        }
        // `first` was fetched for 2 December, not yet for 3 December. `second` is newer than both.
        rig.owner
            .batch_execute(
                "UPDATE activity.coverage SET fetched_at = '2026-12-29T00:00:00Z' WHERE day NOT BETWEEN '2026-12-02' AND '2026-12-03';
                 UPDATE activity.coverage SET fetched_at = '2026-12-28T00:20:00Z' WHERE day = '2026-12-02';
                 INSERT INTO activity.observation (source, metric, entity, day, value, unit, estimated, fetched_at)
                 VALUES ('github','commits','fixture/first','2026-12-02',9,'count',false,'2026-12-28T00:20:00Z');
                 INSERT INTO activity.event (source, external_id, kind, entity, occurred_at, title, url, attrs, fetched_at)
                 VALUES ('github','run:77','ci_run','fixture/first','2026-12-02T09:00:00Z','kept','https://github.com/fixture/first/actions/runs/77',
                         '{\"workflow\":\"ci\",\"run_number\":1,\"conclusion\":\"success\",\"duration_s\":1}','2026-12-28T00:20:00Z');",
            )
            .await
            .unwrap();
        let broken = Arc::new(AtomicBool::new(true));
        let old_first: Seen = Arc::default();
        let (b, seen) = (broken.clone(), old_first.clone());
        let commits = |at: &str| format!(r#"[{{"sha":"c{at}","commit":{{"committer":{{"date":"{at}T10:00:00Z"}}}},"stats":{{"additions":1,"deletions":1}}}}]"#);
        rig.serve(
            Github,
            Router::new()
                .route(
                    "/repos/fixture/{repo}/commits",
                    get(move |axum::extract::Path(repo): axum::extract::Path<String>, Query(q): Params| {
                        let (since, until) = (q["since"][..10].to_owned(), q["until"][..10].to_owned());
                        let old = until.as_str() < "2026-12-10";
                        if repo == "first" && old {
                            seen.lock().unwrap().push(format!("{since}..{until}"));
                        }
                        let day = if repo == "first" && old && since.as_str() <= "2026-12-02" { "2026-12-02" } else { "2026-12-03" };
                        let body = if repo != "penatia" && old && day >= since.as_str() { commits(day) } else { "[]".to_owned() };
                        async move { body }
                    }),
                )
                .route("/repos/fixture/{repo}/pulls", get(|| async { "[]" }))
                .route(
                    "/repos/fixture/{repo}/actions/runs",
                    get(move |axum::extract::Path(repo): axum::extract::Path<String>, Query(q): Params| {
                        let old = q["created"].split("..").nth(1).unwrap() < "2026-12-10";
                        let broken = b.load(Ordering::SeqCst) && repo == "second" && old;
                        async move {
                            format!(r#"{{"total_count":0,"incomplete_results":{broken},"workflow_runs":[]}}"#)
                        }
                    }),
                ),
        )
        .await;
        let before = rows_before(&rig, Github, "2026-12-04").await;
        assert_eq!(rig.run(Github, "2026-12-28T01:05:00Z").await.unwrap(), RunOutcome::Incomplete);
        assert_eq!(rows_before(&rig, Github, "2026-12-04").await, before);
        assert_eq!(rig.time(Github, "last_success_at").await.as_deref(), Some("2026-12-27T01:05:00Z"));
        assert!(
            old_first.lock().unwrap().iter().all(|range| range.as_str() >= "2026-12-03"),
            "2 December already has the first repository: {:?}",
            old_first.lock().unwrap()
        );

        broken.store(false, Ordering::SeqCst);
        assert_eq!(rig.run(Github, "2026-12-29T01:05:00Z").await.unwrap(), RunOutcome::Succeeded);
        assert_eq!(
            text(&rig.owner, "SELECT string_agg(concat_ws(' ', day, entity, trim_scale(value)), ',' ORDER BY day, entity) FROM activity.observation WHERE metric = 'commits' AND day < '2026-12-10'")
                .await
                .as_deref(),
            Some("2026-12-02 fixture/first 9,2026-12-03 fixture/first 1,2026-12-03 fixture/second 1")
        );
        assert_eq!(rig.count("activity.event WHERE external_id = 'run:77'").await, 1);
    })
    .await;
}

/// Two advertised runs, one of them listed twice: the other one is hidden (Astra, new 1).
#[tokio::test]
async fn a_repeated_ci_run_does_not_stand_for_a_hidden_one() {
    with_test_db("hiddenrun", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let mut rig = Rig::new(&db, &github_toml(&dir, "\"penatia\"")).await;
        seed_history(&rig, Github, "2025-12-29", "2026-12-27", "2026-12-28T00:05:00Z").await;
        let hiding = Arc::new(AtomicBool::new(false));
        let flag = hiding.clone();
        rig.serve(
            Github,
            Router::new()
                .route("/repos/fixture/penatia/commits", get(|| async { "[]" }))
                .route("/repos/fixture/penatia/pulls", get(|| async { "[]" }))
                .route(
                    "/repos/fixture/penatia/actions/runs",
                    get(move |Query(q): Params| {
                        let run = |id: u32| serde_json::json!({"id":id,"run_number":id,"name":"ci","conclusion":"success","updated_at":"2026-12-26T02:00:00Z"});
                        let (from, to) = q["created"].split_once("..").map(|(f, t)| (f.to_owned(), t.to_owned())).unwrap();
                        let asked = from.as_str() <= "2026-12-26T01:59:00Z" && to.as_str() >= "2026-12-26";
                        let runs = if !asked {
                            vec![]
                        } else if flag.load(Ordering::SeqCst) {
                            vec![run(9), run(9)]
                        } else {
                            vec![run(9), run(10)]
                        };
                        async move { serde_json::json!({"total_count":runs.len(),"workflow_runs":runs}).to_string() }
                    }),
                ),
        )
        .await;
        let good = "2026-12-28T01:05:00Z";
        assert_eq!(rig.run(Github, good).await.unwrap(), RunOutcome::Succeeded);
        assert_eq!(rig.count("activity.event").await, 2);
        let events = "SELECT string_agg(e::text, ';' ORDER BY external_id) FROM activity.event e";
        let before = text(&rig.owner, events).await;
        assert!(before.as_deref().is_some_and(|rows| rows.contains("run:9") && rows.contains("run:10")));

        hiding.store(true, Ordering::SeqCst);
        assert_eq!(rig.run(Github, "2026-12-28T02:05:00Z").await.unwrap(), RunOutcome::Incomplete);
        assert_eq!(
            text(&rig.owner, "SELECT to_char(fetched_at AT TIME ZONE 'UTC', 'HH24:MI') FROM activity.coverage WHERE day = '2026-12-26'").await.as_deref(),
            Some("01:05"),
            "the verified day is not stamped by the doubtful answer"
        );
        assert_eq!(text(&rig.owner, events).await, before, "both runs, with every field");
        assert_eq!(rig.time(Github, "last_success_at").await.as_deref(), Some(good));
    })
    .await;
}

/// A GitHub 403 waits for the next slot at least, with or without a reset time (Astra R1.12).
#[tokio::test]
async fn a_github_403_is_not_repeated_before_the_next_slot() {
    with_test_db("gh403", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let mut rig = Rig::new(&db, &github_toml(&dir, "\"penatia\"")).await;
        let hits = Arc::new(AtomicUsize::new(0));
        let mode: Switch = Arc::default();
        let (h, m) = (hits.clone(), mode.clone());
        rig.serve(
            Github,
            Router::new().fallback(move || {
                h.fetch_add(1, Ordering::SeqCst);
                let mode = m.load(Ordering::SeqCst);
                async move {
                    let reset = time::OffsetDateTime::now_utc().unix_timestamp() + 7000;
                    let headers = match mode {
                        0 => vec![("x-ratelimit-remaining", "0".to_owned())],
                        1 => vec![("retry-after", "0".to_owned())],
                        _ => vec![
                            ("x-ratelimit-remaining", "0".to_owned()),
                            ("x-ratelimit-reset", reset.to_string()),
                        ],
                    };
                    (
                        StatusCode::FORBIDDEN,
                        axum::response::AppendHeaders(headers),
                        "limited",
                    )
                }
            }),
        )
        .await;
        for (answer, at, next) in [
            (0, "2026-12-28T01:05:00Z", "2026-12-28T02:05:00Z"),
            (1, "2026-12-28T02:05:00Z", "2026-12-28T03:05:00Z"),
            // The reset, 7000 s later, is behind the slot of 04:05.
            (2, "2026-12-28T03:05:00Z", "2026-12-28T05:05:00Z"),
        ] {
            mode.store(answer, Ordering::SeqCst);
            hits.store(0, Ordering::SeqCst);
            assert_eq!(rig.run(Github, at).await.unwrap(), RunOutcome::Failed);
            assert_eq!(hits.load(Ordering::SeqCst), 1, "never repeated inline");
            assert_eq!(
                rig.status(Github, "last_error_kind").await.as_deref(),
                Some("rate_limited")
            );
            assert_eq!(
                rig.time(Github, "next_attempt_at").await.as_deref(),
                Some(next)
            );
        }
    })
    .await;
}

/// An unusable answer for one range, then an error that ends the run: the error that ended it is
/// the status and decides the next attempt (Astra, new 2).
#[tokio::test]
async fn the_error_that_stops_a_run_decides_the_next_attempt() {
    with_test_db("stopping", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let mut rig = Rig::new(&db, &openai_toml(&dir)).await;
        let limited = Arc::new(AtomicBool::new(true));
        let flag = limited.clone();
        rig.serve(
            OpenAi,
            openai_router(get(move |Query(q): Params| {
                let limited = flag.load(Ordering::SeqCst);
                async move {
                    let from = openai_first_day(&q);
                    if from.as_str() < "2026-01-20" {
                        "not json".into_response()
                    } else if from.as_str() < "2026-12-01" {
                        if limited {
                            (
                                StatusCode::TOO_MANY_REQUESTS,
                                [("Retry-After", "7200")],
                                "wait",
                            )
                                .into_response()
                        } else {
                            status(StatusCode::UNAUTHORIZED)
                        }
                    } else {
                        openai_costs(&q, "").into_response()
                    }
                }
            })),
        )
        .await;
        for (is_limited, at, kind, not_before, before_gap) in [
            (
                true,
                "2026-12-28T01:02:00Z",
                "rate_limited",
                "2026-12-28T03:02:00Z",
                "2025-12-28",
            ),
            (
                false,
                "2026-12-29T01:02:00Z",
                "auth",
                "2026-12-29T02:02:00Z",
                "2025-12-29",
            ),
        ] {
            limited.store(is_limited, Ordering::SeqCst);
            assert_eq!(rig.run(OpenAi, at).await.unwrap(), RunOutcome::Failed);
            assert_eq!(
                rig.status(OpenAi, "last_error_kind").await.as_deref(),
                Some(kind)
            );
            assert!(
                rig.time(OpenAi, "next_attempt_at").await.unwrap().as_str() >= not_before,
                "{:?}",
                rig.time(OpenAi, "next_attempt_at").await
            );
            assert_eq!(
                rig.time(OpenAi, "last_failure_at").await.as_deref(),
                Some(at)
            );
            // The unusable range is still the first open day (the history is 365 days long).
            assert_eq!(
                rig.status(OpenAi, "cursor->>'last_day'").await.as_deref(),
                Some(before_gap)
            );
            // Nothing older was stored: the cursor is the one of the current days, also when the
            // unusable range was passed before the error.
            assert_eq!(
                rig.status(OpenAi, "cursor->>'resume_from'")
                    .await
                    .as_deref(),
                Some(format_date(parse_date(before_gap).unwrap().next_day().unwrap()).as_str())
            );
        }
    })
    .await;
}

/// AWS: a failed run leaves the cursor alone, a paged answer stores a date, and in both cases the
/// newest days come next (Astra, new 3).
#[tokio::test]
async fn an_aws_cursor_moves_only_with_an_outcome_and_holds_dates() {
    with_test_db("awscursor", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let mut rig = Rig::new(&db, &aws_toml(&dir)).await;
        let paged = Arc::new(AtomicBool::new(false));
        let flag = paged.clone();
        rig.serve(
            Aws,
            Router::new().route(
                "/",
                post(move |body: String| {
                    let paged = flag.load(Ordering::SeqCst);
                    async move {
                        let request: serde_json::Value = serde_json::from_str(&body).unwrap();
                        let day = |key: &str| parse_date(request["TimePeriod"][key].as_str().unwrap()).unwrap();
                        let (from, to) = (day("Start"), sub_days(day("End"), 1));
                        let long = (to - from).whole_days() > 10;
                        let metrics = if long && !paged {
                            serde_json::json!({"UsageQuantity":{"Amount":"1","Unit":"Hrs"}})
                        } else {
                            serde_json::json!({"UnblendedCost":{"Amount":"2.50","Unit":"USD"}})
                        };
                        let days: Vec<_> = date_range_inclusive(from, to)
                            .into_iter()
                            .map(|d| serde_json::json!({
                                "TimePeriod":{"Start":format_date(d),"End":format_date(d.next_day().unwrap())},
                                "Groups":[{"Keys":["Amazon S3"],"Metrics":metrics}],
                            }))
                            .collect();
                        let mut answer = serde_json::json!({"ResultsByTime":days});
                        if long && paged {
                            answer["NextPageToken"] = serde_json::json!("p2");
                        }
                        answer.to_string()
                    }
                }),
            ),
        )
        .await;
        // Usage without a cost: the answer is unusable.
        assert_eq!(rig.run(Aws, "2026-12-28T01:00:00Z").await.unwrap(), RunOutcome::Failed);
        assert_eq!(rig.count("activity.coverage").await, 0);
        assert_eq!(rig.status(Aws, "cursor").await, None, "a failure moves no cursor");
        assert_eq!(rig.time(Aws, "next_attempt_at").await.as_deref(), Some("2026-12-29T01:00:00Z"));

        // The next daily run does not repeat the request that failed: current data comes first.
        assert_eq!(rig.run(Aws, "2026-12-29T01:00:00Z").await.unwrap(), RunOutcome::Incomplete);
        assert_eq!(rig.count("activity.coverage").await, 7);
        assert_eq!(rig.coverage(Aws, "2026-12-29").await.as_deref(), Some("open"));

        // A paged answer is an explicit incomplete result; its checkpoint is a date.
        rig.owner
            .batch_execute(
                "DELETE FROM activity.coverage; DELETE FROM activity.observation;
                 UPDATE activity.source SET cursor = NULL, covered_through = NULL, last_failure_at = NULL,
                        last_incomplete_at = NULL WHERE id = 'aws';",
            )
            .await
            .unwrap();
        paged.store(true, Ordering::SeqCst);
        let at = "2026-12-30T01:00:00Z";
        assert_eq!(rig.run(Aws, at).await.unwrap(), RunOutcome::Incomplete);
        assert_eq!(rig.time(Aws, "last_incomplete_at").await.as_deref(), Some(at));
        assert_eq!(rig.count("activity.coverage").await, 0);
        for at in ["", "2026-12-30T01:05:00Z", "2026-12-30T01:10:00Z"] {
            if !at.is_empty() {
                assert_eq!(rig.run(Aws, at).await.unwrap(), RunOutcome::Incomplete);
            }
            assert_eq!(
                rig.count("activity.source s, jsonb_each_text(s.cursor) e WHERE id = 'aws' AND e.value !~ '^\\d{4}-\\d\\d-\\d\\d$'").await,
                0,
                "only dates: {:?}",
                rig.status(Aws, "cursor").await
            );
        }
        assert_eq!(rig.count("activity.coverage").await, 14);
    })
    .await;
}

/// AWS: an older week that is never usable does not stop the weeks behind it, although a failed
/// run leaves the cursor alone.
#[tokio::test]
async fn an_unusable_aws_week_does_not_block_the_next_one() {
    with_test_db("awsweek", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let mut rig = Rig::new(&db, &aws_toml(&dir)).await;
        rig.serve(
            Aws,
            Router::new().route(
                "/",
                post(|body: String| async move {
                    let request: serde_json::Value = serde_json::from_str(&body).unwrap();
                    let day = |key: &str| {
                        parse_date(request["TimePeriod"][key].as_str().unwrap()).unwrap()
                    };
                    let (from, to) = (day("Start"), sub_days(day("End"), 1));
                    // The oldest week and every long range are garbled.
                    if format_date(from).as_str() < "2026-10-05" {
                        return "garbled".to_owned();
                    }
                    let days: Vec<_> = date_range_inclusive(from, to)
                        .into_iter()
                        .map(|d| serde_json::json!({"TimePeriod":{"Start":format_date(d)},"Groups":[]}))
                        .collect();
                    serde_json::json!({ "ResultsByTime": days }).to_string()
                }),
            ),
        )
        .await;
        // Day 1: the long request fails. Day 2: newest days, then the oldest week fails.
        let mut covered = Vec::new();
        for at in [
            "2026-12-28T01:00:00Z",
            "2026-12-29T01:00:00Z",
            "2026-12-29T01:05:00Z",
            "2026-12-30T01:00:00Z",
            "2026-12-30T01:05:00Z",
        ] {
            rig.run(Aws, at).await.unwrap();
            covered.push(rig.count("activity.coverage").await);
        }
        assert_eq!(covered, [0, 7, 7, 8, 15]);
    })
    .await;
}

/// The owner accepts a day that a provider never answers: it is not requested and not reported any
/// more, and it stays visible as incomplete (Fable R3-1).
#[tokio::test]
async fn an_accepted_gap_is_neither_requested_nor_reported() {
    with_test_db("accepted", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let toml = openai_toml(&dir);
        let mut rig = Rig::new(&db, &toml).await;
        seed_history(
            &rig,
            OpenAi,
            "2025-12-29",
            "2026-12-27",
            "2026-12-28T00:02:00Z",
        )
        .await;
        open_day(&rig, OpenAi, "2026-03-10").await;
        open_day(&rig, OpenAi, "2026-03-20").await;
        let seen: Seen = Arc::default();
        let s = seen.clone();
        rig.serve(
            OpenAi,
            openai_router(get(move |Query(q): Params| {
                s.lock().unwrap().push(openai_first_day(&q));
                async move { openai_costs(&q, "2026-03-10") }
            })),
        )
        .await;
        // A run goes by an entry only when it is synced.
        let entry = format!(
            "{toml}[[accepted_gap]]\nsource = \"openai\"\nfrom = \"2026-03-08\"\nto = \"2026-03-12\"\n"
        );
        rig.cfg = sync(&mut rig.cfg_store, &entry, "2026-12-28T00:30:00Z").await;
        let at = "2026-12-28T01:02:00Z";
        assert_eq!(rig.run(OpenAi, at).await.unwrap(), RunOutcome::Succeeded);
        assert_eq!(*seen.lock().unwrap(), ["2026-12-26", "2026-03-19"]);
        assert_eq!(
            rig.coverage(OpenAi, "2026-03-10").await.as_deref(),
            Some("incomplete")
        );
        assert_eq!(rig.time(OpenAi, "last_success_at").await.as_deref(), Some(at));

        // Without the entry the gap is open again.
        rig.cfg = sync(&mut rig.cfg_store, &toml, "2026-12-28T01:30:00Z").await;
        assert_eq!(
            rig.run(OpenAi, "2026-12-28T02:02:00Z").await.unwrap(),
            RunOutcome::Incomplete
        );
    })
    .await;
}

/// A short outage in the middle of the first collection costs minutes, not a day, and a range that
/// always fails does not hold back the ranges behind it (Fable R3-3).
#[tokio::test]
async fn an_outage_during_the_history_is_continued_soon() {
    with_test_db("outage", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let mut rig = Rig::new(&db, &openai_toml(&dir)).await;
        let mode: Switch = Arc::default();
        let m = mode.clone();
        rig.serve(
            OpenAi,
            openai_router(get(move |Query(q): Params| {
                let mode = m.load(Ordering::SeqCst);
                async move {
                    let from = openai_first_day(&q);
                    let down = match mode {
                        0 => ("2026-03-01".."2026-12-01").contains(&from.as_str()),
                        _ => ("2026-03-01".."2026-05-10").contains(&from.as_str()),
                    };
                    if down {
                        status(StatusCode::BAD_GATEWAY)
                    } else {
                        openai_costs(&q, "").into_response()
                    }
                }
            })),
        )
        .await;
        assert_eq!(
            rig.run(OpenAi, "2026-12-28T01:02:00Z").await.unwrap(),
            RunOutcome::Failed
        );
        assert_eq!(
            rig.time(OpenAi, "next_attempt_at").await.as_deref(),
            Some("2026-12-28T01:07:00Z")
        );
        let done = rig.count("activity.coverage").await;

        // The provider is back except for two ranges, which wait for the next day.
        mode.store(1, Ordering::SeqCst);
        assert_eq!(
            rig.run(OpenAi, "2026-12-28T01:07:00Z").await.unwrap(),
            RunOutcome::Failed
        );
        assert!(rig.count("activity.coverage").await > done + 150);
        assert_eq!(
            rig.coverage(OpenAi, "2026-11-15").await.as_deref(),
            Some("complete")
        );
        assert_eq!(
            rig.time(OpenAi, "next_attempt_at").await.as_deref(),
            Some("2026-12-28T02:02:00Z")
        );
    })
    .await;
}
