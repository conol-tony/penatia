//! Private Insights HTTP API (`/api/v1/insights/*`) and module routes
//! (`/api/v1/modules` and `/api/v1/modules/a/{ticket}/{file}`), Contract A.
//!
//! All routes are registered only when Insights is enabled and sit behind a
//! single fail-closed gate that runs before any query, method, or body
//! extractor and answers identically to the base fallback (`404 {"error":"not found"}`).

mod handlers;

use std::collections::VecDeque;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::{Request, State};
use axum::handler::Handler;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, any};
use penatia_core::model::Principal;
use penatia_insights::ports::{CommitGate, InsightsError, InsightsStore, OwnerLivePort};
use serde_json::json;
use tokio::time::Instant;

use crate::{App, Tokens, is_global_user_admin};

/// Maximum total duration for any Insights request from gate entry through
/// body, file, database, recheck, and response finalization (§6.1, Finding 4).
pub const INSIGHTS_TIMEOUT: Duration = Duration::from_secs(4);
/// Time reserved inside `INSIGHTS_TIMEOUT` for final live-owner recheck on
/// read/error/timeout paths.
pub(crate) const FINALIZE_RESERVE: Duration = Duration::from_millis(250);
/// Ticket validity duration (120 seconds, §2.1).
pub const TICKET_TTL_MS: i64 = 120_000;
/// Maximum number of concurrently live tickets (oldest evicted, §2.1).
pub const MAX_LIVE_TICKETS: usize = 16;

/// Clock returning Unix milliseconds.
pub type InsightsClock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// Parsed canonical `[insights] origin` (`scheme://host[:port]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanonicalOrigin {
    pub raw: String,
    pub scheme: String,
    pub host: String,
    pub port: Option<u16>,
}

/// Validate and parse `[insights] origin` per Contract §5.4 S3 (Finding 5):
/// - `http://` followed by a loopback host (`localhost`, `127.0.0.1`, `[::1]`)
///   or `https://` followed by any valid canonical lowercase host;
/// - IPv6 literals must parse as valid `Ipv6Addr` and match exact RFC 5952
///   serialization, with IPv4-mapped addresses in hexadecimal as browsers do;
/// - DNS names must use valid lowercase labels (`1..=63` chars, `[a-z0-9-]`, no
///   leading/trailing `-`, total length `<= 253`), and numeric-ending hosts
///   must be strict canonical 4-octet decimal `Ipv4Addr` (rejecting abbreviated
///   or non-decimal forms like `127.1`, `0x7f000001`, `2130706433`, `127.0.0.01`);
/// - port must be strictly ASCII digits `1..=65535` with no leading zero or sign,
///   and must not repeat the scheme's default port (`80` / `443`);
/// - no userinfo, path, query, fragment, whitespace, or control characters.
pub fn parse_canonical_origin(origin: &str) -> Result<CanonicalOrigin, String> {
    if origin.is_empty() || origin.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("insights.origin must be a canonical scheme://host[:port] origin".to_owned());
    }
    let (scheme, rest) = if let Some(r) = origin.strip_prefix("http://") {
        ("http", r)
    } else if let Some(r) = origin.strip_prefix("https://") {
        ("https", r)
    } else {
        return Err("insights.origin must start with http:// or https://".to_owned());
    };
    if rest.is_empty() || rest.contains(['/', '?', '#', '@', '\\']) {
        return Err(
            "insights.origin must not contain userinfo, path, query, or fragment".to_owned(),
        );
    }

    let (host, port) = if rest.starts_with('[') {
        let close = rest
            .find(']')
            .ok_or_else(|| "insights.origin has an unclosed IPv6 literal".to_owned())?;
        let bracketed = &rest[..=close];
        let inner = &rest[1..close];
        let after = &rest[close + 1..];
        let p = parse_optional_port(after, scheme)?;
        let ip = Ipv6Addr::from_str(inner)
            .map_err(|_| "insights.origin has an invalid IPv6 address literal".to_owned())?;
        let canonical = canonical_ipv6_host(ip);
        if bracketed != canonical {
            return Err(
                "insights.origin must use canonical RFC 5952 IPv6 serialization".to_owned(),
            );
        }
        (canonical, p)
    } else {
        let (h, after) = match rest.find(':') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, ""),
        };
        let p = parse_optional_port(after, scheme)?;
        validate_canonical_host(h)?;
        (h.to_owned(), p)
    };

    if scheme == "http" && !matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]") {
        return Err(
            "insights.origin with http:// is only allowed for loopback hosts (localhost, 127.0.0.1, [::1])"
                .to_owned(),
        );
    }

    Ok(CanonicalOrigin {
        raw: origin.to_owned(),
        scheme: scheme.to_owned(),
        host,
        port,
    })
}

/// The host as a browser serializes it in `Origin` and `Host`. Browsers write an
/// IPv4-mapped address in hexadecimal, where Rust prints the dotted form.
fn canonical_ipv6_host(ip: Ipv6Addr) -> String {
    if ip.to_ipv4_mapped().is_some() {
        let [.., high, low] = ip.segments();
        format!("[::ffff:{high:x}:{low:x}]")
    } else {
        format!("[{ip}]")
    }
}

fn validate_canonical_host(h: &str) -> Result<(), String> {
    if h.is_empty() || h.len() > 253 {
        return Err("insights.origin host length out of range".to_owned());
    }
    if h.starts_with('.') || h.ends_with('.') || h.contains("..") {
        return Err("insights.origin must not have empty or trailing DNS labels".to_owned());
    }
    if h.bytes().any(|b| b.is_ascii_uppercase()) {
        return Err("insights.origin must use a canonical lowercase host".to_owned());
    }
    let labels: Vec<&str> = h.split('.').collect();
    for label in &labels {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err("insights.origin contains an invalid DNS label".to_owned());
        }
    }

    // WHATWG URL / browser numeric-host rule: if the final label is a numeric
    // IPv4-style number (all digits or 0x<hex>), the host is treated as an IPv4
    // number by browsers and MUST be a strict canonical 4-octet dotted-quad.
    let last = *labels.last().expect("non-empty labels");
    let last_is_numeric = last.bytes().all(|b| b.is_ascii_digit())
        || last
            .strip_prefix("0x")
            .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_hexdigit()));
    if last_is_numeric {
        let ip = Ipv4Addr::from_str(h)
            .map_err(|_| "insights.origin has a non-canonical numeric IPv4 host".to_owned())?;
        if ip.to_string() != h {
            return Err("insights.origin must use canonical decimal IPv4 notation".to_owned());
        }
    }
    Ok(())
}

fn parse_optional_port(after: &str, scheme: &str) -> Result<Option<u16>, String> {
    if after.is_empty() {
        return Ok(None);
    }
    let digits = after
        .strip_prefix(':')
        .ok_or_else(|| "insights.origin has invalid port syntax".to_owned())?;
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err("insights.origin has an invalid port".to_owned());
    }
    let port: u16 = digits
        .parse()
        .map_err(|_| "insights.origin port out of range 1..=65535".to_owned())?;
    if (scheme == "http" && port == 80) || (scheme == "https" && port == 443) {
        return Err("insights.origin must not include the default port".to_owned());
    }
    Ok(Some(port))
}

/// Compare an HTTP `Host` header against the expected canonical authority (§2.1 (a)).
fn host_matches_origin(headers: &HeaderMap, origin: &CanonicalOrigin) -> bool {
    let mut iter = headers.get_all(header::HOST).iter();
    let Some(first) = iter.next() else {
        return false;
    };
    if iter.next().is_some() {
        return false;
    }
    let Ok(raw) = first.to_str() else {
        return false;
    };
    if raw.is_empty()
        || raw
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return false;
    }
    let (h, p_str) = if raw.starts_with('[') {
        let Some(close) = raw.find(']') else {
            return false;
        };
        let host_part = &raw[..=close];
        let rest = &raw[close + 1..];
        if rest.is_empty() {
            (host_part, None)
        } else if let Some(digits) = rest.strip_prefix(':') {
            (host_part, Some(digits))
        } else {
            return false;
        }
    } else if let Some((host_part, digits)) = raw.split_once(':') {
        (host_part, Some(digits))
    } else {
        (raw, None)
    };

    if !h.eq_ignore_ascii_case(&origin.host) {
        return false;
    }
    match (origin.port, p_str) {
        (None, None) => true,
        (Some(expected), Some(digits)) => {
            !digits.is_empty()
                && !digits.starts_with('0')
                && digits.bytes().all(|b| b.is_ascii_digit())
                && digits.parse::<u16>().ok() == Some(expected)
        }
        _ => false,
    }
}

/// Compare an optional `Origin` header against `[insights] origin` (§2.1 (b)).
fn origin_header_matches(headers: &HeaderMap, origin: &CanonicalOrigin) -> bool {
    let mut iter = headers.get_all(header::ORIGIN).iter();
    let Some(first) = iter.next() else {
        return true; // Optional when not sent
    };
    if iter.next().is_some() {
        return false;
    }
    first.to_str().ok() == Some(origin.raw.as_str())
}

#[derive(Clone, Debug)]
struct TicketEntry {
    ticket: String,
    owner_id: i64,
    token_sha256: [u8; 32],
    expires_at_ms: i64,
}

#[derive(Default)]
struct TicketTable {
    entries: Mutex<VecDeque<TicketEntry>>,
}

impl TicketTable {
    fn mint(
        &self,
        owner_id: i64,
        token_sha256: [u8; 32],
        now_ms: i64,
    ) -> Result<String, InsightsError> {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes)
            .map_err(|_| InsightsError::Unavailable("random source unavailable".to_owned()))?;
        let ticket = hex::encode(bytes);
        let mut guard = self
            .entries
            .lock()
            .map_err(|_| InsightsError::Unavailable("ticket store poisoned".to_owned()))?;
        // Prune expired entries first
        guard.retain(|e| now_ms < e.expires_at_ms);
        while guard.len() >= MAX_LIVE_TICKETS {
            guard.pop_front();
        }
        guard.push_back(TicketEntry {
            ticket: ticket.clone(),
            owner_id,
            token_sha256,
            expires_at_ms: now_ms.saturating_add(TICKET_TTL_MS),
        });
        Ok(ticket)
    }

    fn lookup(&self, ticket: &str, now_ms: i64) -> Option<(i64, [u8; 32])> {
        if ticket.len() != 64
            || !ticket
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return None;
        }
        let mut guard = self.entries.lock().ok()?;
        guard.retain(|e| now_ms < e.expires_at_ms);
        guard
            .iter()
            .find(|e| e.ticket == ticket && now_ms < e.expires_at_ms)
            .map(|e| (e.owner_id, e.token_sha256))
    }

    fn discard_for(&self, owner_id: i64, token_sha256: [u8; 32]) {
        if let Ok(mut guard) = self.entries.lock() {
            guard.retain(|e| !(e.owner_id == owner_id && e.token_sha256 == token_sha256));
        }
    }

    fn discard_all_for_owner(&self, owner_id: i64) {
        if let Ok(mut guard) = self.entries.lock() {
            guard.retain(|e| e.owner_id != owner_id);
        }
    }
}

/// Verified owner credentials and shared request deadline attached by the gate middleware.
#[derive(Clone, Debug)]
pub(crate) struct VerifiedOwner {
    pub owner_id: i64,
    pub token_sha256: [u8; 32],
    pub ticket: Option<String>,
    pub deadline: Instant,
}

impl VerifiedOwner {
    /// Deadline for pre-finalization work (body, file, DB), reserving
    /// [`FINALIZE_RESERVE`] for the post-operation live-owner recheck (Finding 4).
    pub(crate) fn work_deadline(&self) -> Instant {
        self.deadline
            .checked_sub(FINALIZE_RESERVE)
            .unwrap_or(self.deadline)
    }
}

/// Self-contained state for the Insights router (A5).
#[derive(Clone)]
pub struct InsightsState {
    pub(crate) app: App,
    pub(crate) owner_live: Arc<dyn OwnerLivePort>,
    pub(crate) db: Arc<dyn InsightsStore>,
    pub(crate) owner_id: i64,
    pub(crate) origin: CanonicalOrigin,
    pub(crate) private_dir: Option<PathBuf>,
    pub(crate) clock: InsightsClock,
    tickets: Arc<TicketTable>,
}

impl InsightsState {
    /// Construct Insights state using the system wall clock.
    pub fn new<L: OwnerLivePort + 'static>(
        app: App,
        owner_live: L,
        db: Arc<dyn InsightsStore>,
        owner_id: i64,
        origin: String,
        private_dir: Option<PathBuf>,
    ) -> Self {
        Self::with_clock(
            app,
            Arc::new(owner_live),
            db,
            owner_id,
            origin,
            private_dir,
            Arc::new(crate::now),
        )
    }

    /// Construct Insights state with an injected clock (for pinned tests).
    pub fn with_clock(
        app: App,
        owner_live: Arc<dyn OwnerLivePort>,
        db: Arc<dyn InsightsStore>,
        owner_id: i64,
        origin: String,
        private_dir: Option<PathBuf>,
        clock: InsightsClock,
    ) -> Self {
        let canonical = parse_canonical_origin(&origin)
            .expect("InsightsState requires a pre-validated canonical origin");
        Self {
            app,
            owner_live,
            db,
            owner_id,
            origin: canonical,
            private_dir,
            clock,
            tickets: Arc::new(TicketTable::default()),
        }
    }

    pub(crate) fn now_ms(&self) -> i64 {
        (self.clock)()
    }

    /// Check in-memory condition (d) for the owner at `at_ms`.
    pub(crate) fn check_memory_admin(&self, at_ms: i64) -> bool {
        let Ok(core) = self.app.core.lock() else {
            return false;
        };
        is_global_user_admin(&core, &Principal::User(self.owner_id), at_ms)
    }

    /// Re-verify conditions (c)–(e) (and ticket liveness when present) at a
    /// freshly sampled clock within the request's single deadline (§2.1 step 3,
    /// Findings 1 & 4). Discards affected tickets when a check fails. A database
    /// that gives no answer is [`InsightsError::Unavailable`], not a refusal.
    pub(crate) async fn recheck_read(&self, owner: &VerifiedOwner) -> Result<(), InsightsError> {
        let at_ms = self.now_ms();
        if let Some(ref ticket) = owner.ticket
            && self.tickets.lookup(ticket, at_ms).is_none()
        {
            return Err(InsightsError::GateRejected);
        }
        if !self.check_memory_admin(at_ms) {
            self.tickets.discard_all_for_owner(self.owner_id);
            return Err(InsightsError::GateRejected);
        }
        match tokio::time::timeout_at(
            owner.deadline,
            self.owner_live
                .owner_live(owner.owner_id, Some(owner.token_sha256), at_ms),
        )
        .await
        {
            Ok(Ok(true)) => Ok(()),
            Ok(Ok(false)) => {
                self.tickets.discard_for(owner.owner_id, owner.token_sha256);
                Err(InsightsError::GateRejected)
            }
            // No check failed: keep the tickets.
            Ok(Err(_)) | Err(_) => Err(owner_check_unavailable()),
        }
    }

    /// Build a `CommitGate` closure for writes (§2.1 step 3, Findings 1 & 4):
    /// acquires `FOR SHARE` on `app.principals` and `app.grants` within the
    /// request's deadline for that wait, samples the clock *after* locks return,
    /// checks (d) and (e) against the locked rows, and holds the lock through
    /// the Insights commit. A check that fails is [`InsightsError::GateRejected`];
    /// a hold that gets no answer is [`InsightsError::Unavailable`]. Either way
    /// nothing is committed.
    pub(crate) fn make_commit_gate(&self, owner: &VerifiedOwner) -> CommitGate {
        let state = self.clone();
        let owner_id = owner.owner_id;
        let token_sha256 = owner.token_sha256;
        let deadline = owner.work_deadline();
        Box::new(move || {
            Box::pin(async move {
                let clock = state.clock.clone();
                let clock_box: Box<dyn Fn() -> i64 + Send + Sync> = Box::new(move || (clock)());
                let held = match tokio::time::timeout_at(
                    deadline,
                    state
                        .owner_live
                        .owner_hold(owner_id, token_sha256, clock_box),
                )
                .await
                {
                    Ok(Ok(h)) => h,
                    // No check was made, so none failed: keep the tickets.
                    Ok(Err(_)) | Err(_) => return Err(owner_check_unavailable()),
                };
                match held {
                    Some((sampled_ms, guard)) => {
                        if state.check_memory_admin(sampled_ms) {
                            Ok(guard)
                        } else {
                            drop(guard);
                            state.tickets.discard_all_for_owner(owner_id);
                            Err(InsightsError::GateRejected)
                        }
                    }
                    None => {
                        state.tickets.discard_for(owner_id, token_sha256);
                        Err(InsightsError::GateRejected)
                    }
                }
            })
        })
    }

    pub(crate) fn mint_ticket(
        &self,
        owner: &VerifiedOwner,
        now_ms: i64,
    ) -> Result<String, InsightsError> {
        self.tickets
            .mint(owner.owner_id, owner.token_sha256, now_ms)
    }
}

/// The database did not say whether the owner still has access: it failed, or did
/// not answer in time. This refuses nobody, so it must not look like the fallback,
/// which the web application takes to mean that Insights is switched off.
fn owner_check_unavailable() -> InsightsError {
    InsightsError::Unavailable("insights data temporarily unavailable".to_owned())
}

/// Ordinary fallback 404 identical to the base router's `/api/v1/nope` answer (§2.1).
pub(crate) fn fallback_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        axum::Json(json!({ "error": "not found" })),
    )
        .into_response()
}

/// Attach `Cache-Control: no-store` to every response that passed the gate (§2.1).
pub(crate) fn with_no_store(mut resp: Response) -> Response {
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/// Gate middleware running in front of EVERY Insights and module route BEFORE
/// any query parse or body read (§2.1). It knows the method that the route supports.
async fn gate_middleware(
    State((state, supported)): State<(InsightsState, Method)>,
    mut req: Request,
    next: Next,
) -> Response {
    let deadline = Instant::now() + INSIGHTS_TIMEOUT;

    // (a) Authority check
    if !host_matches_origin(req.headers(), &state.origin) {
        return fallback_not_found();
    }
    // (b) Origin check (when present)
    if !origin_header_matches(req.headers(), &state.origin) {
        return fallback_not_found();
    }

    let path = req.uri().path().to_owned();
    let now_ms = state.now_ms();

    // (c) Identify owner: ticket for M2 asset route, bearer token for everything else
    let verified = if let Some(rest) = path.strip_prefix("/api/v1/modules/a/") {
        let Some((ticket, file)) = rest.split_once('/') else {
            return fallback_not_found();
        };
        if file != "module.js" && file != "module.css" {
            return fallback_not_found();
        }
        let Some((owner_id, token_sha256)) = state.tickets.lookup(ticket, now_ms) else {
            return fallback_not_found();
        };
        if owner_id != state.owner_id {
            return fallback_not_found();
        }
        VerifiedOwner {
            owner_id,
            token_sha256,
            ticket: Some(ticket.to_owned()),
            deadline,
        }
    } else {
        let Some(token) = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
        else {
            return fallback_not_found();
        };
        let digest = Tokens::digest(token);
        let Some(principal) = state.app.tokens.principal(token) else {
            return fallback_not_found();
        };
        if *principal != Principal::User(state.owner_id) {
            return fallback_not_found();
        }
        VerifiedOwner {
            owner_id: state.owner_id,
            token_sha256: digest,
            ticket: None,
            deadline,
        }
    };

    // (d) Live grant in memory
    if !state.check_memory_admin(now_ms) {
        state.tickets.discard_all_for_owner(state.owner_id);
        return fallback_not_found();
    }

    // Whoever they are, a method that the route does not support has no answer. This
    // needs no database, so it holds without one.
    if *req.method() != supported {
        return fallback_not_found();
    }

    // (e) Live grant in database (penatia_app pool), bounded by the single request deadline
    let live = tokio::time::timeout_at(
        verified.work_deadline(),
        state
            .owner_live
            .owner_live(verified.owner_id, Some(verified.token_sha256), now_ms),
    )
    .await;
    match live {
        Ok(Ok(true)) => {}
        Ok(Ok(false)) => {
            state
                .tickets
                .discard_for(verified.owner_id, verified.token_sha256);
            return fallback_not_found();
        }
        // Everything the request itself proves has passed, so this is the owner.
        Ok(Err(_)) | Err(_) => return handlers::map_error(owner_check_unavailable()),
    }

    req.extensions_mut().insert(verified);
    next.run(req).await
}

/// A route behind the gate that supports one method. The gate alone checks it.
fn gated<H, T>(state: &InsightsState, method: Method, handler: H) -> MethodRouter<InsightsState>
where
    H: Handler<T, InsightsState>,
    T: 'static,
{
    any(handler).layer(middleware::from_fn_with_state(
        (state.clone(), method),
        gate_middleware,
    ))
}

/// Assemble the self-contained Insights + module router (Contract §2.4 & S2).
///
/// Every path is registered for every HTTP method so that an unsupported one goes
/// through the gate too and answers the fallback `404` (never `405`).
pub fn router(state: InsightsState) -> Router {
    Router::new()
        .route(
            "/api/v1/modules",
            gated(&state, Method::GET, handlers::modules_descriptor),
        )
        .route(
            "/api/v1/modules/a/{ticket}/{file}",
            gated(&state, Method::GET, handlers::module_asset),
        )
        .route(
            "/api/v1/insights/sources",
            gated(&state, Method::GET, handlers::get_sources),
        )
        .route(
            "/api/v1/insights/today",
            gated(&state, Method::GET, handlers::get_today),
        )
        .route(
            "/api/v1/insights/activity",
            gated(&state, Method::GET, handlers::get_activity),
        )
        .route(
            "/api/v1/insights/activity/day",
            gated(&state, Method::GET, handlers::get_activity_day),
        )
        .route(
            "/api/v1/insights/activity/repo",
            gated(&state, Method::GET, handlers::get_activity_repo),
        )
        .route(
            "/api/v1/insights/spending/work",
            gated(&state, Method::GET, handlers::get_spending_work),
        )
        .route(
            "/api/v1/insights/spending/personal",
            gated(&state, Method::GET, handlers::get_spending_personal),
        )
        .route(
            "/api/v1/insights/ledger/rules/preview",
            gated(&state, Method::GET, handlers::get_rule_preview),
        )
        .route(
            "/api/v1/insights/ledger/transactions",
            gated(&state, Method::POST, handlers::post_transaction),
        )
        .route(
            "/api/v1/insights/ledger/transactions/{id}",
            gated(&state, Method::PATCH, handlers::patch_transaction),
        )
        .route(
            "/api/v1/insights/ledger/transactions/{id}/category",
            gated(&state, Method::POST, handlers::post_transaction_category),
        )
        .route(
            "/api/v1/insights/ledger/transactions/{id}/duplicate",
            gated(&state, Method::POST, handlers::post_transaction_duplicate),
        )
        .route(
            "/api/v1/insights/ledger/subscriptions/{merchant_key}",
            gated(&state, Method::PUT, handlers::put_subscription),
        )
        .route(
            "/api/v1/insights/ledger/imports/preview",
            gated(&state, Method::POST, handlers::post_import_preview),
        )
        .route(
            "/api/v1/insights/ledger/imports",
            gated(&state, Method::POST, handlers::post_import_commit),
        )
        .route(
            "/api/v1/insights/wealth",
            gated(&state, Method::GET, handlers::get_wealth),
        )
        .route(
            "/api/v1/insights/wealth/balances",
            gated(&state, Method::POST, handlers::post_wealth_balance),
        )
        .route(
            "/api/v1/insights/wealth/prices",
            gated(&state, Method::POST, handlers::post_wealth_price),
        )
        .with_state(state)
}
