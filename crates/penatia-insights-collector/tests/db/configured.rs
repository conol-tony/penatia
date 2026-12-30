//! A day belongs to every configured repository, and a run answers for the configuration that is
//! synced when it stores its result.

use super::gaps::accept;
use super::outcomes::{aws_toml, seed_history};
use super::recovery::*;
use super::*;
use penatia_insights_collector::runner::run_loop;
use penatia_insights_collector::types::SourceId::{Aws, Fx, Github, OpenAi};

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
        Some(position)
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

/// Every repository has one commit on 21 December. Its details have no line counts (mode 0), the
/// commit lists of older days are no JSON except for `new` (mode 1), everything is whole (mode 2),
/// or every list is refused with 401 (mode 3). Repositories in `whole` always answer in full.
fn commits_without_counts(mode: Switch, whole: &'static [&'static str]) -> Router {
    let details = mode.clone();
    Router::new()
        .route(
            "/repos/fixture/{repo}/commits",
            get(
                move |axum::extract::Path(repo): axum::extract::Path<String>, Query(q): Params| {
                    let at = "2026-12-21T10:00:00Z";
                    let asked = q["since"].as_str() <= at && at <= q["until"].as_str();
                    let mode = mode.load(Ordering::SeqCst);
                    async move {
                        match (asked, mode) {
                            (_, 3) => status(StatusCode::UNAUTHORIZED),
                            (true, 1) if repo != "new" => "not json".into_response(),
                            (true, _) => format!(
                                r#"[{{"sha":"c1","commit":{{"committer":{{"date":"{at}"}}}}}}]"#
                            )
                            .into_response(),
                            _ => "[]".into_response(),
                        }
                    }
                },
            ),
        )
        .route(
            "/repos/fixture/{repo}/commits/c1",
            get(
                move |axum::extract::Path(repo): axum::extract::Path<String>| {
                    let is_whole =
                        details.load(Ordering::SeqCst) == 2 || whole.contains(&repo.as_str());
                    async move {
                        if is_whole {
                            r#"{"sha":"c1","stats":{"additions":5,"deletions":1}}"#
                        } else {
                            r#"{"sha":"c1","stats":{}}"#
                        }
                    }
                },
            ),
        )
        .route("/repos/fixture/{repo}/pulls", get(|| async { "[]" }))
        .route(
            "/repos/fixture/{repo}/actions/runs",
            get(|| async { r#"{"total_count":0,"workflow_runs":[]}"# }),
        )
}

/// GitHub with these repositories; everything before 21 December is accepted.
fn from_21_december(dir: &TempDir, repos: &[String]) -> String {
    let list: Vec<String> = repos.iter().map(|repo| format!("\"{repo}\"")).collect();
    format!(
        "{}{}",
        github_toml(dir, &list.join(", ")),
        accept("github", "2025-12-29", "2026-12-20")
    )
}

/// The open day, its named repositories and the number of repositories that are only counted.
async fn named(rig: &Rig) -> (Vec<String>, usize) {
    let message = rig.status(Github, "last_error").await.unwrap();
    named_in(&message)
        .unwrap_or_else(|| panic!("the day and its repositories are missing: {message}"))
}

fn named_in(message: &str) -> Option<(Vec<String>, usize)> {
    assert!(message.chars().count() <= 300, "{message}");
    let (_, after) = message.split_once("day 2026-12-21 is uncertified for ")?;
    let mut more = 0;
    let mut names = Vec::new();
    for item in after.split(';').next().unwrap().split(", ") {
        match item
            .strip_suffix(" more")
            .map(|rest| rest.trim_start_matches("and "))
        {
            Some(count) => more = count.parse().unwrap(),
            None => names.push(item.strip_prefix("fixture/").expect(message).to_owned()),
        }
    }
    Some((names, more))
}

/// A new process: nothing is known but the database.
async fn restart(rig: &mut Rig, db: &TestDb) {
    rig.col = CollectorStore::connect(&db.collector_url(), fast_startup())
        .await
        .unwrap();
}

/// Names that do not fit into the status roll nothing back (Astra R6, new 1).
#[tokio::test]
async fn long_repository_names_do_not_roll_back_the_incomplete_day() {
    with_test_db("longnames", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        // 98 characters each with the owner.
        let repos: Vec<String> = ["a", "b", "c", "d"].map(|c| c.repeat(90)).to_vec();
        let mut rig = Rig::new(&db, &github_toml(&dir, &format!("\"{}\"", repos[0]))).await;
        rig.cfg = sync(
            &mut rig.cfg_store,
            &from_21_december(&dir, &repos),
            "2026-12-28T00:30:00Z",
        )
        .await;
        let mode = Switch::default();
        rig.serve(Github, commits_without_counts(mode.clone(), &[]))
            .await;
        let verified =
            "activity.observation WHERE metric = 'commits' AND day = '2026-12-21' AND value = 1";
        for at in ["2026-12-28T01:05:00Z", "2026-12-28T02:05:00Z"] {
            assert_eq!(
                rig.run(Github, at).await.unwrap(),
                RunOutcome::Incomplete,
                "{at}"
            );
            assert_eq!(
                rig.coverage(Github, "2026-12-21").await.as_deref(),
                Some("incomplete")
            );
            assert_eq!(rig.count(verified).await, 4);
            assert_eq!(rig.count("activity.coverage").await, 8);
            let (names, more) = named(&rig).await;
            assert_eq!(names[..], repos[..2], "whole names, as many as fit");
            assert_eq!(more, 2);
            assert_eq!(shown(&rig, Github).await, "incomplete");
        }
        // An error leaves room for the open day, and a new process still knows the number.
        mode.store(1, Ordering::SeqCst);
        restart(&mut rig, &db).await;
        assert_eq!(
            rig.run(Github, "2026-12-29T01:05:00Z").await.unwrap(),
            RunOutcome::Failed
        );
        let message = rig.status(Github, "last_error").await.unwrap();
        assert!(
            message.starts_with("days 2026-12-21 to 2026-12-21: "),
            "{message}"
        );
        let (names, more) = named(&rig).await;
        assert_eq!((names.len() + more, &names[0]), (4, &repos[0]));
        assert_eq!(shown(&rig, Github).await, "error");
        mode.store(0, Ordering::SeqCst);
        restart(&mut rig, &db).await;
        assert_eq!(
            rig.run(Github, "2026-12-29T02:05:00Z").await.unwrap(),
            RunOutcome::Incomplete
        );
        let (names, more) = named(&rig).await;
        assert_eq!(names.len() + more, 4);

        // Repositories added later: their long names do not roll back anything either.
        mode.store(2, Ordering::SeqCst);
        assert_eq!(
            rig.run(Github, "2026-12-30T01:05:00Z").await.unwrap(),
            RunOutcome::Succeeded
        );
        let more: Vec<String> = ["a", "b", "c", "d", "e", "f", "g"]
            .map(|c| c.repeat(90))
            .to_vec();
        rig.cfg = sync(
            &mut rig.cfg_store,
            &from_21_december(&dir, &more),
            "2026-12-30T01:30:00Z",
        )
        .await;
        assert_eq!(
            rig.run(Github, "2026-12-30T02:05:00Z").await.unwrap(),
            RunOutcome::Succeeded
        );
    })
    .await;
}

/// All repositories of the open day stay in the status until the day is whole, also when their
/// number changes and after a restart (Astra R6, new 3).
#[tokio::test]
async fn every_incomplete_repository_stays_in_the_status() {
    with_test_db("fourrepos", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let ids = |names: &str| -> Vec<String> { names.split(' ').map(str::to_owned).collect() };
        let mut rig = Rig::new(&db, &github_toml(&dir, "\"r1\"")).await;
        rig.cfg = sync(
            &mut rig.cfg_store,
            &from_21_december(&dir, &ids("ok r1 r2 r3 r4")),
            "2026-12-28T00:30:00Z",
        )
        .await;
        let mode = Switch::default();
        rig.serve(Github, commits_without_counts(mode.clone(), &["ok"]))
            .await;
        let mut seen = Vec::new();
        for at in [
            "2026-12-28T01:05:00Z",
            "2026-12-28T02:05:00Z",
            "2026-12-28T03:05:00Z",
        ] {
            assert_eq!(rig.run(Github, at).await.unwrap(), RunOutcome::Incomplete);
            seen.push(named(&rig).await);
            restart(&mut rig, &db).await;
        }
        let counts: Vec<usize> = seen
            .iter()
            .map(|(names, more)| names.len() + more)
            .collect();
        assert_eq!(counts, [4, 4, 4], "no repository is lost between runs");
        for found in seen {
            assert_eq!(found, (ids("r1 r2 r3 r4"), 0));
        }
        // A fifth one is added and lacks the same day, then one is removed.
        for (repos, open, synced, at) in [
            (
                "ok r1 r2 r3 r4 r5",
                "r1 r2 r3 r4 r5",
                "2026-12-28T03:30:00Z",
                "2026-12-28T04:05:00Z",
            ),
            (
                "ok r1 r2 r4 r5",
                "r1 r2 r4 r5",
                "2026-12-28T04:30:00Z",
                "2026-12-28T05:05:00Z",
            ),
        ] {
            rig.cfg = sync(
                &mut rig.cfg_store,
                &from_21_december(&dir, &ids(repos)),
                synced,
            )
            .await;
            assert_eq!(rig.run(Github, at).await.unwrap(), RunOutcome::Incomplete);
            assert_eq!(named(&rig).await, (ids(open), 0), "{at}");
        }
        // The file differs from the synced list: the error keeps the four.
        let synced = rig.cfg.clone();
        rig.cfg = InsightsConfig::parse_and_validate(&from_21_december(&dir, &ids("ok r1")))
            .unwrap()
            .0;
        rig.run(Github, "2026-12-28T06:05:00Z").await.unwrap_err();
        assert!(
            rig.status(Github, "last_error")
                .await
                .unwrap()
                .contains("sync-config")
        );
        assert_eq!(named(&rig).await, (ids("r1 r2 r4 r5"), 0));
        rig.cfg = synced;
        assert_eq!(
            rig.run(Github, "2026-12-28T06:06:00Z").await.unwrap(),
            RunOutcome::Incomplete
        );
        assert_eq!(named(&rig).await, (ids("r1 r2 r4 r5"), 0));
        // The retry of the next day fails: the same four. Then the day is repaired.
        mode.store(1, Ordering::SeqCst);
        assert_eq!(
            rig.run(Github, "2026-12-29T01:05:00Z").await.unwrap(),
            RunOutcome::Failed
        );
        assert_eq!(named(&rig).await, (ids("r1 r2 r4 r5"), 0));
        mode.store(2, Ordering::SeqCst);
        assert_eq!(
            rig.run(Github, "2026-12-30T01:05:00Z").await.unwrap(),
            RunOutcome::Succeeded
        );
        assert_eq!(rig.status(Github, "last_error").await, None);
        assert_eq!(
            rig.coverage(Github, "2026-12-21").await.as_deref(),
            Some("complete")
        );
    })
    .await;
}

/// Every order of outcomes at one instant, and after the clock was set back: the status is the
/// outcome of the latest run (Astra R6, new 2).
#[tokio::test]
async fn the_status_is_the_outcome_of_the_latest_run() {
    with_test_db("sameinstant", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let mut rig = Rig::new(&db, &openai_toml(&dir)).await;
        let mode: Switch = Arc::default();
        let m = mode.clone();
        rig.serve(
            OpenAi,
            openai_router(get(move |Query(q): Params| {
                let mode = m.load(Ordering::SeqCst);
                async move {
                    match mode {
                        0 => openai_costs(&q, "").into_response(),
                        1 => status(StatusCode::UNAUTHORIZED),
                        _ => openai_costs(&q, "2026-12-27").into_response(),
                    }
                }
            })),
        )
        .await;
        let same = "2026-12-28T01:02:00Z";
        // 0 success, 1 failure, 2 incomplete; every outcome follows every other one.
        let mut runs: Vec<(usize, &str)> = [0, 1, 2, 1, 2, 0, 2, 0, 1, 0, 0, 1, 1, 2, 2, 0]
            .map(|mode| (mode, same))
            .to_vec();
        for mode in [1, 2, 0, 2, 1, 0] {
            runs.push((mode, "2026-12-28T00:02:00Z"));
        }
        for (nth, (answer, at)) in runs.into_iter().enumerate() {
            mode.store(answer, Ordering::SeqCst);
            let (outcome, status) = [
                (RunOutcome::Succeeded, "current"),
                (RunOutcome::Failed, "error"),
                (RunOutcome::Incomplete, "incomplete"),
            ][answer];
            assert_eq!(rig.run(OpenAi, at).await.unwrap(), outcome, "run {nth}");
            assert_eq!(shown(&rig, OpenAi).await, status, "run {nth}");
            let kind = rig.status(OpenAi, "last_error_kind").await;
            assert_eq!(
                kind.as_deref(),
                (answer == 1).then_some("auth"),
                "run {nth}"
            );
            assert_eq!(
                rig.status(OpenAi, "last_error").await.is_some(),
                answer != 0,
                "run {nth}"
            );
            assert_eq!(
                rig.time(OpenAi, "last_attempt_at").await.as_deref(),
                Some(at)
            );
        }
    })
    .await;
}

/// A source whose file was edited runs again with the next pass after `sync-config`, also a
/// daily one (Fable R6-1).
#[tokio::test]
async fn a_refused_source_runs_again_with_the_next_pass() {
    with_test_db("refusedsoon", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let toml = "[fx]\nenabled = true\n";
        let mut rig = Rig::new(&db, toml).await;
        rig.serve(
            Fx,
            Router::new().route(
                "/v1/{range}",
                get(
                    |axum::extract::Path(range): axum::extract::Path<String>| async move {
                        fx_body(&range)
                    },
                ),
            ),
        )
        .await;
        let edited = format!("{toml}{}", accept("fx", "2026-03-10", "2026-03-10"));
        let path = dir.path().join("insights.toml");
        std::fs::write(&path, &edited).unwrap();
        let at = "2026-12-27T22:30:00Z";
        let clock = FixedClock(parse_rfc3339(at).unwrap());
        let opts = RunnerOptions {
            poll_interval: Duration::from_millis(50),
            ..test_runner_opts()
        };
        let (stop, cancel) = (rig.stop.clone(), rig.cancel.clone());
        let (owner, cfg_store) = (&rig.owner, &mut rig.cfg_store);
        let last = |column: &'static str| async move {
            text(
                owner,
                &format!("SELECT {column}::text FROM activity.source WHERE id = 'fx'"),
            )
            .await
        };
        let watch = async {
            let mut refused = false;
            for _ in 0..100 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if !refused && last("last_failure_at").await.is_some() {
                    assert!(last("last_error").await.unwrap().contains("sync-config"));
                    refused = true;
                    sync(cfg_store, &edited, at).await;
                } else if refused && last("last_success_at").await.is_some() {
                    break;
                }
            }
            stop.send(true).unwrap();
            refused
        };
        let (ran, refused) = tokio::join!(
            run_loop(
                &mut rig.col,
                &rig.http,
                &path,
                &rig.ep,
                &clock,
                opts,
                cancel
            ),
            watch
        );
        ran.unwrap();
        assert!(refused);
        assert_eq!(
            rig.time(Fx, "last_success_at").await.as_deref(),
            Some(at),
            "a day later otherwise"
        );
        assert_eq!(rig.time(Fx, "last_failure_at").await, None);
    })
    .await;
}

/// The live window is refused with 401 while one of its days is open. The repositories stay in the
/// status and are complete when the day has become an older one (Astra R7, 1).
#[tokio::test]
async fn a_refused_live_window_keeps_the_repositories_of_its_open_day() {
    for (name, is_refused) in [("live401no", false), ("live401", true)] {
        with_test_db(name, true, move |db, _ctl| async move {
            let dir = TempDir::new().unwrap();
            let ids =
                |names: &str| -> Vec<String> { names.split(' ').map(str::to_owned).collect() };
            let mut rig = Rig::new(&db, &github_toml(&dir, "\"r1\"")).await;
            let toml = |repos: &str| {
                let list: Vec<String> = ids(repos).iter().map(|r| format!("\"{r}\"")).collect();
                let gap = accept("github", "2025-12-20", "2026-12-20");
                format!("{}{gap}", github_toml(&dir, &list.join(", ")))
            };
            rig.cfg = sync(
                &mut rig.cfg_store,
                &toml("ok r1 r2 r3 r4"),
                "2026-12-27T00:30:00Z",
            )
            .await;
            let mode = Switch::default();
            rig.serve(Github, commits_without_counts(mode.clone(), &["ok"]))
                .await;
            // 21 December is the first day of the live window of 27 December.
            for at in ["2026-12-27T01:05:00Z", "2026-12-27T02:05:00Z"] {
                assert_eq!(rig.run(Github, at).await.unwrap(), RunOutcome::Incomplete);
                assert_eq!(named(&rig).await, (ids("r1 r2 r3 r4"), 0));
            }
            let mut seen = Vec::new();
            if is_refused {
                mode.store(3, Ordering::SeqCst);
            }
            for at in ["2026-12-27T03:05:00Z", "2026-12-27T04:05:00Z"] {
                rig.run(Github, at).await.unwrap();
                assert_eq!(shown(&rig, Github).await == "error", is_refused);
                assert_eq!(
                    rig.status(Github, "last_error_kind").await.as_deref(),
                    is_refused.then_some("auth")
                );
                seen.push(rig.status(Github, "last_error").await.unwrap());
            }
            restart(&mut rig, &db).await;
            rig.cfg = sync(
                &mut rig.cfg_store,
                &toml("ok r1 r2 r3 r4 new"),
                "2026-12-28T00:30:00Z",
            )
            .await;
            // The older day is no JSON for the old repositories; the new one lacks its line counts.
            mode.store(1, Ordering::SeqCst);
            for (at, outcome) in [
                ("2026-12-28T01:05:00Z", RunOutcome::Failed),
                ("2026-12-28T02:05:00Z", RunOutcome::Incomplete),
            ] {
                assert_eq!(rig.run(Github, at).await.unwrap(), outcome);
                seen.push(rig.status(Github, "last_error").await.unwrap());
            }
            let four = Some((ids("r1 r2 r3 r4"), 0));
            let five = Some((ids("new r1 r2 r3 r4"), 0));
            let found: Vec<_> = seen.iter().map(|message| named_in(message)).collect();
            assert_eq!(
                found,
                [four.clone(), four, five.clone(), five],
                "{name}: {seen:#?}"
            );
            assert_eq!(
                rig.coverage(Github, "2026-12-21").await.as_deref(),
                Some("incomplete")
            );
            mode.store(2, Ordering::SeqCst);
            assert_eq!(
                rig.run(Github, "2026-12-29T01:05:00Z").await.unwrap(),
                RunOutcome::Succeeded
            );
            assert_eq!(rig.status(Github, "last_error").await, None);
        })
        .await;
    }
}

/// A run of another source does not touch what is known about GitHub: the number stays exact when
/// a repository that is only counted is removed (Astra R7, 2).
#[tokio::test]
async fn another_source_does_not_change_the_number_of_repositories() {
    with_test_db("othersource", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let long = |names: &[&str]| -> Vec<String> {
            let long = names.iter().map(|name| name.repeat(90));
            std::iter::once("ok".to_owned()).chain(long).collect()
        };
        let toml =
            |repos: &[String]| format!("{}{}", from_21_december(&dir, repos), openai_toml(&dir));
        let start = format!("{}{}", github_toml(&dir, "\"ok\""), openai_toml(&dir));
        let mut rig = Rig::new(&db, &start).await;
        let four = long(&["a", "b", "c", "d"]);
        rig.cfg = sync(&mut rig.cfg_store, &toml(&four), "2026-12-28T00:30:00Z").await;
        rig.serve(Github, commits_without_counts(Switch::default(), &["ok"]))
            .await;
        rig.serve(
            OpenAi,
            openai_router(get(|Query(q): Params| async move { openai_costs(&q, "") })),
        )
        .await;
        assert_eq!(
            rig.run(Github, "2026-12-28T01:05:00Z").await.unwrap(),
            RunOutcome::Incomplete
        );
        assert_eq!(named(&rig).await, (four[1..3].to_vec(), 2));
        assert_eq!(
            rig.run(OpenAi, "2026-12-28T02:15:00Z").await.unwrap(),
            RunOutcome::Succeeded
        );
        rig.cfg = sync(
            &mut rig.cfg_store,
            &toml(&four[..4]),
            "2026-12-28T02:30:00Z",
        )
        .await;
        for at in ["2026-12-28T03:05:00Z", "2026-12-28T04:05:00Z"] {
            assert_eq!(rig.run(Github, at).await.unwrap(), RunOutcome::Incomplete);
            assert_eq!(named(&rig).await, (four[1..3].to_vec(), 1), "{at}");
        }
    })
    .await;
}

/// The database refuses the answer that would have closed the day: the day is still open, and so
/// are its repositories.
#[tokio::test]
async fn a_refused_write_keeps_the_repositories_of_the_open_day() {
    with_test_db("refusedwrite", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let repos = ["ok", "r1", "r2"].map(str::to_owned);
        let mut rig = Rig::new(&db, &github_toml(&dir, "\"r1\"")).await;
        rig.cfg = sync(
            &mut rig.cfg_store,
            &from_21_december(&dir, &repos),
            "2026-12-28T00:30:00Z",
        )
        .await;
        let mode = Switch::default();
        rig.serve(Github, commits_without_counts(mode.clone(), &["ok"]))
            .await;
        let open = (repos[1..].to_vec(), 0);
        assert_eq!(
            rig.run(Github, "2026-12-28T01:05:00Z").await.unwrap(),
            RunOutcome::Incomplete
        );
        assert_eq!(named(&rig).await, open);
        rig.owner
            .batch_execute(
                "ALTER TABLE activity.coverage ADD CONSTRAINT refused
                 CHECK (day <> '2026-12-21' OR state <> 'complete') NOT VALID",
            )
            .await
            .unwrap();
        mode.store(2, Ordering::SeqCst);
        assert_eq!(
            rig.run(Github, "2026-12-29T01:05:00Z").await.unwrap(),
            RunOutcome::Failed
        );
        let message = rig.status(Github, "last_error").await.unwrap();
        assert!(message.starts_with("database commit failed"), "{message}");
        assert_eq!(named(&rig).await, open);
        rig.owner
            .batch_execute("ALTER TABLE activity.coverage DROP CONSTRAINT refused")
            .await
            .unwrap();
        assert_eq!(
            rig.run(Github, "2026-12-29T02:05:00Z").await.unwrap(),
            RunOutcome::Succeeded
        );
    })
    .await;
}

/// The status holds the names of one day only. When those of an open day are not known, an added
/// repository is not shown as if it were the only one.
#[tokio::test]
async fn an_added_repository_is_not_named_alone_when_the_others_are_unknown() {
    with_test_db("unknownrepos", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let repos = ["ok", "r1", "r2", "new"].map(str::to_owned);
        let mut rig = Rig::new(&db, &github_toml(&dir, "\"r1\"")).await;
        rig.cfg = sync(&mut rig.cfg_store, &from_21_december(&dir, &repos[..3]), "2026-12-28T00:30:00Z").await;
        rig.serve(Github, commits_without_counts(Switch::default(), &["ok"])).await;
        assert_eq!(
            rig.run(Github, "2026-12-28T01:05:00Z").await.unwrap(),
            RunOutcome::Incomplete
        );
        // As after a restart when the status named the repositories of an earlier day.
        rig.owner
            .batch_execute(
                "UPDATE activity.source SET last_error = 'day 2026-12-21 is uncertified' WHERE id = 'github'",
            )
            .await
            .unwrap();
        restart(&mut rig, &db).await;
        rig.cfg = sync(&mut rig.cfg_store, &from_21_december(&dir, &repos), "2026-12-28T01:30:00Z").await;
        assert_eq!(
            rig.run(Github, "2026-12-28T02:05:00Z").await.unwrap(),
            RunOutcome::Incomplete
        );
        let message = rig.status(Github, "last_error").await.unwrap();
        assert!(message.starts_with("day 2026-12-21 is uncertified"), "{message}");
        assert_eq!(named_in(&message), None, "{message}");
        // The next pass asks every repository and names them all.
        assert_eq!(
            rig.run(Github, "2026-12-29T01:05:00Z").await.unwrap(),
            RunOutcome::Incomplete
        );
        let (names, more) = named(&rig).await;
        assert_eq!((names.join(" ").as_str(), more), ("new r1 r2", 0));
    })
    .await;
}

/// An enabled source whose secret cannot be used is switched off, and `sync-config` says so with
/// the file and the reason, never with the content (verification, defect 2).
#[tokio::test]
async fn sync_config_reports_sources_whose_secret_cannot_be_read() {
    with_test_db("syncsecret", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let toml = format!(
            "{}{}[anthropic]\nenabled = true\ntoken_file = \"{}/absent\"\n[fx]\nenabled = true\n",
            openai_toml(&dir),
            openrouter_toml(&dir),
            dir.path().display()
        );
        let path = dir.path().join("insights.toml");
        std::fs::write(&path, toml).unwrap();
        let oai = dir.path().join("oai");
        let two_lines = "opaque_openai_value_5522\nopaque_second_line_5522\n";
        std::fs::write(&oai, two_lines).unwrap();
        let owner = db.connect_owner().await;
        let sync = || {
            run_cmd(
                env!("CARGO_BIN_EXE_penatia-insights-collector").into(),
                ["sync-config", "--config", path.to_str().unwrap()]
                    .map(str::to_owned)
                    .to_vec(),
                vec![(
                    "PENATIA_INSIGHTS_CONFIG_DATABASE_URL".to_owned(),
                    db.config_url(),
                )],
            )
        };
        let configured = async || {
            text(
                &owner,
                "SELECT string_agg(id, ' ' ORDER BY id) FROM activity.source WHERE configured",
            )
            .await
            .unwrap()
        };
        let printed = |out: &std::process::Output| {
            let all = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(!all.contains("opaque_"), "{all}");
            all
        };

        let out = sync().await;
        let said = printed(&out);
        // The rest of the file is synced: the command did its work.
        assert!(out.status.success(), "{said}");
        assert_eq!(configured().await, "fx openrouter");
        let line = |source: &str| {
            said.lines()
                .find(|line| line.trim_start().starts_with(&format!("{source}: ")))
                .unwrap_or_else(|| panic!("nothing is said about {source}: {said}"))
                .to_owned()
        };
        assert!(line("openai").contains(oai.to_str().unwrap()));
        assert!(line("anthropic").contains("/absent"));
        assert!(line("anthropic").contains("does not exist"));
        assert!(!said.contains("openrouter"), "{said}");
        assert!(!said.contains("Configuration synced."), "{said}");

        // Not readable for the user of the process. Root may read everything.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(&oai, "opaque_openai_value_5522").unwrap();
            std::fs::set_permissions(&oai, std::fs::Permissions::from_mode(0o000)).unwrap();
            if std::fs::read(&oai).is_err() {
                let said = printed(&sync().await);
                assert!(said.contains("permission denied"), "{said}");
                assert_eq!(configured().await, "fx openrouter");
            }
            std::fs::set_permissions(&oai, std::fs::Permissions::from_mode(0o400)).unwrap();
        }
        write_secret(&dir, "absent", "opaque_anthropic_value_5524");
        let out = sync().await;
        assert!(out.status.success());
        printed(&out);
        assert_eq!(out.stdout, b"Configuration synced.\n");
        assert_eq!(configured().await, "anthropic fx openai openrouter");
    })
    .await;
}

/// `insights.toml` becomes invalid while the collector runs: the status says so, and the source
/// runs as soon as the file is right again, also a daily one (verification, defect 3).
#[tokio::test]
async fn an_invalid_file_is_shown_and_the_source_runs_once_it_is_corrected() {
    with_test_db("invalidfile", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("insights.toml");
        let good = "[fx]\nenabled = true\n";
        let mut rig = Rig::new(&db, good).await;
        rig.serve(
            Fx,
            Router::new().route(
                "/v1/{range}",
                get(
                    |axum::extract::Path(range): axum::extract::Path<String>| async move {
                        fx_body(&range)
                    },
                ),
            ),
        )
        .await;
        // Broken syntax, an unknown field, an accepted gap that is not over, and no file at all.
        let gap = format!("{good}{}", accept("fx", "2026-12-01", "2026-12-31"));
        let steps = [
            (Some("[fx\nopaque_line_5525"), "invalid TOML syntax"),
            (
                Some("[fx]\nenabled = true\nopaque_5525 = 1\n"),
                "unknown configuration field",
            ),
            (Some(gap.as_str()), "accepted_gap for 'fx'"),
            (None, "failed to read config"),
        ];
        let put = |text: Option<&str>| match text {
            Some(text) => std::fs::write(&path, text).unwrap(),
            None => std::fs::remove_file(&path).unwrap(),
        };
        put(steps[0].0);
        let at = "2026-12-27T22:30:00Z";
        let clock = FixedClock(parse_rfc3339(at).unwrap());
        let opts = RunnerOptions {
            poll_interval: Duration::from_millis(50),
            ..test_runner_opts()
        };
        let (stop, cancel) = (rig.stop.clone(), rig.cancel.clone());
        let owner = &rig.owner;
        let last = async |column: &str| {
            text(
                owner,
                &format!("SELECT {column}::text FROM activity.source WHERE id = 'fx'"),
            )
            .await
        };
        let watch = async {
            let mut seen = Vec::new();
            for (nth, (_, expected)) in steps.iter().enumerate() {
                let mut message = None;
                for _ in 0..EVENT_POLLS {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    message = last("last_error").await;
                    if message.as_ref().is_some_and(|text| text.contains(expected)) {
                        break;
                    }
                }
                seen.push((
                    message,
                    last("last_error_kind").await,
                    last("last_success_at").await,
                ));
                put(steps.get(nth + 1).map_or(Some(good), |step| step.0));
            }
            for _ in 0..EVENT_POLLS {
                tokio::time::sleep(Duration::from_millis(50)).await;
                if last("last_success_at").await.is_some() {
                    break;
                }
            }
            stop.send(true).unwrap();
            seen
        };
        let (ran, seen) = tokio::join!(
            run_loop(
                &mut rig.col,
                &rig.http,
                &path,
                &rig.ep,
                &clock,
                opts,
                cancel
            ),
            watch
        );
        ran.unwrap();
        for ((_, expected), (message, kind, success)) in steps.iter().zip(&seen) {
            let message = message.as_deref().unwrap_or_default();
            assert!(message.contains(expected), "{expected}: {seen:#?}");
            assert!(message.contains("insights.toml"), "{message}");
            assert!(!message.contains("opaque_line"), "{message}");
            assert_eq!(kind.as_deref(), Some("upstream"));
            assert_eq!(*success, None);
        }
        assert_eq!(
            rig.time(Fx, "last_success_at").await.as_deref(),
            Some(at),
            "a day later otherwise"
        );
        assert_eq!(rig.status(Fx, "last_error").await, None);
    })
    .await;
}

/// 22 December lacks `r1`; 21 December only lacks `r3`, which was added later. A request for the
/// 22nd fails: the status names the open day and `r1` (verification, defect 5).
#[tokio::test]
async fn a_failed_run_names_the_open_day_not_one_that_lacks_an_added_repository() {
    for (name, is_restarted) in [("openfirst", false), ("openfirstnew", true)] {
        with_test_db(name, true, move |db, _ctl| async move {
            let dir = TempDir::new().unwrap();
            let toml = |repos: &str| {
                let gap = accept("github", "2025-12-20", "2026-12-20");
                format!("{}{gap}", github_toml(&dir, repos))
            };
            let mut rig = Rig::new(&db, &github_toml(&dir, "\"r1\"")).await;
            rig.cfg = sync(
                &mut rig.cfg_store,
                &toml("\"r1\", \"r2\""),
                "2026-12-30T02:00:00Z",
            )
            .await;
            // Mode 0: the two days lack line counts. 1: the 22nd fails. 2: all is refused. 3: whole.
            let mode = Switch::default();
            let (lists, details) = (mode.clone(), mode.clone());
            let router = Router::new()
                .route(
                    "/repos/fixture/{repo}/commits",
                    get(
                        move |axum::extract::Path(repo): axum::extract::Path<String>,
                              Query(q): Params| {
                            let day = match repo.as_str() {
                                "r1" => "2026-12-22",
                                _ => "2026-12-21",
                            };
                            let at = format!("{day}T10:00:00Z");
                            let asked = q["since"] <= at && at <= q["until"];
                            let mode = lists.load(Ordering::SeqCst);
                            async move {
                                match mode {
                                    1 if q["since"].starts_with("2026-12-22") => {
                                        status(StatusCode::INTERNAL_SERVER_ERROR)
                                    }
                                    2 => status(StatusCode::UNAUTHORIZED),
                                    _ if asked && repo != "r2" => format!(
                                        r#"[{{"sha":"{repo}","commit":{{"committer":{{"date":"{at}"}}}}}}]"#
                                    )
                                    .into_response(),
                                    _ => "[]".into_response(),
                                }
                            }
                        },
                    ),
                )
                .route(
                    "/repos/fixture/{repo}/commits/{sha}",
                    get(move || {
                        let is_whole = details.load(Ordering::SeqCst) == 3;
                        async move {
                            if is_whole {
                                r#"{"sha":"c","stats":{"additions":5,"deletions":1}}"#
                            } else {
                                r#"{"sha":"c","stats":{}}"#
                            }
                        }
                    }),
                )
                .route("/repos/fixture/{repo}/pulls", get(|| async { "[]" }))
                .route(
                    "/repos/fixture/{repo}/actions/runs",
                    get(|| async { r#"{"total_count":0,"workflow_runs":[]}"# }),
                );
            rig.serve(Github, router).await;
            let open = "day 2026-12-22 is uncertified for fixture/r1";
            assert_eq!(
                rig.run(Github, "2026-12-30T03:05:00Z").await.unwrap(),
                RunOutcome::Incomplete
            );
            rig.cfg = sync(
                &mut rig.cfg_store,
                &toml("\"r1\", \"r2\", \"r3\""),
                "2026-12-30T03:30:00Z",
            )
            .await;
            assert_eq!(
                rig.run(Github, "2026-12-30T04:05:00Z").await.unwrap(),
                RunOutcome::Incomplete
            );
            let message = rig.status(Github, "last_error").await.unwrap();
            assert!(message.starts_with(open), "{message}");
            if is_restarted {
                restart(&mut rig, &db).await;
            }
            mode.store(1, Ordering::SeqCst);
            assert_eq!(
                rig.run(Github, "2026-12-31T05:05:00Z").await.unwrap(),
                RunOutcome::Failed
            );
            let message = rig.status(Github, "last_error").await.unwrap();
            assert!(message.contains("HTTP 500"), "{message}");
            assert!(message.ends_with(open), "{message}");
            // The next process knows the day from this status, and a refused run keeps it.
            restart(&mut rig, &db).await;
            mode.store(2, Ordering::SeqCst);
            assert_eq!(
                rig.run(Github, "2026-12-31T06:05:00Z").await.unwrap(),
                RunOutcome::Failed
            );
            let message = rig.status(Github, "last_error").await.unwrap();
            assert!(message.contains("HTTP 401"), "{message}");
            assert!(message.ends_with(open), "{message}");
            mode.store(3, Ordering::SeqCst);
            assert_eq!(
                rig.run(Github, "2027-01-01T05:05:00Z").await.unwrap(),
                RunOutcome::Succeeded
            );
            assert_eq!(rig.status(Github, "last_error").await, None);
        })
        .await;
    }
}

/// How often a test looks for an event, every 50 ms: 30 s. The first load of the history alone can
/// take several seconds on a busy computer.
const EVENT_POLLS: u32 = 600;

/// A clock that the test moves, in seconds since 1970.
struct MovedClock(AtomicUsize);

impl penatia_insights_collector::clock::Clock for MovedClock {
    fn now_utc(&self) -> time::OffsetDateTime {
        time::OffsetDateTime::from_unix_timestamp(self.0.load(Ordering::SeqCst) as i64).unwrap()
    }
}

/// After a successful run the local offset becomes a text that is no offset, in characters that
/// take several bytes or with a NUL, which PostgreSQL cannot store as it is. The status says so at the
/// next slot, nothing is requested, and the source runs once the file is right again (Astra R9, 1).
#[tokio::test]
async fn an_offset_in_other_characters_is_refused_and_the_loop_goes_on() {
    for (name, offset, shown) in [
        ("badoffset", "东八", "'东八'"),
        ("nuloffset", r"+08\u0000", r"'+08\u{0}'"),
    ] {
        with_test_db(name, true, move |db, _ctl| async move {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("insights.toml");
            let good = "[fx]\nenabled = true\n";
            std::fs::write(&path, good).unwrap();
            let mut rig = Rig::new(&db, good).await;
            let asked = Switch::default();
            let counted = asked.clone();
            rig.serve(
                Fx,
                Router::new().route(
                    "/v1/{range}",
                    get(
                        move |axum::extract::Path(range): axum::extract::Path<String>| {
                            counted.fetch_add(1, Ordering::SeqCst);
                            async move { fx_body(&range) }
                        },
                    ),
                ),
            )
            .await;
            let (first, second) = ("2026-12-27T22:30:00Z", "2026-12-28T22:30:00Z");
            let seconds = |at: &str| parse_rfc3339(at).unwrap().unix_timestamp() as usize;
            let clock = MovedClock(AtomicUsize::new(seconds(first)));
            let opts = RunnerOptions {
                poll_interval: Duration::from_millis(50),
                ..test_runner_opts()
            };
            let (stop, cancel) = (rig.stop.clone(), rig.cancel.clone());
            let source = &rig;
            let owner = &source.owner;
            let seen = async |column: &str| {
                text(
                    owner,
                    &format!("SELECT {column}::text FROM activity.source WHERE id = 'fx'"),
                )
                .await
            };
            // Waits until the column differs from `old`; returns what it holds at the end.
            let changed = async |column: &str, old: Option<String>| {
                for _ in 0..EVENT_POLLS {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    let now = seen(column).await;
                    if now != old {
                        return now;
                    }
                }
                panic!(
                    "{column} stayed {old:?}; last_error {:?}, {} requests",
                    seen("last_error").await,
                    asked.load(Ordering::SeqCst)
                );
            };
            let watch = async {
                let success = changed("last_success_at", None).await;
                let requests = asked.load(Ordering::SeqCst);
                std::fs::write(&path, format!("local_utc_offset = \"{offset}\"\n{good}")).unwrap();
                clock.0.store(seconds(second), Ordering::SeqCst);
                let refused = changed("last_error", None).await;
                let state = (
                    seen("last_error_kind").await,
                    seen("last_success_at").await,
                    asked.load(Ordering::SeqCst),
                );
                std::fs::write(&path, good).unwrap();
                let repaired = changed("last_success_at", success.clone()).await;
                let error = seen("last_error").await;
                stop.send(true).unwrap();
                (success, requests, refused, state, repaired, error)
            };
            let (col, http, ep) = (&mut rig_store(&db).await, &source.http, &source.ep);
            let (ran, (success, requests, refused, state, repaired, error)) =
                tokio::join!(run_loop(col, http, &path, ep, &clock, opts, cancel), watch);
            ran.unwrap();
            assert!(success.is_some() && requests > 0);
            let refused = refused.expect("the refusal is in the status");
            assert!(
                refused.starts_with("insights.toml is not valid: ")
                    && refused.contains("local_utc_offset")
                    && refused.contains(shown)
                    && refused.contains("±HH:MM"),
                "{refused}"
            );
            assert_eq!(
                state,
                (Some("upstream".to_owned()), success.clone(), requests)
            );
            assert_ne!(repaired, success, "not run again after the correction");
            assert_eq!(
                rig.time(Fx, "last_success_at").await.as_deref(),
                Some(second)
            );
            assert_eq!(error, None);
        })
        .await;
    }
}

async fn rig_store(db: &TestDb) -> CollectorStore {
    CollectorStore::connect(&db.collector_url(), fast_startup())
        .await
        .unwrap()
}
