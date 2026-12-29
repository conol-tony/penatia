//! PostgreSQL storage for Insights (Contract B & §6.1 step 3).
//!
//! - [`InsightsDb`] owns a dedicated pool logging in as `insights_web` (max 4
//!   connections) and implements [`penatia_insights::ports::InsightsStore`].
//! - Three small methods on [`crate::Store`] run on the existing `penatia_app`
//!   pool for owner startup checks, live condition (e), and `FOR SHARE` write
//!   commit serialization (`OwnerLivePort`).

mod duplicates;
mod evidence;
mod ledger;
mod reads;
mod writes;

#[doc(hidden)]
pub use tokio_postgres;

use deadpool_postgres::Pool;
use penatia_insights::dates::{Day, Month, format_utc_rfc3339};
use penatia_insights::ports::{
    BoxFuture, CommitGate, ImportCommitParams, ImportPreviewParams, InsightsError, InsightsStore,
    OwnerHoldGuard, OwnerLivePort,
};
use penatia_insights::types::{
    ActivityDayResponse, ActivityRepoResponse, ActivityResponse, CreateTransactionRequest,
    ImportCommitResponse, ImportPreview, PatchTransactionRequest, PersonalResponse,
    PostManualBalanceRequest, PostManualPriceRequest, PutSubscriptionRequest,
    PutSubscriptionResponse, ResolveDuplicateRequest, ResolveDuplicateResponse,
    RulePreviewResponse, SetCategoryRequest, SetCategoryResponse, SourcesResponse, TodayResponse,
    TransactionMutationResponse, WealthCcy, WealthMutationResponse, WealthResponse, WealthScope,
    WorkResponse,
};
use tokio::sync::oneshot;
use tokio_postgres::NoTls;

use crate::{Store, StoreError, pool, sql_literal};

/// Configuration for connecting [`InsightsDb`].
#[derive(Clone)]
pub struct InsightsDbConfig {
    /// Database owner URL (used once at start to configure the three Insights
    /// login roles; never retained).
    pub owner_url: String,
    /// Required non-empty password for `insights_web`.
    pub web_password: String,
    /// Optional password for `insights_collector` (`None` or empty -> `NOLOGIN`).
    pub collector_password: Option<String>,
    /// Optional password for `insights_config` (`None` or empty -> `NOLOGIN`).
    pub config_password: Option<String>,
}

/// Dedicated Insights database adapter running as `insights_web`.
#[derive(Clone)]
pub struct InsightsDb {
    pool: Pool,
}

impl InsightsDb {
    /// Configure the Insights login roles over a one-off owner connection and
    /// open a pool (max 4) as `insights_web` (Contract §3.2).
    pub async fn connect(config: &InsightsDbConfig) -> Result<Self, StoreError> {
        if config.web_password.is_empty() {
            return Err(StoreError::Config(
                "PENATIA_INSIGHTS_WEB_DB_PASSWORD must be set and non-empty".to_owned(),
            ));
        }
        let (owner, connection) = tokio_postgres::connect(&config.owner_url, NoTls).await?;
        let driver = tokio::spawn(connection);

        let collector_sql = match config.collector_password.as_deref() {
            Some(pw) if !pw.is_empty() => {
                format!(
                    "ALTER ROLE insights_collector LOGIN PASSWORD {};",
                    sql_literal(pw)
                )
            }
            _ => "ALTER ROLE insights_collector NOLOGIN;".to_owned(),
        };
        let config_sql = match config.config_password.as_deref() {
            Some(pw) if !pw.is_empty() => {
                format!(
                    "ALTER ROLE insights_config LOGIN PASSWORD {};",
                    sql_literal(pw)
                )
            }
            _ => "ALTER ROLE insights_config NOLOGIN;".to_owned(),
        };
        let sql = format!(
            "ALTER ROLE insights_web LOGIN PASSWORD {};\n{collector_sql}\n{config_sql}",
            sql_literal(&config.web_password),
        );
        owner.batch_execute(&sql).await?;
        drop(owner);
        let _ = driver.await;

        let web_pool = pool(&config.owner_url, "insights_web", &config.web_password)?;
        // Verify connectivity immediately.
        drop(web_pool.get().await?);
        Ok(Self { pool: web_pool })
    }
}

/// Guard holding a `FOR SHARE` transaction open on the `penatia_app` pool until
/// dropped. Dropping closes the oneshot channel, allowing the background task
/// to roll back the read-only lock transaction cleanly and return the
/// connection to the pool.
pub struct OwnerHold {
    _release: oneshot::Sender<()>,
}

impl OwnerHoldGuard for OwnerHold {}

impl Store {
    /// Active (non-revoked) user principal ids with `name` (Contract §5.4 S3).
    pub async fn insights_owner_rows(&self, name: &str) -> Result<Vec<i64>, StoreError> {
        let rows = self
            .app
            .get()
            .await?
            .query(
                "SELECT id FROM app.principals
                 WHERE kind = 'user' AND name = $1 AND revoked_at IS NULL
                 ORDER BY id",
                &[&name],
            )
            .await?;
        Ok(rows.into_iter().map(|r| r.get(0)).collect())
    }

    /// Condition (e) of Contract §2.1: one query on `penatia_app` confirming
    /// the principal is an unrevoked `user`, matches `token_sha256` when given,
    /// and holds an unexpired `all`/`admin` grant at `at_ms`.
    pub async fn insights_owner_live(
        &self,
        id: i64,
        token_sha256: Option<&[u8; 32]>,
        at_ms: i64,
    ) -> Result<bool, StoreError> {
        let at_rfc3339 = format_utc_rfc3339(at_ms);
        let digest_opt: Option<&[u8]> = token_sha256.map(|d| d.as_slice());
        let row = self
            .app
            .get()
            .await?
            .query_one(
                "SELECT EXISTS (
                     SELECT 1
                     FROM app.principals p
                     JOIN app.grants g ON g.principal_id = p.id
                     WHERE p.id = $1
                       AND p.kind = 'user'
                       AND p.revoked_at IS NULL
                       AND ($2::bytea IS NULL OR p.token_sha256 = $2)
                       AND g.scope = 'all'
                       AND g.privilege = 'admin'
                       AND (g.expires_at IS NULL OR ($3::text)::timestamptz < g.expires_at)
                 )",
                &[&id, &digest_opt, &at_rfc3339],
            )
            .await?;
        Ok(row.get(0))
    }

    /// Lock the owner's principal row and all its `all`/`admin` grant rows
    /// `FOR SHARE` on `penatia_app`, sample `clock` *after* the locks return,
    /// and verify condition (e) strictly against the locked rows (Contract §2.1
    /// step 3, Finding 1). Cancels the underlying PostgreSQL query if the caller
    /// drops the future before locks are acquired (Finding 4).
    /// Returns `Ok(Some((sampled_ms, guard)))` when live, `Ok(None)` when
    /// withdrawn/expired/mismatched.
    pub async fn insights_owner_hold(
        &self,
        id: i64,
        token_sha256: [u8; 32],
        clock: Box<dyn Fn() -> i64 + Send + Sync>,
    ) -> Result<Option<(i64, OwnerHold)>, StoreError> {
        struct CancelGuard {
            tx: Option<oneshot::Sender<()>>,
        }
        impl Drop for CancelGuard {
            fn drop(&mut self) {
                if let Some(tx) = self.tx.take() {
                    let _ = tx.send(());
                }
            }
        }

        let app_pool = self.app.clone();
        let (ready_tx, ready_rx) = oneshot::channel::<Result<Option<i64>, StoreError>>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
        let mut cancel_guard = CancelGuard {
            tx: Some(cancel_tx),
        };

        tokio::spawn(async move {
            let mut client = tokio::select! {
                biased;
                _ = &mut cancel_rx => return,
                res = app_pool.get() => match res {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = ready_tx.send(Err(StoreError::from(e)));
                        return;
                    }
                }
            };
            let cancel_token = client.cancel_token();
            let tx = tokio::select! {
                biased;
                _ = &mut cancel_rx => {
                    let _ = cancel_token.cancel_query(NoTls).await;
                    return;
                }
                res = client.transaction() => match res {
                    Ok(t) => t,
                    Err(e) => {
                        let _ = ready_tx.send(Err(StoreError::from(e)));
                        return;
                    }
                }
            };

            let id_params: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&id];
            let p_row = tokio::select! {
                biased;
                _ = &mut cancel_rx => {
                    let _ = cancel_token.cancel_query(NoTls).await;
                    let _ = tx.rollback().await;
                    return;
                }
                res = tx.query_opt(
                    "SELECT kind, revoked_at IS NULL, token_sha256
                     FROM app.principals
                     WHERE id = $1
                     FOR SHARE",
                    id_params,
                ) => match res {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = tx.rollback().await;
                        let _ = ready_tx.send(Err(StoreError::from(e)));
                        return;
                    }
                }
            };

            // Lock all `all`/`admin` grant rows for this principal and read their exact
            // expiry timestamps (in Unix microseconds) from the locked rows themselves.
            let g_rows = tokio::select! {
                biased;
                _ = &mut cancel_rx => {
                    let _ = cancel_token.cancel_query(NoTls).await;
                    let _ = tx.rollback().await;
                    return;
                }
                res = tx.query(
                    // `infinity` has no epoch value: a grant that never expires reads
                    // as NULL, and one that was never valid as the epoch.
                    "SELECT CASE expires_at
                                WHEN 'infinity'::timestamptz THEN NULL
                                WHEN '-infinity'::timestamptz THEN 0
                                ELSE (extract(epoch FROM expires_at) * 1000000)::bigint
                            END
                     FROM app.grants
                     WHERE principal_id = $1 AND scope = 'all' AND privilege = 'admin'
                     ORDER BY id
                     FOR SHARE",
                    id_params,
                ) => match res {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = tx.rollback().await;
                        let _ = ready_tx.send(Err(StoreError::from(e)));
                        return;
                    }
                }
            };

            // Sample the clock AFTER locks return (§2.1 step 3) and decide liveness
            // solely from the locked rows (never querying unlocked grants, Finding 1).
            let at_ms = clock();
            let at_us = i128::from(at_ms) * 1_000;

            let principal_ok = p_row.is_some_and(|row| {
                let kind: &str = row.get(0);
                let not_revoked: bool = row.get(1);
                let stored: Option<&[u8]> = row.get(2);
                kind == "user" && not_revoked && stored == Some(token_sha256.as_slice())
            });

            let grant_live = g_rows.iter().any(|row| {
                row.get::<_, Option<i64>>(0)
                    .is_none_or(|exp_us| at_us < i128::from(exp_us))
            });

            if !principal_ok || !grant_live {
                let _ = tx.rollback().await;
                let _ = ready_tx.send(Ok(None));
                return;
            }

            if ready_tx.send(Ok(Some(at_ms))).is_err() {
                let _ = tx.rollback().await;
                return;
            }
            // Hold FOR SHARE until the caller drops OwnerHold after the Insights commit.
            let _ = release_rx.await;
            let _ = tx.rollback().await;
        });

        let res = ready_rx.await;
        cancel_guard.tx = None;
        match res {
            Ok(Ok(Some(sampled_ms))) => Ok(Some((
                sampled_ms,
                OwnerHold {
                    _release: release_tx,
                },
            ))),
            Ok(Ok(None)) => Ok(None),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(StoreError::Pool("owner hold task cancelled".to_owned())),
        }
    }
}

impl OwnerLivePort for Store {
    fn owner_live(
        &self,
        owner_id: i64,
        token_sha256: Option<[u8; 32]>,
        at_ms: i64,
    ) -> BoxFuture<'_, Result<bool, InsightsError>> {
        Box::pin(async move {
            self.insights_owner_live(owner_id, token_sha256.as_ref(), at_ms)
                .await
                .map_err(|e| InsightsError::Unavailable(e.to_string()))
        })
    }

    fn owner_hold(
        &self,
        owner_id: i64,
        token_sha256: [u8; 32],
        clock: Box<dyn Fn() -> i64 + Send + Sync>,
    ) -> BoxFuture<'_, Result<Option<(i64, Box<dyn OwnerHoldGuard>)>, InsightsError>> {
        Box::pin(async move {
            let held = self
                .insights_owner_hold(owner_id, token_sha256, clock)
                .await
                .map_err(|e| InsightsError::Unavailable(e.to_string()))?;
            Ok(held.map(|(ms, h)| (ms, Box::new(h) as Box<dyn OwnerHoldGuard>)))
        })
    }
}

impl InsightsStore for InsightsDb {
    fn get_sources(&self, now_ms: i64) -> BoxFuture<'_, Result<SourcesResponse, InsightsError>> {
        Box::pin(reads::get_sources(self, now_ms))
    }

    fn get_today(&self, now_ms: i64) -> BoxFuture<'_, Result<TodayResponse, InsightsError>> {
        Box::pin(reads::get_today(self, now_ms))
    }

    fn get_activity(
        &self,
        now_ms: i64,
        range: &str,
        repo: Option<&str>,
    ) -> BoxFuture<'_, Result<ActivityResponse, InsightsError>> {
        let range = range.to_owned();
        let repo = repo.map(str::to_owned);
        Box::pin(async move { reads::get_activity(self, now_ms, &range, repo.as_deref()).await })
    }

    fn get_activity_day(
        &self,
        now_ms: i64,
        day: Day,
        repo: Option<&str>,
    ) -> BoxFuture<'_, Result<ActivityDayResponse, InsightsError>> {
        let repo = repo.map(str::to_owned);
        Box::pin(async move { reads::get_activity_day(self, now_ms, day, repo.as_deref()).await })
    }

    fn get_activity_repo(
        &self,
        now_ms: i64,
        repo: &str,
        range: &str,
    ) -> BoxFuture<'_, Result<ActivityRepoResponse, InsightsError>> {
        let repo = repo.to_owned();
        let range = range.to_owned();
        Box::pin(async move { reads::get_activity_repo(self, now_ms, &repo, &range).await })
    }

    fn get_spending_work(
        &self,
        now_ms: i64,
        range: &str,
        include_fixed: bool,
    ) -> BoxFuture<'_, Result<WorkResponse, InsightsError>> {
        let range = range.to_owned();
        Box::pin(async move { reads::get_spending_work(self, now_ms, &range, include_fixed).await })
    }

    fn get_spending_personal(
        &self,
        now_ms: i64,
        month: Option<Month>,
    ) -> BoxFuture<'_, Result<PersonalResponse, InsightsError>> {
        Box::pin(reads::get_spending_personal(self, now_ms, month))
    }

    fn preview_rule(
        &self,
        now_ms: i64,
        transaction_id: i64,
        category: &str,
    ) -> BoxFuture<'_, Result<RulePreviewResponse, InsightsError>> {
        let category = category.to_owned();
        Box::pin(async move { reads::preview_rule(self, now_ms, transaction_id, &category).await })
    }

    fn create_transaction(
        &self,
        now_ms: i64,
        req: CreateTransactionRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<(bool, TransactionMutationResponse), InsightsError>> {
        Box::pin(writes::create_transaction(self, now_ms, req, commit_gate))
    }

    fn patch_transaction(
        &self,
        now_ms: i64,
        id: i64,
        req: PatchTransactionRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<TransactionMutationResponse, InsightsError>> {
        Box::pin(writes::patch_transaction(
            self,
            now_ms,
            id,
            req,
            commit_gate,
        ))
    }

    fn set_transaction_category(
        &self,
        now_ms: i64,
        id: i64,
        req: SetCategoryRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<SetCategoryResponse, InsightsError>> {
        Box::pin(writes::set_transaction_category(
            self,
            now_ms,
            id,
            req,
            commit_gate,
        ))
    }

    fn resolve_duplicate(
        &self,
        now_ms: i64,
        id: i64,
        req: ResolveDuplicateRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<ResolveDuplicateResponse, InsightsError>> {
        Box::pin(writes::resolve_duplicate(
            self,
            now_ms,
            id,
            req,
            commit_gate,
        ))
    }

    fn put_subscription(
        &self,
        now_ms: i64,
        merchant_key: &str,
        month: Month,
        req: PutSubscriptionRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<PutSubscriptionResponse, InsightsError>> {
        let merchant_key = merchant_key.to_owned();
        Box::pin(async move {
            writes::put_subscription(self, now_ms, &merchant_key, month, req, commit_gate).await
        })
    }

    fn preview_import(
        &self,
        now_ms: i64,
        params: ImportPreviewParams,
        csv_bytes: Vec<u8>,
    ) -> BoxFuture<'_, Result<ImportPreview, InsightsError>> {
        Box::pin(reads::preview_import(self, now_ms, params, csv_bytes))
    }

    fn commit_import(
        &self,
        now_ms: i64,
        params: ImportCommitParams,
        csv_bytes: Vec<u8>,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<ImportCommitResponse, InsightsError>> {
        Box::pin(writes::commit_import(
            self,
            now_ms,
            params,
            csv_bytes,
            commit_gate,
        ))
    }

    fn get_wealth(
        &self,
        now_ms: i64,
        range: &str,
        ccy: WealthCcy,
        scope: WealthScope,
    ) -> BoxFuture<'_, Result<WealthResponse, InsightsError>> {
        let range = range.to_owned();
        Box::pin(async move { reads::get_wealth(self, now_ms, &range, ccy, scope).await })
    }

    fn set_manual_balance(
        &self,
        now_ms: i64,
        req: PostManualBalanceRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<WealthMutationResponse, InsightsError>> {
        Box::pin(writes::set_manual_balance(self, now_ms, req, commit_gate))
    }

    fn set_manual_price(
        &self,
        now_ms: i64,
        req: PostManualPriceRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<WealthMutationResponse, InsightsError>> {
        Box::pin(writes::set_manual_price(self, now_ms, req, commit_gate))
    }
}

pub(crate) fn map_pg_err(err: tokio_postgres::Error) -> InsightsError {
    if let Some(db_err) = err.as_db_error()
        && db_err.code().code() == "57014"
    {
        return InsightsError::Timeout("insights query timed out".to_owned());
    }
    InsightsError::Unavailable("insights data temporarily unavailable".to_owned())
}

pub(crate) fn map_pool_err(_err: deadpool_postgres::PoolError) -> InsightsError {
    InsightsError::Unavailable("insights data temporarily unavailable".to_owned())
}
