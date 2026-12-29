//! A day belongs to every configured repository, and a run answers for the configuration that is
//! synced when it stores its result.

use super::gaps::accept;
use super::outcomes::{aws_toml, seed_history};
use super::recovery::*;
use super::*;
use penatia_insights_collector::types::SourceId::{Aws, Github, OpenAi};

/// The part of the status rule of contract §2.2 that reads the three outcome times.
async fn shown(rig: &Rig, source: SourceId) -> String {
    text(
        &rig.owner,
        &format!(
            "SELECT CASE
               WHEN last_failure_at > COALESCE(last_success_at, '-infinity')
                AND last_failure_at > COALESCE(last_incomplete_at, '-infinity') THEN 'error'
               WHEN last_incomplete_at > COALESCE(last_success_at, '-infinity') THEN 'incomplete'
               ELSE 'current' END
             FROM activity.source WHERE id = '{source}'"
        ),
    )
    .await
    .unwrap()
}

/// `fixture/old` has a commit on 21 December. Its details have no line counts (mode 0), its
/// commit list for older days is no JSON (mode 1), or everything is whole (mode 2). Requests of
/// older days are recorded as `repo first-day`.
fn two_repositories(mode: Switch, asked: Seen) -> Router {
    let details = mode.clone();
    Router::new()
        .route(
            "/repos/fixture/{repo}/commits",
            get(
                move |axum::extract::Path(repo): axum::extract::Path<String>, Query(q): Params| {
                    let at = "2026-12-21T10:00:00Z";
                    let (since, until) = (q["since"].clone(), q["until"].clone());
                    if until.as_str() < "2026-12-23" {
                        asked
                            .lock()
                            .unwrap()
                            .push(format!("{repo} {}", &since[..10]));
                    }
                    let mode = mode.load(Ordering::SeqCst);
                    async move {
                        if repo == "old" && since.as_str() <= at && at <= until.as_str() {
                            if mode == 1 {
                                return "not json".to_owned();
                            }
                            format!(
                                r#"[{{"sha":"c1","commit":{{"committer":{{"date":"{at}"}}}}}}]"#
                            )
                        } else {
                            "[]".to_owned()
                        }
                    }
                },
            ),
        )
        .route(
            "/repos/fixture/old/commits/c1",
            get(move || {
                let whole = details.load(Ordering::SeqCst) == 2;
                async move {
                    if whole {
                        r#"{"sha":"c1","stats":{"additions":5,"deletions":1}}"#
                    } else {
                        r#"{"sha":"c1","stats":{}}"#
                    }
                }
            }),
        )
        .route("/repos/fixture/{repo}/pulls", get(|| async { "[]" }))
        .route(
            "/repos/fixture/{repo}/actions/runs",
            get(|| async { r#"{"total_count":0,"workflow_runs":[]}"# }),
        )
}

/// `fixture/old` lacks a part of 21 December when `fixture/new` is added at `added`.
async fn incomplete_then_new(
    db: &TestDb,
    dir: &TempDir,
    mode: &Switch,
    asked: &Seen,
    added: &str,
) -> Rig {
    let entry = accept("github", "2025-12-29", "2026-12-20");
    let toml = |repos: &str| format!("{}{entry}", github_toml(dir, repos));
    let mut rig = Rig::new(db, &github_toml(dir, "\"old\"")).await;
    rig.cfg = sync(&mut rig.cfg_store, &toml("\"old\""), "2026-12-28T00:30:00Z").await;
    rig.serve(Github, two_repositories(mode.clone(), asked.clone()))
        .await;
    assert_eq!(
        rig.run(Github, "2026-12-28T01:05:00Z").await.unwrap(),
        RunOutcome::Incomplete
    );
    assert_eq!(
        rig.coverage(Github, "2026-12-21").await.as_deref(),
        Some("incomplete")
    );
    rig.cfg = sync(&mut rig.cfg_store, &toml("\"old\", \"new\""), added).await;
    asked.lock().unwrap().clear();
    rig
}

/// `position` is the day before the first accepted one; it moves with the 365 days of history.
async fn assert_open_for_old(rig: &Rig, position: &str) {
    assert_eq!(
        rig.coverage(Github, "2026-12-21").await.as_deref(),
        Some("incomplete")
    );
    assert_eq!(rig.time(Github, "last_success_at").await, None);
    assert_eq!(rig.time(Github, "data_as_of").await, None);
    assert_eq!(
        rig.status(Github, "cursor->>'last_day'").await.as_deref(),
        Some("2025-12-28")
    );
    let message = rig.status(Github, "last_error").await.unwrap();
    assert!(
        message.contains("2026-12-21") && message.contains("fixture/old"),
        "{message}"
    );
    assert!(!message.contains("fixture/new"), "{message}");
}

/// The answer for the added repository does not close the day of the other one (Astra R5, new 1).
#[tokio::test]
async fn a_new_repository_does_not_close_the_day_of_another() {
    with_test_db("subset", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let (mode, asked) = (Switch::default(), Seen::default());
        let mut rig = incomplete_then_new(&db, &dir, &mode, &asked, "2026-12-28T01:45:00Z").await;
        for at in ["2026-12-28T02:05:00Z", "2026-12-28T03:05:00Z"] {
            assert_eq!(
                rig.run(Github, at).await.unwrap(),
                RunOutcome::Incomplete,
                "{at}"
            );
            assert_open_for_old(&rig, "2025-12-28").await;
            assert_eq!(shown(&rig, Github).await, "incomplete");
        }
        // Only the new repository was asked; the open day waits for the pass of the next day.
        assert_eq!(*asked.lock().unwrap(), ["new 2026-12-21"]);
        assert!(
            rig.col
                .stale_github_days_for_new_repos()
                .await
                .unwrap()
                .is_empty()
        );

        mode.store(2, Ordering::SeqCst);
        let done = "2026-12-29T01:05:00Z";
        assert_eq!(rig.run(Github, done).await.unwrap(), RunOutcome::Succeeded);
        assert_eq!(
            rig.coverage(Github, "2026-12-21").await.as_deref(),
            Some("complete")
        );
        assert_eq!(rig.time(Github, "data_as_of").await.as_deref(), Some(done));
        assert_eq!(shown(&rig, Github).await, "current");
    })
    .await;
}

/// The retry of the open day fails, then the added repository answers: the run is a failure, and
/// the status shows it (Astra R5, new 1).
#[tokio::test]
async fn a_failed_retry_is_not_hidden_by_a_new_repository() {
    with_test_db("subsetfail", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let (mode, asked) = (Switch::default(), Seen::default());
        let mut rig = incomplete_then_new(&db, &dir, &mode, &asked, "2026-12-29T01:45:00Z").await;
        mode.store(1, Ordering::SeqCst);
        let at = "2026-12-29T02:05:00Z";
        assert_eq!(rig.run(Github, at).await.unwrap(), RunOutcome::Failed);
        let asked = asked.lock().unwrap().clone();
        assert!(asked.contains(&"new 2026-12-21".to_owned()), "{asked:?}");
        assert_eq!(
            rig.time(Github, "last_failure_at").await.as_deref(),
            Some(at)
        );
        assert_eq!(
            rig.status(Github, "last_error_kind").await.as_deref(),
            Some("parse")
        );
        assert_eq!(shown(&rig, Github).await, "error");
        assert_open_for_old(&rig, "2025-12-29").await;

        // An hour later nothing is requested for the day; the status still names its repository.
        assert_eq!(
            rig.run(Github, "2026-12-29T03:05:00Z").await.unwrap(),
            RunOutcome::Incomplete
        );
        assert_eq!(shown(&rig, Github).await, "incomplete");
        assert_open_for_old(&rig, "2025-12-29").await;

        mode.store(2, Ordering::SeqCst);
        assert_eq!(
            rig.run(Github, "2026-12-30T01:05:00Z").await.unwrap(),
            RunOutcome::Succeeded
        );
        assert_eq!(shown(&rig, Github).await, "current");
    })
    .await;
}

/// A failure at the very time of the last success is still the latest outcome (Astra R5, new 1).
#[tokio::test]
async fn a_failure_at_the_time_of_a_success_is_shown() {
    with_test_db("sametime", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let mut rig = Rig::new(&db, &openai_toml(&dir)).await;
        let mode: Switch = Arc::default();
        let m = mode.clone();
        rig.serve(
            OpenAi,
            openai_router(get(move |Query(q): Params| {
                let refuse = m.load(Ordering::SeqCst) == 1;
                let omit = if m.load(Ordering::SeqCst) == 2 {
                    "2026-12-27"
                } else {
                    ""
                };
                async move {
                    if refuse {
                        status(StatusCode::UNAUTHORIZED)
                    } else {
                        openai_costs(&q, omit).into_response()
                    }
                }
            })),
        )
        .await;
        let at = "2026-12-28T01:02:00Z";
        assert_eq!(rig.run(OpenAi, at).await.unwrap(), RunOutcome::Succeeded);
        mode.store(1, Ordering::SeqCst);
        for _ in 0..2 {
            assert_eq!(rig.run(OpenAi, at).await.unwrap(), RunOutcome::Failed);
            assert_eq!(shown(&rig, OpenAi).await, "error");
        }
        assert_eq!(
            rig.time(OpenAi, "last_success_at").await.as_deref(),
            Some(at)
        );
        // The same for an incomplete run, and a failure right behind it.
        mode.store(0, Ordering::SeqCst);
        assert_eq!(rig.run(OpenAi, at).await.unwrap(), RunOutcome::Succeeded);
        assert_eq!(shown(&rig, OpenAi).await, "current");
        mode.store(2, Ordering::SeqCst);
        assert_eq!(rig.run(OpenAi, at).await.unwrap(), RunOutcome::Incomplete);
        assert_eq!(shown(&rig, OpenAi).await, "incomplete");
        mode.store(1, Ordering::SeqCst);
        assert_eq!(rig.run(OpenAi, at).await.unwrap(), RunOutcome::Failed);
        assert_eq!(shown(&rig, OpenAi).await, "error");
    })
    .await;
}

/// The entry is removed or another one is added while a request is held open: the run stores
/// nothing for the old configuration and is no success (Astra R5, new 2).
#[tokio::test]
async fn an_accepted_gap_that_changes_during_a_request_stops_the_run() {
    with_test_db("gaprace", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let toml = openai_toml(&dir);
        let march = format!("{toml}{}", accept("openai", "2026-03-12", "2026-03-12"));
        let both = format!("{march}{}", accept("openai", "2026-05-05", "2026-05-05"));
        let mut rig = Rig::new(&db, &toml).await;
        let good = "2026-12-28T00:02:00Z";
        seed_history(&rig, OpenAi, "2025-12-29", "2026-12-27", good).await;
        rig.owner
            .batch_execute(
                "DELETE FROM activity.coverage WHERE day = '2026-03-12';
                 UPDATE activity.source SET cursor = '{\"last_day\":\"2026-03-11\"}' WHERE id = 'openai';",
            )
            .await
            .unwrap();
        let held = Arc::new(AtomicBool::new(false));
        let (asked, resume) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let (h, a, r) = (held.clone(), asked.clone(), resume.clone());
        rig.serve(
            OpenAi,
            openai_router(get(move |Query(q): Params| {
                let (a, r) = (a.clone(), r.clone());
                let hold = h.swap(false, Ordering::SeqCst);
                async move {
                    if hold {
                        a.notify_one();
                        r.notified().await;
                    }
                    openai_costs(&q, "2026-03-12")
                }
            })),
        )
        .await;
        let mut other = ConfigStore::connect(&db.config_url(), fast_startup()).await.unwrap();
        for (before, after, at, next) in [
            (&march, &toml, "2026-12-28T01:02:00Z", "2026-12-28T02:02:00Z"),
            (&march, &both, "2026-12-28T03:02:00Z", "2026-12-28T04:02:00Z"),
        ] {
            rig.cfg = sync(&mut rig.cfg_store, before, good).await;
            let cursor = rig.status(OpenAi, "cursor").await;
            let success = rig.time(OpenAi, "last_success_at").await;
            let rows = rig.count("activity.coverage").await;
            held.store(true, Ordering::SeqCst);
            let change = async {
                asked.notified().await;
                let cfg = sync(&mut other, after, at).await;
                resume.notify_one();
                cfg
            };
            let (ran, cfg) = tokio::join!(rig.run(OpenAi, at), change);
            let refused = ran.unwrap_err();
            assert!(matches!(refused, StoreError::StaleConfig(_)), "{refused}");
            assert_eq!(rig.time(OpenAi, "last_success_at").await, success);
            assert_eq!(rig.time(OpenAi, "data_as_of").await, success);
            assert_eq!(rig.status(OpenAi, "cursor").await, cursor);
            assert_eq!(rig.count("activity.coverage").await, rows);
            assert_eq!(shown(&rig, OpenAi).await, "error");
            assert!(rig.status(OpenAi, "last_error").await.unwrap().contains("accepted gaps"));

            // The next run goes by the new configuration.
            rig.cfg = cfg;
            let is_open = after == &toml;
            let expected = if is_open { RunOutcome::Incomplete } else { RunOutcome::Succeeded };
            assert_eq!(rig.run(OpenAi, next).await.unwrap(), expected);
            if is_open {
                assert!(rig.status(OpenAi, "last_error").await.unwrap().contains("2026-03-12"));
                assert_eq!(rig.time(OpenAi, "last_success_at").await.as_deref(), Some(good));
                assert_eq!(rig.coverage(OpenAi, "2026-03-12").await.as_deref(), Some("incomplete"));
            }
        }
    })
    .await;
}

/// The checkpoint of a paged AWS answer holds no data, but it holds the accepted ranges.
#[tokio::test]
async fn a_paged_aws_checkpoint_is_refused_after_a_change() {
    with_test_db("pagedrace", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let toml = aws_toml(&dir);
        let mut rig = Rig::new(&db, &toml).await;
        let entry = format!("{toml}{}", accept("aws", "2026-11-03", "2026-11-03"));
        rig.cfg = sync(&mut rig.cfg_store, &entry, "2026-12-28T00:30:00Z").await;
        let (asked, resume) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let (a, r) = (asked.clone(), resume.clone());
        rig.serve(
            Aws,
            Router::new().route(
                "/",
                post(move || {
                    let (a, r) = (a.clone(), r.clone());
                    async move {
                        a.notify_one();
                        r.notified().await;
                        r#"{"ResultsByTime":[],"NextPageToken":"p2"}"#
                    }
                }),
            ),
        )
        .await;
        let mut other = ConfigStore::connect(&db.config_url(), fast_startup())
            .await
            .unwrap();
        let change = async {
            asked.notified().await;
            sync(&mut other, &toml, "2026-12-28T01:00:01Z").await;
            resume.notify_one();
        };
        let (ran, ()) = tokio::join!(rig.run(Aws, "2026-12-28T01:00:00Z"), change);
        assert!(matches!(ran, Err(StoreError::StaleConfig(_))), "{ran:?}");
        assert_eq!(rig.status(Aws, "cursor").await, None);
        assert_eq!(shown(&rig, Aws).await, "error");
    })
    .await;
}

/// The file was edited without `sync-config`: the collector does not go by it, so the note and
/// the collector never disagree. The note is short, the comparison is exact (Fable R5-1, R5-2).
#[tokio::test]
async fn the_note_is_short_and_a_run_needs_the_synced_gaps() {
    with_test_db("gapnote", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let toml = openai_toml(&dir);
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
        // 40 single days, every second day from 1 February on.
        let entries = |days: i64| -> String {
            (0..days)
                .map(|n| {
                    let day = format_date(sub_days(parse_date("2026-02-01").unwrap(), -2 * n));
                    accept("openai", &day, &day)
                })
                .collect()
        };
        let many = format!("{toml}{}", entries(40));
        rig.cfg = sync(&mut rig.cfg_store, &many, "2026-12-28T00:30:00Z").await;
        let note = rig.status(OpenAi, "note").await.unwrap();
        assert!(
            note.chars().count() <= 200,
            "{} characters: {note}",
            note.chars().count()
        );
        assert!(
            note.starts_with("Daily cost buckets, UTC; 40 accepted gaps: 2026-02-01"),
            "{note}"
        );
        assert!(note.contains(" more"), "{note}");
        let good = "2026-12-28T01:02:00Z";
        assert_eq!(rig.run(OpenAi, good).await.unwrap(), RunOutcome::Succeeded);

        // An edit behind the shown ranges, without an entry, and with another spelling.
        for (edited, allowed) in [
            (format!("{toml}{}", entries(39)), false),
            (toml.clone(), false),
            (
                format!("{many}{}", accept("openai", "2026-02-01", "2026-02-01")),
                true,
            ),
        ] {
            rig.cfg = InsightsConfig::parse_and_validate(&edited).unwrap().0;
            hits.store(0, Ordering::SeqCst);
            let ran = rig.run(OpenAi, "2026-12-28T02:02:00Z").await;
            if allowed {
                assert_eq!(ran.unwrap(), RunOutcome::Succeeded);
                continue;
            }
            let refused = ran.unwrap_err();
            assert!(matches!(refused, StoreError::StaleConfig(_)), "{refused}");
            assert!(refused.to_string().contains("sync-config"), "{refused}");
            assert_eq!(hits.load(Ordering::SeqCst), 0);
            assert_eq!(
                rig.time(OpenAi, "last_success_at").await.as_deref(),
                Some(good)
            );
            assert_eq!(
                rig.status(OpenAi, "note").await.as_deref(),
                Some(note.as_str())
            );
            assert!(
                rig.status(OpenAi, "last_error")
                    .await
                    .unwrap()
                    .contains("sync-config")
            );
        }
    })
    .await;
}
