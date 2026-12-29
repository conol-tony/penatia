//! Gaps, retries, races and shutdown: what the source status and the stored rows say when a run
//! ends in the middle.

use super::*;
use penatia_insights_collector::types::SourceId::{
    Aws, CoinGecko, Fixed, Fx, Github, OpenAi, OpenRouter,
};

pub(crate) type Params = Query<HashMap<String, String>>;

/// One synced installation with an offline client and no provider address.
pub(crate) struct Rig {
    pub(crate) cfg: InsightsConfig,
    pub(crate) http: reqwest::Client,
    pub(crate) stop: watch::Sender<bool>,
    pub(crate) cancel: watch::Receiver<bool>,
    pub(crate) cfg_store: ConfigStore,
    pub(crate) col: CollectorStore,
    pub(crate) owner: Client,
    pub(crate) ep: ProviderEndpoints,
}

impl Rig {
    pub(crate) async fn new(db: &TestDb, toml: &str) -> Self {
        let mut cfg_store = ConfigStore::connect(&db.config_url(), fast_startup())
            .await
            .unwrap();
        let cfg = sync(&mut cfg_store, toml, "2025-01-01T00:00:00Z").await;
        let (stop, cancel) = watch::channel(false);
        Self {
            cfg,
            http: build_offline_client(Duration::from_secs(5)).unwrap(),
            stop,
            cancel,
            cfg_store,
            col: CollectorStore::connect(&db.collector_url(), fast_startup())
                .await
                .unwrap(),
            owner: db.connect_owner().await,
            ep: ProviderEndpoints::offline_unconfigured(),
        }
    }

    pub(crate) async fn serve(&mut self, source: SourceId, router: Router) {
        let base = spawn_stub(router).await;
        self.ep.set_loopback_override(source, &base).unwrap();
    }

    pub(crate) async fn run(
        &mut self,
        source: SourceId,
        at: &str,
    ) -> Result<RunOutcome, StoreError> {
        run_once(
            &mut self.col,
            &self.http,
            &self.cfg,
            &self.ep,
            &FixedClock(parse_rfc3339(at).unwrap()),
            test_runner_opts(),
            source,
            &self.cancel,
        )
        .await
    }

    pub(crate) async fn backfill(
        &mut self,
        source: SourceId,
        at: &str,
        from: &str,
        to: &str,
    ) -> Result<(), StoreError> {
        run_backfill(
            &mut self.col,
            &self.http,
            &self.cfg,
            &self.ep,
            &FixedClock(parse_rfc3339(at).unwrap()),
            test_runner_opts(),
            source,
            parse_date(from).unwrap(),
            parse_date(to).unwrap(),
            &self.cancel,
        )
        .await
    }

    pub(crate) async fn status(&self, source: SourceId, column: &str) -> Option<String> {
        text(
            &self.owner,
            &format!("SELECT {column}::text FROM activity.source WHERE id = '{source}'"),
        )
        .await
    }

    /// A timestamp column of `activity.source` in RFC 3339.
    pub(crate) async fn time(&self, source: SourceId, column: &str) -> Option<String> {
        text(
            &self.owner,
            &format!(
                "SELECT to_char({column} AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') FROM activity.source WHERE id = '{source}'"
            ),
        )
        .await
    }

    /// `complete`, the reason of a partial day, or `None` without a coverage row.
    pub(crate) async fn coverage(&self, source: SourceId, day: &str) -> Option<String> {
        text(
            &self.owner,
            &format!("SELECT COALESCE(reason, state) FROM activity.coverage WHERE source = '{source}' AND day = '{day}'"),
        )
        .await
    }

    pub(crate) async fn count(&self, rest: &str) -> i64 {
        self.owner
            .query_one(&format!("SELECT count(*) FROM {rest}"), &[])
            .await
            .unwrap()
            .get(0)
    }
}

pub(crate) async fn sync(store: &mut ConfigStore, toml: &str, at: &str) -> InsightsConfig {
    let cfg = InsightsConfig::parse_and_validate(toml).unwrap().0;
    store
        .sync_config(&cfg, parse_rfc3339(at).unwrap())
        .await
        .unwrap();
    cfg
}

pub(crate) const GITHUB_SECRET: &str = "opaque_github_value_5521";

pub(crate) fn github_toml(dir: &TempDir, repos: &str) -> String {
    let token = write_secret(dir, "gh", GITHUB_SECRET);
    format!(
        "[github]\nenabled = true\nactor = \"fixture\"\n[[github.owner]]\nlogin = \"fixture\"\ntoken_file = \"{token}\"\nrepos = [{repos}]\n"
    )
}

pub(crate) fn openai_toml(dir: &TempDir) -> String {
    let token = write_secret(dir, "oai", "opaque_openai_value_5522");
    format!("[openai]\nenabled = true\ntoken_file = \"{token}\"\n")
}

pub(crate) fn openrouter_toml(dir: &TempDir) -> String {
    let token = write_secret(dir, "or", "opaque_openrouter_value_5523");
    format!("[openrouter]\nenabled = true\ntoken_file = \"{token}\"\n")
}

pub(crate) fn coins_toml(offset: &str, coins: &[&str]) -> String {
    let mut out = format!(
        "local_utc_offset = \"{offset}\"\n[coingecko]\nenabled = true\n[[account]]\nid = \"c\"\nname = \"Crypto\"\nsort = 1\n"
    );
    for (sort, coin) in coins.iter().enumerate() {
        out += &format!(
            "[[holding]]\nid = \"{coin}\"\naccount_id = \"c\"\nname = \"{coin}\"\nclass = \"crypto\"\nccy = \"USD\"\nliquid = true\nkind = \"market\"\nsymbol = \"{coin}\"\nprice_source = \"coingecko\"\nsort = {sort}\nopened_on = \"2026-12-01\"\n[[position]]\nholding_id = \"{coin}\"\nas_of = \"2026-12-01\"\nquantity = \"2\"\n"
        );
    }
    out
}

/// The answer of a provider that is told what to do by the test.
pub(crate) type Switch = Arc<AtomicUsize>;

pub(crate) fn status(code: StatusCode) -> axum::response::Response {
    (code, "refused").into_response()
}

/// First day of every request, in order.
pub(crate) type Seen = Arc<Mutex<Vec<String>>>;

pub(crate) fn openai_costs(q: &HashMap<String, String>, omit: &'static str) -> String {
    openai_page(q, |day| {
        (format_date(day) != omit).then(
            || serde_json::json!([{"amount":{"value":1.5,"currency":"usd"},"line_item":"gpt-5, input"}]),
        )
    })
}

pub(crate) fn openai_first_day(q: &HashMap<String, String>) -> String {
    format_date(
        time::OffsetDateTime::from_unix_timestamp(q["start_time"].parse().unwrap())
            .unwrap()
            .date(),
    )
}

pub(crate) fn openai_router(costs: axum::routing::MethodRouter) -> Router {
    Router::new()
        .route("/v1/organization/costs", costs)
        .route(
            "/v1/organization/usage/completions",
            get(openai_empty_usage),
        )
        .route("/v1/organization/usage/embeddings", get(openai_empty_usage))
}

/// A Frankfurter answer with one rate per requested day.
pub(crate) fn fx_body(range: &str) -> String {
    let (from, to) = range.split_once("..").unwrap();
    let rates: serde_json::Map<String, serde_json::Value> =
        date_range_inclusive(parse_date(from).unwrap(), parse_date(to).unwrap())
            .into_iter()
            .map(|d| (format_date(d), serde_json::json!({"SGD": 1.35})))
            .collect();
    serde_json::json!({"base": "USD", "rates": rates}).to_string()
}

pub(crate) fn range_start(range: &str) -> String {
    range.split("..").next().unwrap().to_owned()
}

/// A provider that repeats the mounted token in an identity field or a conclusion.
#[tokio::test]
async fn echoed_credentials_reach_neither_events_nor_status_nor_logs() {
    with_test_db("echo", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let mut rig = Rig::new(&db, &github_toml(&dir, "\"penatia\"")).await;
        let echo_in_pull = Arc::new(AtomicBool::new(true));
        let flag = echo_in_pull.clone();
        rig.serve(
            Github,
            Router::new()
                .route("/repos/fixture/penatia/commits", get(|| async { "[]" }))
                .route(
                    "/repos/fixture/penatia/pulls",
                    get(move || {
                        let echo = flag.load(Ordering::SeqCst);
                        async move {
                            if echo {
                                format!(r#"[{{"number":1,"node_id":"{GITHUB_SECRET}","title":"t","state":"open","created_at":"2026-12-26T01:00:00Z"}}]"#)
                            } else {
                                "[]".to_owned()
                            }
                        }
                    }),
                )
                .route("/repos/fixture/penatia/pulls/1/reviews", get(|| async { "[]" }))
                .route(
                    "/repos/fixture/penatia/actions/runs",
                    get(|| async {
                        format!(r#"{{"total_count":1,"workflow_runs":[{{"id":9,"run_number":1,"name":"ci","conclusion":"{GITHUB_SECRET}","updated_at":"2026-12-26T02:00:00Z"}}]}}"#)
                    }),
                ),
        )
        .await;
        let logs = LogBuffer::default();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(logs.clone())
                .without_time()
                .finish(),
        );
        let at = "2026-12-28T01:05:00Z";

        let refused = rig
            .backfill(Github, at, "2026-12-25", "2026-12-27")
            .await
            .unwrap_err();
        assert!(!refused.to_string().contains(GITHUB_SECRET));
        assert_eq!(rig.run(Github, at).await.unwrap(), RunOutcome::Failed);
        assert_eq!(rig.status(Github, "last_error_kind").await.as_deref(), Some("parse"));
        let message = rig.status(Github, "last_error").await.unwrap();
        assert!(!message.contains(GITHUB_SECRET), "{message}");
        assert_eq!(rig.count("activity.coverage").await, 0);

        // The conclusion alone drops the run with a warning that does not repeat it.
        echo_in_pull.store(false, Ordering::SeqCst);
        rig.backfill(Github, at, "2026-12-25", "2026-12-27").await.unwrap();
        assert_eq!(rig.count("activity.event").await, 0);
        let logged = logs.contents();
        assert!(logged.contains("unsupported conclusion"), "{logged}");
        assert!(!logged.contains(GITHUB_SECRET), "{logged}");
    })
    .await;
}

/// Costs arrive and one usage report has no bucket: neither a zero nor a deletion.
#[tokio::test]
async fn a_missing_usage_report_keeps_the_complete_day() {
    with_test_db("nousage", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let mut rig = Rig::new(&db, &openai_toml(&dir)).await;
        let usage_missing = Arc::new(AtomicBool::new(false));
        let flag = usage_missing.clone();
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
                        let missing = flag.load(Ordering::SeqCst);
                        async move {
                            openai_page(&q, |_| {
                                (!missing).then(|| {
                                    serde_json::json!([{"model":"gpt-5","input_tokens":100,"input_cached_tokens":20,"output_tokens":3}])
                                })
                            })
                        }
                    }),
                ),
        )
        .await;
        assert_eq!(
            rig.run(OpenAi, "2026-12-28T01:02:00Z").await.unwrap(),
            RunOutcome::Succeeded
        );
        // Cached tokens are part of the input tokens: 100 + 3, not 123.
        let day = "activity.observation WHERE source = 'openai' AND day = '2026-12-27'";
        assert_eq!(
            text(&rig.owner, &format!("SELECT value::text FROM {day} AND metric = 'usage'"))
                .await
                .as_deref(),
            Some("103")
        );
        let rows = "SELECT string_agg(o::text, ';' ORDER BY o::text) FROM activity.observation o WHERE day <= '2026-12-27'";
        let before = text(&rig.owner, rows).await;

        usage_missing.store(true, Ordering::SeqCst);
        assert_eq!(
            rig.run(OpenAi, "2026-12-28T02:02:00Z").await.unwrap(),
            RunOutcome::Incomplete
        );
        assert_eq!(text(&rig.owner, rows).await, before);
        assert_eq!(rig.coverage(OpenAi, "2026-12-27").await.as_deref(), Some("complete"));
        assert_eq!(
            rig.time(OpenAi, "last_success_at").await.as_deref(),
            Some("2026-12-28T01:02:00Z")
        );
    })
    .await;
}

/// Cost Explorer bills every request: a failed run sends one and waits for the daily slot.
#[tokio::test]
async fn a_failed_aws_run_sends_one_request_and_waits_for_the_next_day() {
    with_test_db("awsfail", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let credentials = write_secret(
            &dir,
            "aws",
            "access_key_id = AKIAFIXTURE123\nsecret_access_key = OPAQUE_AWS_5524\n",
        );
        let mut rig = Rig::new(
            &db,
            &format!("[aws]\nenabled = true\ncredentials_file = \"{credentials}\"\nregion = \"us-east-1\"\n"),
        )
        .await;
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        rig.serve(
            Aws,
            Router::new().route(
                "/",
                post(move || {
                    h.fetch_add(1, Ordering::SeqCst);
                    async { status(StatusCode::BAD_GATEWAY) }
                }),
            ),
        )
        .await;
        for (run, at, next) in [
            (1, "2026-12-28T01:00:00Z", "2026-12-29T01:00:00Z"),
            (2, "2026-12-29T01:00:00Z", "2026-12-30T01:00:00Z"),
        ] {
            assert_eq!(rig.run(Aws, at).await.unwrap(), RunOutcome::Failed);
            assert_eq!(hits.load(Ordering::SeqCst), run);
            assert_eq!(rig.time(Aws, "next_attempt_at").await.as_deref(), Some(next));
            assert_eq!(rig.time(Aws, "last_failure_at").await.as_deref(), Some(at));
        }
        // A connection that is refused is not repeated either; no server is left to count it.
        rig.ep = ProviderEndpoints::offline_unconfigured();
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        rig.ep.set_loopback_override(Aws, &address).unwrap();
        let at = "2026-12-30T01:00:00Z";
        assert_eq!(rig.run(Aws, at).await.unwrap(), RunOutcome::Failed);
        assert_eq!(rig.status(Aws, "last_error_kind").await.as_deref(), Some("network"));
        assert_eq!(
            rig.time(Aws, "next_attempt_at").await.as_deref(),
            Some("2026-12-31T01:00:00Z")
        );
        assert_eq!(rig.count("activity.coverage").await, 0);
    })
    .await;
}

/// The live window is stored, then an older window fails. The status names exactly what failed,
/// success is not stamped, and the next run continues without asking for finished days again.
#[tokio::test]
async fn a_late_failure_or_shutdown_keeps_finished_days_and_never_reports_success() {
    with_test_db("latefail", true, |db, _ctl| async move {
        let mut rig = Rig::new(&db, "[fx]\nenabled = true\n").await;
        let mode: Switch = Arc::default();
        let seen: Seen = Arc::default();
        let (m, s, stop) = (mode.clone(), seen.clone(), rig.stop.clone());
        rig.serve(
            Fx,
            Router::new().route(
                "/v1/{range}",
                get(
                    move |axum::extract::Path(range): axum::extract::Path<String>| {
                        let nth = {
                            let mut seen = s.lock().unwrap();
                            seen.push(range_start(&range));
                            seen.len()
                        };
                        let mode = m.load(Ordering::SeqCst);
                        if mode == 2 && nth == 3 {
                            let _ = stop.send(true);
                        }
                        async move {
                            match (mode, nth) {
                                (1, 2) => status(StatusCode::UNAUTHORIZED),
                                _ => fx_body(&range).into_response(),
                            }
                        }
                    },
                ),
            ),
        )
        .await;

        // 28 Dec, 06:30 local: the second request is refused.
        mode.store(1, Ordering::SeqCst);
        let at1 = "2026-12-27T22:30:00Z";
        assert_eq!(rig.run(Fx, at1).await.unwrap(), RunOutcome::Failed);
        assert_eq!(seen.lock().unwrap().len(), 2);
        // FX asks from five days before the window, to know the rate a weekend carries over.
        assert_eq!(seen.lock().unwrap()[0], "2026-12-17", "newest days first");
        assert_eq!(rig.time(Fx, "last_success_at").await, None);
        assert_eq!(rig.time(Fx, "last_failure_at").await.as_deref(), Some(at1));
        assert_eq!(
            rig.status(Fx, "last_error_kind").await.as_deref(),
            Some("auth")
        );
        let message = rig.status(Fx, "last_error").await.unwrap();
        assert!(
            message.starts_with("days 2025-12-29 to 2026-01-28:"),
            "{message}"
        );
        assert_eq!(rig.count("activity.coverage").await, 7);
        assert_eq!(
            rig.coverage(Fx, "2026-12-27").await.as_deref(),
            Some("complete")
        );
        // The progress mark stays before the first day that is missing.
        assert_eq!(
            rig.status(Fx, "cursor->>'last_day'").await.as_deref(),
            Some("2025-12-28")
        );

        // Next day: shutdown during the second older window. Finished windows stay finished.
        mode.store(2, Ordering::SeqCst);
        seen.lock().unwrap().clear();
        let at2 = "2026-12-28T22:30:00Z";
        assert_eq!(rig.run(Fx, at2).await.unwrap(), RunOutcome::Cancelled);
        assert_eq!(rig.time(Fx, "last_success_at").await, None);
        assert_eq!(
            rig.coverage(Fx, "2026-01-28").await.as_deref(),
            Some("complete")
        );
        assert_eq!(rig.coverage(Fx, "2026-06-01").await, None);

        // After the restart only the missing days are requested, and the run succeeds.
        mode.store(0, Ordering::SeqCst);
        seen.lock().unwrap().clear();
        rig.stop.send(false).unwrap();
        let at3 = "2026-12-28T22:31:00Z";
        assert_eq!(rig.run(Fx, at3).await.unwrap(), RunOutcome::Succeeded);
        let requested = seen.lock().unwrap().clone();
        assert!(
            requested.iter().all(|from| from.as_str() > "2026-01-23"),
            "{requested:?}"
        );
        assert_eq!(rig.time(Fx, "last_success_at").await.as_deref(), Some(at3));
        assert_eq!(rig.time(Fx, "last_failure_at").await, None);
        assert_eq!(rig.status(Fx, "last_error").await, None);
        // Local date 29 Dec: 364 closed days and today, which is open.
        assert_eq!(
            rig.count("activity.coverage WHERE source = 'fx' AND state = 'complete'")
                .await,
            364
        );
    })
    .await;
}

/// A rate limit in the middle of the first collection: the pass resumes where it stopped.
#[tokio::test]
async fn first_collection_resumes_after_a_rate_limit() {
    with_test_db("resume", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let mut rig = Rig::new(&db, &openai_toml(&dir)).await;
        let limited = Arc::new(AtomicBool::new(true));
        let seen: Seen = Arc::default();
        let (l, s) = (limited.clone(), seen.clone());
        rig.serve(
            OpenAi,
            openai_router(get(move |Query(q): Params| {
                let from = openai_first_day(&q);
                s.lock().unwrap().push(from.clone());
                let refuse = l.load(Ordering::SeqCst) && ("2026-03-01".."2026-12-01").contains(&from.as_str());
                async move {
                    if refuse {
                        (StatusCode::TOO_MANY_REQUESTS, [("Retry-After", "7200")], "slow down").into_response()
                    } else {
                        // 26 Dec is missing from the live window for the whole test.
                        openai_costs(&q, "2026-12-26").into_response()
                    }
                }
            })),
        )
        .await;
        assert_eq!(
            rig.run(OpenAi, "2026-12-28T01:02:00Z").await.unwrap(),
            RunOutcome::Failed
        );
        assert_eq!(rig.status(OpenAi, "last_error_kind").await.as_deref(), Some("rate_limited"));
        // Two hours from 01:02 ends exactly on a slot; the seconds the run took count too.
        assert!(
            rig.time(OpenAi, "next_attempt_at").await.unwrap().as_str() >= "2026-12-28T03:02:00Z"
        );
        assert_eq!(rig.coverage(OpenAi, "2026-12-27").await.as_deref(), Some("complete"));
        assert_eq!(rig.coverage(OpenAi, "2026-12-26").await.as_deref(), Some("incomplete"));
        assert_eq!(rig.coverage(OpenAi, "2026-02-01").await.as_deref(), Some("complete"));
        let stopped_at = seen.lock().unwrap().last().unwrap().clone();

        limited.store(false, Ordering::SeqCst);
        seen.lock().unwrap().clear();
        assert_eq!(
            rig.run(OpenAi, "2026-12-28T04:02:00Z").await.unwrap(),
            RunOutcome::Incomplete
        );
        let requested = seen.lock().unwrap().clone();
        assert_eq!(requested[0], "2026-12-26");
        // One day earlier than the stop, because a gap is requested with its neighbours.
        assert!(
            requested[1..]
                .iter()
                .all(|from| *from >= format_date(sub_days(parse_date(&stopped_at).unwrap(), 1))),
            "{requested:?} after {stopped_at}"
        );
        // The history is whole; the only open day before today is the one the provider left out.
        assert_eq!(
            text(
                &rig.owner,
                "SELECT string_agg(day::text, ',') FROM activity.coverage WHERE source = 'openai' AND state <> 'complete' AND day < '2026-12-28'"
            )
            .await
            .as_deref(),
            Some("2026-12-26")
        );
        assert_eq!(rig.count("activity.coverage").await, 365);
        assert_eq!(
            rig.status(OpenAi, "cursor->>'last_day'").await.as_deref(),
            Some("2026-12-25")
        );
        assert!(rig.status(OpenAi, "last_error").await.unwrap().contains("2026-12-26"));
        assert_eq!(rig.time(OpenAi, "last_success_at").await, None);
    })
    .await;
}

/// `Retry-After` counts from the answer, not from the start of the run.
#[tokio::test]
async fn retry_after_counts_from_the_answer() {
    with_test_db("retryafter", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let mut rig = Rig::new(&db, &openai_toml(&dir)).await;
        rig.serve(
            OpenAi,
            openai_router(get(|| async {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [("Retry-After", "59")],
                    "slow down",
                )
            })),
        )
        .await;
        // The run starts at 01:01:00 and the answer comes after 01:01:01, so the wait ends after
        // the slot of 01:02:00.
        assert_eq!(
            rig.run(OpenAi, "2026-12-28T01:01:00Z").await.unwrap(),
            RunOutcome::Failed
        );
        assert_eq!(
            rig.time(OpenAi, "next_attempt_at").await.as_deref(),
            Some("2026-12-28T02:02:00Z")
        );
    })
    .await;
}

/// Twenty days without a run: the day that was still pending is fetched again.
#[tokio::test]
async fn a_pending_day_is_fetched_after_a_long_downtime() {
    with_test_db("downtime", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let mut rig = Rig::new(&db, &openrouter_toml(&dir)).await;
        rig.serve(
            OpenRouter,
            Router::new().route(
                "/api/v1/activity",
                get(|| async { r#"{"data":[{"date":"2026-12-08","model":"m","usage":22}]}"# }),
            ),
        )
        .await;
        // On 8 December this day was still pending and had no charge.
        assert_eq!(rig.run(OpenRouter, "2026-12-28T01:00:00Z").await.unwrap(), RunOutcome::Succeeded);
        rig.owner
            .batch_execute(
                "DELETE FROM activity.observation;
                 DELETE FROM activity.coverage WHERE day > '2026-12-08';
                 UPDATE activity.coverage SET state = 'partial', reason = 'pending' WHERE day = '2026-12-08';
                 UPDATE activity.source SET last_success_at = '2026-12-08T01:00:00Z', covered_through = '2026-12-08',
                        cursor = '{\"last_day\":\"2026-12-08\"}' WHERE id = 'openrouter';",
            )
            .await
            .unwrap();
        assert_eq!(rig.run(OpenRouter, "2026-12-28T01:00:00Z").await.unwrap(), RunOutcome::Succeeded);
        assert_eq!(rig.coverage(OpenRouter, "2026-12-08").await.as_deref(), Some("complete"));
        assert_eq!(rig.coverage(OpenRouter, "2026-12-15").await.as_deref(), Some("complete"));
        assert_eq!(
            text(&rig.owner, "SELECT value::text FROM activity.observation WHERE day = '2026-12-08' AND metric = 'cost'")
                .await
                .as_deref(),
            Some("22.00")
        );
    })
    .await;
}

/// A published day without SGD is a broken answer; a withdrawn rate takes its freshness with it.
#[tokio::test]
async fn an_fx_answer_without_the_currency_keeps_the_rate() {
    with_test_db("fxccy", true, |db, _ctl| async move {
        let mut rig = Rig::new(&db, "[fx]\nenabled = true\n").await;
        let mode: Switch = Arc::default();
        let m = mode.clone();
        rig.serve(
            Fx,
            Router::new().route(
                "/v1/{range}",
                get(move || {
                    let mode = m.load(Ordering::SeqCst);
                    async move {
                        match mode {
                            0 => r#"{"base":"USD","rates":{"2026-12-23":{"SGD":1.30},"2026-12-24":{"SGD":1.35}}}"#,
                            1 => r#"{"base":"USD","rates":{"2026-12-24":{"EUR":0.9}}}"#,
                            _ => r#"{"base":"USD","rates":{"2026-12-23":{"SGD":1.30}}}"#,
                        }
                    }
                }),
            ),
        )
        .await;
        assert_eq!(rig.run(Fx, "2026-12-27T22:30:00Z").await.unwrap(), RunOutcome::Succeeded);
        let before = stored_state(&rig.owner, "fx").await;

        mode.store(1, Ordering::SeqCst);
        assert_eq!(rig.run(Fx, "2026-12-28T22:30:00Z").await.unwrap(), RunOutcome::Failed);
        assert_eq!(rig.status(Fx, "last_error_kind").await.as_deref(), Some("parse"));
        assert_eq!(stored_state(&rig.owner, "fx").await, before);

        mode.store(2, Ordering::SeqCst);
        assert_eq!(rig.time(Fx, "data_as_of").await.as_deref(), Some("2026-12-24T15:59:59Z"));
        assert_eq!(rig.run(Fx, "2026-12-28T22:35:00Z").await.unwrap(), RunOutcome::Succeeded);
        assert_eq!(rig.time(Fx, "data_as_of").await.as_deref(), Some("2026-12-23T15:59:59Z"));
    })
    .await;
}

/// CoinGecko: a failed roll-over is retried, and a repair may reach back to the first stored day.
#[tokio::test]
async fn a_failed_coin_rollover_is_retried_and_a_range_can_be_repaired() {
    with_test_db("rollover", true, |db, _ctl| async move {
        let mut rig = Rig::new(&db, &coins_toml("+08:00", &["ethereum"])).await;
        let empty = Arc::new(AtomicBool::new(false));
        let ranges: Seen = Arc::default();
        let (e, r) = (empty.clone(), ranges.clone());
        rig.serve(
            CoinGecko,
            Router::new()
                .route(
                    "/api/v3/simple/price",
                    get(|| async { r#"{"ethereum":{"usd":1500}}"# }),
                )
                .route(
                    "/api/v3/coins/ethereum/market_chart/range",
                    get(move |Query(q): Params| {
                        r.lock().unwrap().push(q["from"].clone());
                        let empty = e.load(Ordering::SeqCst);
                        async move {
                            if empty {
                                return r#"{"prices":[]}"#.to_owned();
                            }
                            let (from, to): (i64, i64) = (q["from"].parse().unwrap(), q["to"].parse().unwrap());
                            let limit = parse_rfc3339("2026-12-27T23:00:00Z").unwrap().unix_timestamp();
                            let points: Vec<[f64; 2]> = (from..to.min(limit))
                                .step_by(3600)
                                .map(|t| [t as f64 * 1000.0, 1600.0])
                                .collect();
                            serde_json::json!({"prices": points}).to_string()
                        }
                    }),
                ),
        )
        .await;
        // 26 Dec 07:00 local: first collection. 27 Dec: the history of 26 Dec is empty.
        assert_eq!(rig.run(CoinGecko, "2026-12-25T23:00:00Z").await.unwrap(), RunOutcome::Succeeded);
        empty.store(true, Ordering::SeqCst);
        assert_eq!(rig.run(CoinGecko, "2026-12-26T23:00:00Z").await.unwrap(), RunOutcome::Incomplete);
        assert_ne!(rig.coverage(CoinGecko, "2026-12-26").await.as_deref(), Some("complete"));
        assert_eq!(rig.coverage(CoinGecko, "2026-12-27").await.as_deref(), Some("open"));

        // 28 Dec: both days close.
        empty.store(false, Ordering::SeqCst);
        assert_eq!(rig.run(CoinGecko, "2026-12-27T23:00:00Z").await.unwrap(), RunOutcome::Succeeded);
        for day in ["2026-12-26", "2026-12-27"] {
            assert_eq!(rig.coverage(CoinGecko, day).await.as_deref(), Some("complete"), "{day}");
        }

        // A repair of 20 to 28 Dec starts at the first collected day, not at today.
        ranges.lock().unwrap().clear();
        rig.owner
            .execute("DELETE FROM wealth.valuation WHERE day < '2026-12-28'", &[])
            .await
            .unwrap();
        rig.backfill(CoinGecko, "2026-12-27T23:30:00Z", "2026-12-20", "2026-12-28")
            .await
            .unwrap();
        assert!(!ranges.lock().unwrap().is_empty());
        assert_eq!(
            text(&rig.owner, "SELECT string_agg(day::text, ',' ORDER BY day) FROM wealth.valuation WHERE day BETWEEN '2026-12-26' AND '2026-12-27'")
                .await
                .as_deref(),
            Some("2026-12-26,2026-12-27")
        );
        assert_eq!(rig.coverage(CoinGecko, "2026-12-25").await, None);
    })
    .await;
}

/// A holding or the local day boundary changes while the request is under way: nothing is stored.
#[tokio::test]
async fn a_market_plan_that_changed_during_the_request_is_refused() {
    with_test_db("mktplan", true, |db, _ctl| async move {
        let mut rig = Rig::new(&db, &coins_toml("+08:00", &["ethereum"])).await;
        let (asked, resume) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let (a, r) = (asked.clone(), resume.clone());
        rig.serve(
            CoinGecko,
            Router::new().route(
                "/api/v3/simple/price",
                get(move || {
                    let (a, r) = (a.clone(), r.clone());
                    async move {
                        a.notify_one();
                        r.notified().await;
                        r#"{"ethereum":{"usd":1500},"bitcoin":{"usd":90000}}"#
                    }
                }),
            ),
        )
        .await;
        let mut other = ConfigStore::connect(&db.config_url(), fast_startup())
            .await
            .unwrap();
        let start = "2026-12-28T05:00:00Z";
        for (offset, coins) in [
            ("+08:00", &["ethereum", "bitcoin"][..]),
            ("-05:00", &["ethereum", "bitcoin"][..]),
        ] {
            let change = async {
                asked.notified().await;
                sync(
                    &mut other,
                    &coins_toml(offset, coins),
                    "2026-12-28T05:00:01Z",
                )
                .await;
                resume.notify_one();
            };
            let (ran, ()) = tokio::join!(rig.run(CoinGecko, start), change);
            assert!(matches!(ran, Err(StoreError::StaleConfig(_))), "{ran:?}");
            for table in ["activity.coverage", "wealth.valuation"] {
                assert_eq!(rig.count(table).await, 0, "{table}");
            }
            assert_eq!(rig.time(CoinGecko, "last_success_at").await, None);
            assert_eq!(rig.status(CoinGecko, "cursor").await, None);
            assert_eq!(
                rig.time(CoinGecko, "last_failure_at").await.as_deref(),
                Some(start)
            );
            // The second round starts from the plan that was just synced.
            rig.cfg = InsightsConfig::parse_and_validate(&coins_toml(offset, coins))
                .unwrap()
                .0;
        }
        // A backfill vouches for the same plan.
        let change = async {
            asked.notified().await;
            sync(
                &mut other,
                &coins_toml("+08:00", &["ethereum", "bitcoin"]),
                "2026-12-28T05:00:02Z",
            )
            .await;
            resume.notify_one();
        };
        let (ran, ()) = tokio::join!(
            rig.backfill(CoinGecko, start, "2026-12-28", "2026-12-28"),
            change
        );
        assert!(matches!(ran, Err(StoreError::StaleConfig(_))), "{ran:?}");
        assert_eq!(rig.count("activity.coverage").await, 0);

        // Without a change the same request is stored.
        rig.cfg = sync(
            &mut rig.cfg_store,
            &coins_toml("+08:00", &["ethereum"]),
            "2026-12-28T05:00:03Z",
        )
        .await;
        resume.notify_one();
        assert_eq!(
            rig.run(CoinGecko, start).await.unwrap(),
            RunOutcome::Succeeded
        );
    })
    .await;
}

/// Days collected before a repository was added: a failure or an incomplete answer is reported,
/// keeps the complete day, stays due, and does not block the later days.
#[tokio::test]
async fn catch_up_for_a_new_repository_reports_and_keeps_every_open_day() {
    with_test_db("newrepogap", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let mut rig = Rig::new(&db, &github_toml(&dir, "\"penatia\"")).await;
        rig.owner
            .batch_execute(
                "INSERT INTO activity.coverage (source, day, state, reason, fetched_at)
                 SELECT 'github', g::date, 'complete', NULL, '2026-12-27T01:05:00Z'
                 FROM generate_series('2025-12-29'::date, '2026-12-27'::date, interval '1 day') AS g;
                 -- Only 1 to 10 December are older than the new repository.
                 UPDATE activity.coverage SET fetched_at = '2026-12-29T00:00:00Z' WHERE day NOT BETWEEN '2026-12-01' AND '2026-12-10';
                 UPDATE activity.source SET last_success_at = '2026-12-27T01:05:00Z', covered_through = '2026-12-27',
                        cursor = '{\"last_day\":\"2026-12-27\"}' WHERE id = 'github';",
            )
            .await
            .unwrap();
        let mode: Switch = Arc::default();
        let (m, c) = (mode.clone(), mode.clone());
        rig.serve(
            Github,
            Router::new()
                .route(
                    "/repos/fixture/{repo}/commits",
                    get(move |axum::extract::Path(repo): axum::extract::Path<String>, Query(q): Params| {
                        let at = "2026-12-02T10:00:00Z";
                        let asked = q["since"].as_str() <= at && at <= q["until"].as_str();
                        async move {
                            if repo == "newrepo" && asked {
                                format!(r#"[{{"sha":"c1","commit":{{"committer":{{"date":"{at}"}}}}}}]"#)
                            } else {
                                "[]".to_owned()
                            }
                        }
                    }),
                )
                .route(
                    "/repos/fixture/newrepo/commits/c1",
                    get(move || {
                        let mode = c.load(Ordering::SeqCst);
                        async move {
                            // The changed lines of the commit of 2 December are missing until mode 0.
                            if mode != 0 {
                                r#"{"sha":"c1","stats":{}}"#
                            } else {
                                r#"{"sha":"c1","stats":{"additions":5,"deletions":1}}"#
                            }
                        }
                    }),
                )
                .route("/repos/fixture/{repo}/pulls", get(|| async { "[]" }))
                .route(
                    "/repos/fixture/{repo}/actions/runs",
                    get(move |axum::extract::Path(repo): axum::extract::Path<String>, Query(q): Params| {
                        let created = q["created"].clone();
                        // Requests for older days end before the live window.
                        let old = repo == "newrepo" && created.split("..").nth(1).unwrap() < "2026-12-20";
                        let mode = m.load(Ordering::SeqCst);
                        async move {
                            match mode {
                                1 if old => status(StatusCode::UNAUTHORIZED),
                                _ => r#"{"total_count":0,"workflow_runs":[]}"#.into_response(),
                            }
                        }
                    }),
                ),
        )
        .await;
        rig.cfg = sync(
            &mut rig.cfg_store,
            &github_toml(&dir, "\"penatia\", \"newrepo\""),
            "2026-12-28T00:30:00Z",
        )
        .await;
        let rows = "SELECT string_agg(c::text, ';' ORDER BY day) FROM activity.coverage c WHERE day BETWEEN '2026-12-01' AND '2026-12-10'";
        let before = text(&rig.owner, rows).await;
        let success = Some("2026-12-27T01:05:00Z".to_owned());

        mode.store(1, Ordering::SeqCst);
        assert_eq!(rig.run(Github, "2026-12-28T01:05:00Z").await.unwrap(), RunOutcome::Failed);
        assert_eq!(rig.status(Github, "last_error_kind").await.as_deref(), Some("auth"));
        assert_eq!(rig.time(Github, "last_success_at").await, success);
        assert_eq!(text(&rig.owner, rows).await, before);
        assert_eq!(rig.col.stale_github_days_for_new_repos().await.unwrap().len(), 10);

        // One day stays incomplete: every other day is done, that day stays due.
        mode.store(2, Ordering::SeqCst);
        for at in ["2026-12-28T02:05:00Z", "2026-12-28T03:05:00Z"] {
            assert_eq!(rig.run(Github, at).await.unwrap(), RunOutcome::Incomplete);
            assert_eq!(rig.time(Github, "last_incomplete_at").await.as_deref(), Some(at));
            assert_eq!(rig.time(Github, "last_success_at").await, success);
        }
        let open: Vec<String> = rig
            .col
            .stale_github_days_for_new_repos()
            .await
            .unwrap()
            .into_iter()
            .map(format_date)
            .collect();
        assert_eq!(open, ["2026-12-02"]);
        assert!(rig.status(Github, "last_error").await.unwrap().contains(&open[0]));
        assert_eq!(rig.coverage(Github, "2026-12-02").await.as_deref(), Some("complete"));

        // The next day the open days are requested again and the source is whole.
        mode.store(0, Ordering::SeqCst);
        let done = "2026-12-29T01:05:00Z";
        assert_eq!(rig.run(Github, done).await.unwrap(), RunOutcome::Succeeded);
        assert!(rig.col.stale_github_days_for_new_repos().await.unwrap().is_empty());
        assert_eq!(rig.time(Github, "last_success_at").await.as_deref(), Some(done));
        assert_eq!(
            text(&rig.owner, "SELECT string_agg(metric || ' ' || value, ',' ORDER BY metric) FROM activity.observation WHERE entity = 'fixture/newrepo' AND day = '2026-12-02'")
                .await
                .as_deref(),
            Some("additions 5,commits 1,deletions 1")
        );
    })
    .await;
}

/// A backfill holds the source lock for one chunk at a time and lets a due scheduled run in.
#[tokio::test]
async fn a_backfill_lets_the_scheduled_run_go_first() {
    with_test_db("yield", true, |db, _ctl| async move {
        let mut rig = Rig::new(&db, "[fx]\nenabled = true\n").await;
        let seen: Seen = Arc::default();
        let s = seen.clone();
        rig.serve(
            Fx,
            Router::new().route(
                "/v1/{range}",
                get(
                    move |axum::extract::Path(range): axum::extract::Path<String>| {
                        s.lock().unwrap().push(range_start(&range));
                        async move { fx_body(&range) }
                    },
                ),
            ),
        )
        .await;
        let at = "2026-12-28T22:30:00Z";
        // Everything is collected, so the scheduled run sends one request. It is due now.
        assert_eq!(
            rig.run(Fx, "2026-12-27T22:30:00Z").await.unwrap(),
            RunOutcome::Succeeded
        );
        assert_eq!(rig.time(Fx, "next_attempt_at").await.as_deref(), Some(at));
        seen.lock().unwrap().clear();

        let mut scheduled = CollectorStore::connect(&db.collector_url(), fast_startup())
            .await
            .unwrap();
        let clock = FixedClock(parse_rfc3339(at).unwrap());
        let opts = RunnerOptions {
            backfill_yield: Duration::from_secs(20),
            ..test_runner_opts()
        };
        let backfill = run_backfill(
            &mut rig.col,
            &rig.http,
            &rig.cfg,
            &rig.ep,
            &clock,
            opts,
            Fx,
            parse_date("2026-06-01").unwrap(),
            parse_date("2026-08-20").unwrap(),
            &rig.cancel,
        );
        let collector = async {
            while seen.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            loop {
                let outcome = run_once(
                    &mut scheduled,
                    &rig.http,
                    &rig.cfg,
                    &rig.ep,
                    &clock,
                    test_runner_opts(),
                    Fx,
                    &rig.cancel,
                )
                .await
                .unwrap();
                if outcome != RunOutcome::SkippedLocked {
                    return outcome;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let (backfilled, outcome) = tokio::join!(backfill, collector);
        backfilled.unwrap();
        assert_eq!(outcome, RunOutcome::Succeeded);
        assert_eq!(
            *seen.lock().unwrap(),
            ["2026-06-01", "2026-12-18", "2026-07-02", "2026-08-02"]
        );
        assert_eq!(rig.time(Fx, "last_success_at").await.as_deref(), Some(at));
        assert_eq!(rig.status(Fx, "backfill_cursor").await, None);
    })
    .await;
}

/// Shutdown while fixed bills wait for a lock that another session holds.
#[tokio::test]
async fn shutdown_interrupts_fixed_posting_that_waits_for_a_lock() {
    with_test_db("fixedstop", true, |db, _ctl| async move {
        let bill = "[fixed]\nenabled = true\n[[bill]]\nid = \"b\"\nname = \"B\"\nstarts_on = \"2026-01-01\"\namount = \"1.00\"\nccy = \"USD\"\ninterval = \"monthly\"\nday_of_month = 1\n";
        let mut rig = Rig::new(&db, bill).await;
        let blocker = db.connect_owner().await;
        blocker
            .execute("SELECT pg_advisory_lock($1)", &[&BILL_ADVISORY_LOCK_KEY])
            .await
            .unwrap();
        let stop = rig.stop.clone();
        let started = std::time::Instant::now();
        let watcher = db.connect_owner().await;
        let shutdown = async {
            // Only when the posting really waits.
            let waiting = "SELECT count(*)::text FROM pg_locks WHERE locktype = 'advisory' AND NOT granted AND database = (SELECT oid FROM pg_database WHERE datname = current_database())";
            while text(&watcher, waiting).await.as_deref() == Some("0") {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            stop.send(true).unwrap();
        };
        let (outcome, ()) = tokio::join!(rig.run(Fixed, "2026-12-28T00:00:00Z"), shutdown);
        assert_eq!(outcome.unwrap(), RunOutcome::Cancelled);
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "must not wait for the statement timeout of 30 s"
        );
        assert_eq!(rig.count("activity.observation").await, 0);
        assert_eq!(rig.time(Fixed, "last_success_at").await, None);

        // The process ends after a shutdown, and its connection takes the source lock with it.
        rig.stop.send(false).unwrap();
        rig.col = CollectorStore::connect(&db.collector_url(), fast_startup())
            .await
            .unwrap();
        // Another session holds the source lock: the run is skipped, it does not wait.
        blocker
            .execute("SELECT pg_advisory_unlock_all()", &[])
            .await
            .unwrap();
        blocker
            .execute("SELECT pg_advisory_lock($1)", &[&Fixed.advisory_lock_key()])
            .await
            .unwrap();
        assert_eq!(
            rig.run(Fixed, "2026-12-28T00:00:00Z").await.unwrap(),
            RunOutcome::SkippedLocked
        );
    })
    .await;
}
