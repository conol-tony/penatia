//! Object-safe port traits (`InsightsStore` and `OwnerLivePort`) and domain
//! error types mapping to Contract §2.1 HTTP status codes.

use std::future::Future;
use std::pin::Pin;

use crate::dates::{Day, Month};
use crate::types::{
    ActivityDayResponse, ActivityRepoResponse, ActivityResponse, CreateTransactionRequest,
    ImportCommitResponse, ImportPreview, PatchTransactionRequest, PersonalResponse,
    PostManualBalanceRequest, PostManualPriceRequest, PutSubscriptionRequest,
    PutSubscriptionResponse, ResolveDuplicateRequest, ResolveDuplicateResponse,
    RulePreviewResponse, SetCategoryRequest, SetCategoryResponse, SourcesResponse, TodayResponse,
    TransactionMutationResponse, WealthCcy, WealthMutationResponse, WealthResponse, WealthScope,
    WorkResponse,
};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Error returned by `InsightsStore` operations, mapping directly to Contract §2.1.
#[derive(Debug, thiserror::Error)]
pub enum InsightsError {
    /// Failed the gate / live-owner recheck (must answer ordinary 404 fallback, no code).
    #[error("gate rejected")]
    GateRejected,

    #[error("{message}")]
    BadRequest {
        field: Option<String>,
        message: String,
    },

    #[error("{0}")]
    NotFound(String),

    #[error("{0}")]
    Conflict(String),

    #[error("{message}")]
    RuleExists {
        message: String,
        category: Option<String>,
        flow: Option<String>,
    },

    #[error("{0}")]
    PreviewChanged(String),

    #[error("{message}")]
    AlreadyImported { message: String, imported_at: i64 },

    #[error("{message}")]
    Invalid {
        field: Option<String>,
        message: String,
    },

    #[error("{0}")]
    InvalidTransition(String),

    #[error("CSV layout not recognised")]
    UnknownLayout {
        columns_found: Vec<String>,
        columns_required: Vec<String>,
    },

    #[error("{0}")]
    Unavailable(String),

    #[error("{0}")]
    Timeout(String),
}

/// Guard holding the `app`-pool `FOR SHARE` lock on the owner's principal and
/// `all`/`admin` grant rows across the Insights commit (§2.1 step 3).
pub trait OwnerHoldGuard: Send {}

/// Closure invoked by a write transaction after staging work and immediately
/// before committing, returning the `OwnerHoldGuard` (or `Err(GateRejected)`).
pub type CommitGate = Box<
    dyn FnOnce() -> Pin<
            Box<dyn Future<Output = Result<Box<dyn OwnerHoldGuard>, InsightsError>> + Send>,
        > + Send,
>;

/// Result returned by [`OwnerLivePort::owner_hold`].
pub type OwnerHoldResult = Option<(i64, Box<dyn OwnerHoldGuard>)>;

/// Object-safe port implemented by `penatia_store::Store` on the `penatia_app`
/// pool for live owner verification and write-commit serialization (§2.1, §6.1).
pub trait OwnerLivePort: Send + Sync {
    /// Check condition (e) on the `penatia_app` pool at `at_ms`.
    fn owner_live(
        &self,
        owner_id: i64,
        token_sha256: Option<[u8; 32]>,
        at_ms: i64,
    ) -> BoxFuture<'_, Result<bool, InsightsError>>;

    /// Open a transaction on `penatia_app`, lock the owner's principal row and
    /// its `all`/`admin` grant rows `FOR SHARE`, then invoke `sample_and_check`
    /// with the newly sampled clock (after locks return) to verify (d) and (e)
    /// against the locked rows. Returns a guard holding the transaction open
    /// until dropped.
    fn owner_hold(
        &self,
        owner_id: i64,
        token_sha256: [u8; 32],
        clock: Box<dyn Fn() -> i64 + Send + Sync>,
    ) -> BoxFuture<'_, Result<OwnerHoldResult, InsightsError>>;
}

/// Query parameters for `POST /ledger/imports/preview`.
#[derive(Clone, Debug)]
pub struct ImportPreviewParams {
    pub account: String,
    pub name: String,
    pub period: Option<(Day, Day)>,
}

/// Query parameters for `POST /ledger/imports`.
#[derive(Clone, Debug)]
pub struct ImportCommitParams {
    pub account: String,
    pub name: String,
    pub period: Option<(Day, Day)>,
    pub sha256: String,
    pub preview: String,
}

/// Async persistence boundary for all Insights read and write operations.
///
/// Every method receives `now_ms` from its caller (no `now()` in SQL).
pub trait InsightsStore: Send + Sync {
    fn get_sources(&self, now_ms: i64) -> BoxFuture<'_, Result<SourcesResponse, InsightsError>>;

    fn get_today(&self, now_ms: i64) -> BoxFuture<'_, Result<TodayResponse, InsightsError>>;

    fn get_activity(
        &self,
        now_ms: i64,
        range: &str,
        repo: Option<&str>,
    ) -> BoxFuture<'_, Result<ActivityResponse, InsightsError>>;

    fn get_activity_day(
        &self,
        now_ms: i64,
        day: Day,
        repo: Option<&str>,
    ) -> BoxFuture<'_, Result<ActivityDayResponse, InsightsError>>;

    fn get_activity_repo(
        &self,
        now_ms: i64,
        repo: &str,
        range: &str,
    ) -> BoxFuture<'_, Result<ActivityRepoResponse, InsightsError>>;

    fn get_spending_work(
        &self,
        now_ms: i64,
        range: &str,
        include_fixed: bool,
    ) -> BoxFuture<'_, Result<WorkResponse, InsightsError>>;

    fn get_spending_personal(
        &self,
        now_ms: i64,
        month: Option<Month>,
    ) -> BoxFuture<'_, Result<PersonalResponse, InsightsError>>;

    fn preview_rule(
        &self,
        now_ms: i64,
        transaction_id: i64,
        category: &str,
    ) -> BoxFuture<'_, Result<RulePreviewResponse, InsightsError>>;

    fn create_transaction(
        &self,
        now_ms: i64,
        req: CreateTransactionRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<(bool, TransactionMutationResponse), InsightsError>>;

    fn patch_transaction(
        &self,
        now_ms: i64,
        id: i64,
        req: PatchTransactionRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<TransactionMutationResponse, InsightsError>>;

    fn set_transaction_category(
        &self,
        now_ms: i64,
        id: i64,
        req: SetCategoryRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<SetCategoryResponse, InsightsError>>;

    fn resolve_duplicate(
        &self,
        now_ms: i64,
        id: i64,
        req: ResolveDuplicateRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<ResolveDuplicateResponse, InsightsError>>;

    fn put_subscription(
        &self,
        now_ms: i64,
        merchant_key: &str,
        month: Month,
        req: PutSubscriptionRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<PutSubscriptionResponse, InsightsError>>;

    fn preview_import(
        &self,
        now_ms: i64,
        params: ImportPreviewParams,
        csv_bytes: Vec<u8>,
    ) -> BoxFuture<'_, Result<ImportPreview, InsightsError>>;

    fn commit_import(
        &self,
        now_ms: i64,
        params: ImportCommitParams,
        csv_bytes: Vec<u8>,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<ImportCommitResponse, InsightsError>>;

    fn get_wealth(
        &self,
        now_ms: i64,
        range: &str,
        ccy: WealthCcy,
        scope: WealthScope,
    ) -> BoxFuture<'_, Result<WealthResponse, InsightsError>>;

    fn set_manual_balance(
        &self,
        now_ms: i64,
        req: PostManualBalanceRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<WealthMutationResponse, InsightsError>>;

    fn set_manual_price(
        &self,
        now_ms: i64,
        req: PostManualPriceRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<WealthMutationResponse, InsightsError>>;
}
