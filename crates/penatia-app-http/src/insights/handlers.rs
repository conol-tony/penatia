//! Route handlers, strict query/body parsers, and error mapping for Insights.

use std::collections::{BTreeMap, HashSet};

use axum::Json;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use http_body_util::BodyExt;
use penatia_insights::dates::{Day, Month};
use penatia_insights::ports::{ImportCommitParams, ImportPreviewParams, InsightsError};
use penatia_insights::types::{
    CreateTransactionRequest, PatchTransactionRequest, PostManualBalanceRequest,
    PostManualPriceRequest, PutSubscriptionRequest, ResolveDuplicateRequest, SetCategoryRequest,
    WealthCcy, WealthScope,
};
use serde::de::{DeserializeOwned, MapAccess, SeqAccess, Visitor};
use serde_json::{Value, json};

use super::{INSIGHTS_TIMEOUT, InsightsState, VerifiedOwner, fallback_not_found, with_no_store};

const MAX_JSON_BYTES: usize = 32 * 1024;
const MAX_CSV_BYTES: usize = 1024 * 1024;

// ============================================================================
// Error & response helpers
// ============================================================================

fn map_error(err: InsightsError) -> Response {
    match err {
        InsightsError::GateRejected => fallback_not_found(),
        InsightsError::BadRequest { field, message } => {
            let mut body = json!({ "error": message, "code": "bad_request" });
            if let Some(f) = field {
                body["field"] = Value::String(f);
            }
            with_no_store((StatusCode::BAD_REQUEST, Json(body)).into_response())
        }
        InsightsError::NotFound(message) => with_no_store(
            (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": message, "code": "not_found" })),
            )
                .into_response(),
        ),
        InsightsError::Conflict(message) => with_no_store(
            (
                StatusCode::CONFLICT,
                Json(json!({ "error": message, "code": "conflict" })),
            )
                .into_response(),
        ),
        InsightsError::RuleExists {
            message,
            category,
            flow,
        } => with_no_store(
            (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": message,
                    "code": "rule_exists",
                    "category": category,
                    "flow": flow,
                })),
            )
                .into_response(),
        ),
        InsightsError::PreviewChanged(message) => with_no_store(
            (
                StatusCode::CONFLICT,
                Json(json!({ "error": message, "code": "preview_changed" })),
            )
                .into_response(),
        ),
        InsightsError::AlreadyImported {
            message,
            imported_at,
        } => with_no_store(
            (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": message,
                    "code": "already_imported",
                    "imported_at": imported_at,
                })),
            )
                .into_response(),
        ),
        InsightsError::Invalid { field, message } => {
            let mut body = json!({ "error": message, "code": "invalid" });
            if let Some(f) = field {
                body["field"] = Value::String(f);
            }
            with_no_store((StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response())
        }
        InsightsError::InvalidTransition(message) => with_no_store(
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": message, "code": "invalid_transition" })),
            )
                .into_response(),
        ),
        InsightsError::UnknownLayout {
            columns_found,
            columns_required,
        } => with_no_store(
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "error": "CSV header not recognised",
                    "code": "unknown_layout",
                    "columns_found": columns_found,
                    "columns_required": columns_required,
                })),
            )
                .into_response(),
        ),
        InsightsError::Unavailable(message) => with_no_store(
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": message, "code": "unavailable" })),
            )
                .into_response(),
        ),
    }
}

fn bad_request(field: Option<&str>, message: impl Into<String>) -> Response {
    map_error(InsightsError::BadRequest {
        field: field.map(str::to_owned),
        message: message.into(),
    })
}

fn too_large(message: &str) -> Response {
    with_no_store(
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({ "error": message, "code": "too_large" })),
        )
            .into_response(),
    )
}

fn unsupported_media_type(expected: &str) -> Response {
    with_no_store(
        (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Json(json!({
                "error": format!("Content-Type must be {expected}"),
                "code": "unsupported_media_type",
            })),
        )
            .into_response(),
    )
}

fn extract_owner(req: &Request) -> Option<VerifiedOwner> {
    req.extensions().get::<VerifiedOwner>().cloned()
}

/// Parse query string strictly: rejects unknown keys, duplicate keys, or invalid percent-encoding.
fn parse_query_strict(
    query: Option<&str>,
    allowed: &[&str],
) -> Result<BTreeMap<String, String>, Response> {
    let mut map = BTreeMap::new();
    let Some(raw) = query else {
        return Ok(map);
    };
    if raw.is_empty() {
        return Ok(map);
    }
    for pair in raw.split('&') {
        if pair.is_empty() {
            return Err(bad_request(None, "malformed query string"));
        }
        let (k_raw, v_raw) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => return Err(bad_request(None, "malformed query parameter")),
        };
        let k = percent_decode(k_raw).ok_or_else(|| bad_request(None, "invalid query encoding"))?;
        let v =
            percent_decode(v_raw).ok_or_else(|| bad_request(Some(&k), "invalid query encoding"))?;
        if !allowed.contains(&k.as_str()) {
            return Err(bad_request(Some(&k), format!("unknown query key `{k}`")));
        }
        if map.insert(k.clone(), v).is_some() {
            return Err(bad_request(Some(&k), format!("duplicate query key `{k}`")));
        }
    }
    Ok(map)
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                if i + 2 >= bytes.len() {
                    return None;
                }
                let hi = hex_nibble(bytes[i + 1])?;
                let lo = hex_nibble(bytes[i + 2])?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Read body bytes up to `limit`, returning `413 too_large` immediately when exceeded.
async fn read_bounded_body(req: Request, limit: usize) -> Result<Vec<u8>, Response> {
    if let Some(cl) = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
        && cl > limit
    {
        return Err(too_large("request body exceeds size limit"));
    }
    let mut body = req.into_body();
    let mut buf = Vec::new();
    while let Some(frame_res) = body.frame().await {
        let frame = frame_res.map_err(|_| bad_request(None, "failed to read request body"))?;
        if let Ok(data) = frame.into_data() {
            if buf.len().saturating_add(data.len()) > limit {
                return Err(too_large("request body exceeds size limit"));
            }
            buf.extend_from_slice(&data);
        }
    }
    Ok(buf)
}

fn check_content_type(req: &Request, expected_mime: &str) -> Result<(), Response> {
    let ct = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(';').next().unwrap_or("").trim())
        .unwrap_or("");
    if !ct.eq_ignore_ascii_case(expected_mime) {
        return Err(unsupported_media_type(expected_mime));
    }
    Ok(())
}

/// Verify JSON contains no duplicate object keys at any nesting level (§2.3).
struct NoDupKeys;

impl<'de> serde::Deserialize<'de> for NoDupKeys {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = NoDupKeys;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any JSON value without duplicate object keys")
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(NoDupKeys)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(NoDupKeys)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(NoDupKeys)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(NoDupKeys)
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(NoDupKeys)
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(NoDupKeys)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<NoDupKeys>()?.is_some() {}
                Ok(NoDupKeys)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut seen = HashSet::new();
                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(serde::de::Error::custom(format!("duplicate key `{key}`")));
                    }
                    let _: NoDupKeys = map.next_value()?;
                }
                Ok(NoDupKeys)
            }
        }
        deserializer.deserialize_any(V)
    }
}

async fn read_json_body<T: DeserializeOwned>(req: Request) -> Result<T, Response> {
    check_content_type(&req, "application/json")?;
    let bytes = read_bounded_body(req, MAX_JSON_BYTES).await?;
    serde_json::from_slice::<NoDupKeys>(&bytes)
        .map_err(|e| bad_request(None, format!("invalid JSON: {e}")))?;
    serde_json::from_slice::<T>(&bytes)
        .map_err(|e| bad_request(None, format!("invalid JSON body: {e}")))
}

async fn finish_read<T: serde::Serialize>(
    state: &InsightsState,
    owner: &VerifiedOwner,
    res: Result<Result<T, InsightsError>, tokio::time::error::Elapsed>,
) -> Response {
    let payload = match res {
        Ok(Ok(val)) => val,
        Ok(Err(e)) => {
            if !state.recheck_read(owner).await {
                return fallback_not_found();
            }
            return map_error(e);
        }
        Err(_) => {
            if !state.recheck_read(owner).await {
                return fallback_not_found();
            }
            return map_error(InsightsError::Unavailable("request timed out".to_owned()));
        }
    };
    // Step 3: repeat (c)-(e) after reading and before releasing any response
    if !state.recheck_read(owner).await {
        return fallback_not_found();
    }
    with_no_store((StatusCode::OK, Json(payload)).into_response())
}

fn finish_write<T: serde::Serialize>(
    status: StatusCode,
    res: Result<Result<T, InsightsError>, tokio::time::error::Elapsed>,
) -> Response {
    match res {
        Ok(Ok(val)) => with_no_store((status, Json(val)).into_response()),
        Ok(Err(e)) => map_error(e),
        Err(_) => map_error(InsightsError::Unavailable("request timed out".to_owned())),
    }
}

// ============================================================================
// M1 & M2 — Module routes
// ============================================================================

pub(crate) async fn modules_descriptor(
    State(state): State<InsightsState>,
    req: Request,
) -> Response {
    if req.method() != Method::GET {
        return fallback_not_found();
    }
    let Some(owner) = extract_owner(&req) else {
        return fallback_not_found();
    };
    if let Err(resp) = parse_query_strict(req.uri().query(), &[]) {
        return resp;
    }

    let (has_js, has_css) = match &state.private_dir {
        Some(dir) => {
            let js = tokio::fs::metadata(dir.join("module.js"))
                .await
                .is_ok_and(|m| m.is_file());
            let css = if js {
                tokio::fs::metadata(dir.join("module.css"))
                    .await
                    .is_ok_and(|m| m.is_file())
            } else {
                false
            };
            (js, css)
        }
        None => (false, false),
    };

    // Recheck (c)-(e) BEFORE publishing any ticket (§2.1 step 3)
    if !state.recheck_read(&owner).await {
        return fallback_not_found();
    }

    if !has_js {
        return with_no_store((StatusCode::OK, Json(json!({ "modules": [] }))).into_response());
    }

    let now_ms = state.now_ms();
    let ticket = match state.mint_ticket(&owner, now_ms) {
        Ok(t) => t,
        Err(e) => return map_error(e),
    };
    let script = format!("/api/v1/modules/a/{ticket}/module.js");
    let style = has_css.then(|| format!("/api/v1/modules/a/{ticket}/module.css"));
    with_no_store(
        (
            StatusCode::OK,
            Json(json!({
                "modules": [{
                    "id": "insights",
                    "script": script,
                    "style": style,
                }]
            })),
        )
            .into_response(),
    )
}

pub(crate) async fn module_asset(
    State(state): State<InsightsState>,
    Path((_ticket, file)): Path<(String, String)>,
    req: Request,
) -> Response {
    if req.method() != Method::GET {
        return fallback_not_found();
    }
    let Some(owner) = extract_owner(&req) else {
        return fallback_not_found();
    };
    if req.uri().query().is_some() {
        return fallback_not_found();
    }
    let content_type = match file.as_str() {
        "module.js" => "text/javascript; charset=utf-8",
        "module.css" => "text/css; charset=utf-8",
        _ => return fallback_not_found(),
    };
    let Some(dir) = &state.private_dir else {
        return fallback_not_found();
    };
    let Ok(bytes) = tokio::fs::read(dir.join(&file)).await else {
        return fallback_not_found();
    };

    // Recheck (c)-(e) after reading and before releasing bytes (§2.1 step 3)
    if !state.recheck_read(&owner).await {
        return fallback_not_found();
    }

    let mut resp = (StatusCode::OK, bytes).into_response();
    let headers = resp.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp
}

// ============================================================================
// 1–8, 16 — Read endpoints
// ============================================================================

pub(crate) async fn get_sources(State(state): State<InsightsState>, req: Request) -> Response {
    if req.method() != Method::GET {
        return fallback_not_found();
    }
    let Some(owner) = extract_owner(&req) else {
        return fallback_not_found();
    };
    if let Err(resp) = parse_query_strict(req.uri().query(), &[]) {
        return resp;
    }
    let now_ms = state.now_ms();
    let res = tokio::time::timeout(INSIGHTS_TIMEOUT, state.db.get_sources(now_ms)).await;
    finish_read(&state, &owner, res).await
}

pub(crate) async fn get_today(State(state): State<InsightsState>, req: Request) -> Response {
    if req.method() != Method::GET {
        return fallback_not_found();
    }
    let Some(owner) = extract_owner(&req) else {
        return fallback_not_found();
    };
    if let Err(resp) = parse_query_strict(req.uri().query(), &[]) {
        return resp;
    }
    let now_ms = state.now_ms();
    let res = tokio::time::timeout(INSIGHTS_TIMEOUT, state.db.get_today(now_ms)).await;
    finish_read(&state, &owner, res).await
}

pub(crate) async fn get_activity(State(state): State<InsightsState>, req: Request) -> Response {
    if req.method() != Method::GET {
        return fallback_not_found();
    }
    let Some(owner) = extract_owner(&req) else {
        return fallback_not_found();
    };
    let q = match parse_query_strict(req.uri().query(), &["range", "repo"]) {
        Ok(q) => q,
        Err(resp) => return resp,
    };
    let range = q.get("range").map(String::as_str).unwrap_or("30d");
    if !matches!(range, "7d" | "mtd" | "30d" | "90d") {
        return bad_request(Some("range"), "range must be one of 7d, mtd, 30d, 90d");
    }
    let repo = q.get("repo").map(String::as_str);
    if repo == Some("") {
        return bad_request(Some("repo"), "repo must not be empty");
    }
    let now_ms = state.now_ms();
    let res =
        tokio::time::timeout(INSIGHTS_TIMEOUT, state.db.get_activity(now_ms, range, repo)).await;
    finish_read(&state, &owner, res).await
}

pub(crate) async fn get_activity_day(State(state): State<InsightsState>, req: Request) -> Response {
    if req.method() != Method::GET {
        return fallback_not_found();
    }
    let Some(owner) = extract_owner(&req) else {
        return fallback_not_found();
    };
    let q = match parse_query_strict(req.uri().query(), &["day", "repo"]) {
        Ok(q) => q,
        Err(resp) => return resp,
    };
    let Some(day_str) = q.get("day") else {
        return bad_request(Some("day"), "day is required");
    };
    let day = match Day::parse(day_str) {
        Ok(d) => d,
        Err(msg) => return bad_request(Some("day"), msg),
    };
    let repo = q.get("repo").map(String::as_str);
    if repo == Some("") {
        return bad_request(Some("repo"), "repo must not be empty");
    }
    let now_ms = state.now_ms();
    let res = tokio::time::timeout(
        INSIGHTS_TIMEOUT,
        state.db.get_activity_day(now_ms, day, repo),
    )
    .await;
    finish_read(&state, &owner, res).await
}

pub(crate) async fn get_activity_repo(
    State(state): State<InsightsState>,
    req: Request,
) -> Response {
    if req.method() != Method::GET {
        return fallback_not_found();
    }
    let Some(owner) = extract_owner(&req) else {
        return fallback_not_found();
    };
    let q = match parse_query_strict(req.uri().query(), &["repo", "range"]) {
        Ok(q) => q,
        Err(resp) => return resp,
    };
    let Some(repo) = q.get("repo").map(String::as_str) else {
        return bad_request(Some("repo"), "repo is required");
    };
    if repo.is_empty() {
        return bad_request(Some("repo"), "repo must not be empty");
    }
    let range = q.get("range").map(String::as_str).unwrap_or("30d");
    if !matches!(range, "7d" | "mtd" | "30d" | "90d") {
        return bad_request(Some("range"), "range must be one of 7d, mtd, 30d, 90d");
    }
    let now_ms = state.now_ms();
    let res = tokio::time::timeout(
        INSIGHTS_TIMEOUT,
        state.db.get_activity_repo(now_ms, repo, range),
    )
    .await;
    finish_read(&state, &owner, res).await
}

pub(crate) async fn get_spending_work(
    State(state): State<InsightsState>,
    req: Request,
) -> Response {
    if req.method() != Method::GET {
        return fallback_not_found();
    }
    let Some(owner) = extract_owner(&req) else {
        return fallback_not_found();
    };
    let q = match parse_query_strict(req.uri().query(), &["range", "fixed"]) {
        Ok(q) => q,
        Err(resp) => return resp,
    };
    let range = q.get("range").map(String::as_str).unwrap_or("mtd");
    if !matches!(range, "mtd" | "7d" | "30d" | "90d") {
        return bad_request(Some("range"), "range must be one of mtd, 7d, 30d, 90d");
    }
    let include_fixed = match q.get("fixed").map(String::as_str) {
        None | Some("1") => true,
        Some("0") => false,
        Some(_) => return bad_request(Some("fixed"), "fixed must be 0 or 1"),
    };
    let now_ms = state.now_ms();
    let res = tokio::time::timeout(
        INSIGHTS_TIMEOUT,
        state.db.get_spending_work(now_ms, range, include_fixed),
    )
    .await;
    finish_read(&state, &owner, res).await
}

pub(crate) async fn get_spending_personal(
    State(state): State<InsightsState>,
    req: Request,
) -> Response {
    if req.method() != Method::GET {
        return fallback_not_found();
    }
    let Some(owner) = extract_owner(&req) else {
        return fallback_not_found();
    };
    let q = match parse_query_strict(req.uri().query(), &["month"]) {
        Ok(q) => q,
        Err(resp) => return resp,
    };
    let month = match q.get("month") {
        None => None,
        Some(s) => match Month::parse(s) {
            Ok(m) => Some(m),
            Err(msg) => return bad_request(Some("month"), msg),
        },
    };
    let now_ms = state.now_ms();
    let res = tokio::time::timeout(
        INSIGHTS_TIMEOUT,
        state.db.get_spending_personal(now_ms, month),
    )
    .await;
    finish_read(&state, &owner, res).await
}

pub(crate) async fn get_rule_preview(State(state): State<InsightsState>, req: Request) -> Response {
    if req.method() != Method::GET {
        return fallback_not_found();
    }
    let Some(owner) = extract_owner(&req) else {
        return fallback_not_found();
    };
    let q = match parse_query_strict(req.uri().query(), &["transaction_id", "category"]) {
        Ok(q) => q,
        Err(resp) => return resp,
    };
    let Some(tx_str) = q.get("transaction_id") else {
        return bad_request(Some("transaction_id"), "transaction_id is required");
    };
    let tx_id: i64 = match tx_str.parse() {
        Ok(id) if id > 0 => id,
        _ => {
            return bad_request(
                Some("transaction_id"),
                "transaction_id must be a positive integer",
            );
        }
    };
    let Some(category) = q.get("category") else {
        return bad_request(Some("category"), "category is required");
    };
    if category.is_empty() {
        return bad_request(Some("category"), "category must not be empty");
    }
    let now_ms = state.now_ms();
    let res = tokio::time::timeout(
        INSIGHTS_TIMEOUT,
        state.db.preview_rule(now_ms, tx_id, category),
    )
    .await;
    finish_read(&state, &owner, res).await
}

pub(crate) async fn get_wealth(State(state): State<InsightsState>, req: Request) -> Response {
    if req.method() != Method::GET {
        return fallback_not_found();
    }
    let Some(owner) = extract_owner(&req) else {
        return fallback_not_found();
    };
    let q = match parse_query_strict(req.uri().query(), &["range", "ccy", "scope"]) {
        Ok(q) => q,
        Err(resp) => return resp,
    };
    let range = q.get("range").map(String::as_str).unwrap_or("12m");
    if !matches!(range, "7d" | "30d" | "90d" | "12m") {
        return bad_request(Some("range"), "range must be one of 7d, 30d, 90d, 12m");
    }
    let ccy = match q.get("ccy").map(String::as_str) {
        None | Some("SGD") => WealthCcy::Sgd,
        Some("USD") => WealthCcy::Usd,
        Some(_) => return bad_request(Some("ccy"), "ccy must be SGD or USD"),
    };
    let scope = match q.get("scope").map(String::as_str) {
        None | Some("all") => WealthScope::All,
        Some("liquid") => WealthScope::Liquid,
        Some(_) => return bad_request(Some("scope"), "scope must be all or liquid"),
    };
    let now_ms = state.now_ms();
    let res = tokio::time::timeout(
        INSIGHTS_TIMEOUT,
        state.db.get_wealth(now_ms, range, ccy, scope),
    )
    .await;
    finish_read(&state, &owner, res).await
}

// ============================================================================
// 9–15, 17–18 — Write endpoints
// ============================================================================

pub(crate) async fn post_transaction(State(state): State<InsightsState>, req: Request) -> Response {
    if req.method() != Method::POST {
        return fallback_not_found();
    }
    let Some(owner) = extract_owner(&req) else {
        return fallback_not_found();
    };
    if let Err(resp) = parse_query_strict(req.uri().query(), &[]) {
        return resp;
    }
    let body: CreateTransactionRequest = match read_json_body(req).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let now_ms = state.now_ms();
    let gate = state.make_commit_gate(&owner);
    let res = tokio::time::timeout(
        INSIGHTS_TIMEOUT,
        state.db.create_transaction(now_ms, body, gate),
    )
    .await;
    match res {
        Ok(Ok((created, payload))) => {
            let status = if created {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            with_no_store((status, Json(payload)).into_response())
        }
        Ok(Err(e)) => map_error(e),
        Err(_) => map_error(InsightsError::Unavailable("request timed out".to_owned())),
    }
}

pub(crate) async fn patch_transaction(
    State(state): State<InsightsState>,
    Path(id_str): Path<String>,
    req: Request,
) -> Response {
    if req.method() != Method::PATCH {
        return fallback_not_found();
    }
    let Some(owner) = extract_owner(&req) else {
        return fallback_not_found();
    };
    if let Err(resp) = parse_query_strict(req.uri().query(), &[]) {
        return resp;
    }
    let Ok(id) = id_str.parse::<i64>() else {
        return bad_request(Some("id"), "invalid transaction id");
    };
    let body: PatchTransactionRequest = match read_json_body(req).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let now_ms = state.now_ms();
    let gate = state.make_commit_gate(&owner);
    let res = tokio::time::timeout(
        INSIGHTS_TIMEOUT,
        state.db.patch_transaction(now_ms, id, body, gate),
    )
    .await;
    finish_write(StatusCode::OK, res)
}

pub(crate) async fn post_transaction_category(
    State(state): State<InsightsState>,
    Path(id_str): Path<String>,
    req: Request,
) -> Response {
    if req.method() != Method::POST {
        return fallback_not_found();
    }
    let Some(owner) = extract_owner(&req) else {
        return fallback_not_found();
    };
    if let Err(resp) = parse_query_strict(req.uri().query(), &[]) {
        return resp;
    }
    let Ok(id) = id_str.parse::<i64>() else {
        return bad_request(Some("id"), "invalid transaction id");
    };
    let body: SetCategoryRequest = match read_json_body(req).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let now_ms = state.now_ms();
    let gate = state.make_commit_gate(&owner);
    let res = tokio::time::timeout(
        INSIGHTS_TIMEOUT,
        state.db.set_transaction_category(now_ms, id, body, gate),
    )
    .await;
    finish_write(StatusCode::OK, res)
}

pub(crate) async fn post_transaction_duplicate(
    State(state): State<InsightsState>,
    Path(id_str): Path<String>,
    req: Request,
) -> Response {
    if req.method() != Method::POST {
        return fallback_not_found();
    }
    let Some(owner) = extract_owner(&req) else {
        return fallback_not_found();
    };
    if let Err(resp) = parse_query_strict(req.uri().query(), &[]) {
        return resp;
    }
    let Ok(id) = id_str.parse::<i64>() else {
        return bad_request(Some("id"), "invalid transaction id");
    };
    let body: ResolveDuplicateRequest = match read_json_body(req).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let now_ms = state.now_ms();
    let gate = state.make_commit_gate(&owner);
    let res = tokio::time::timeout(
        INSIGHTS_TIMEOUT,
        state.db.resolve_duplicate(now_ms, id, body, gate),
    )
    .await;
    finish_write(StatusCode::OK, res)
}

pub(crate) async fn put_subscription(
    State(state): State<InsightsState>,
    Path(merchant_key_raw): Path<String>,
    req: Request,
) -> Response {
    if req.method() != Method::PUT {
        return fallback_not_found();
    }
    let Some(owner) = extract_owner(&req) else {
        return fallback_not_found();
    };
    let q = match parse_query_strict(req.uri().query(), &["month"]) {
        Ok(q) => q,
        Err(resp) => return resp,
    };
    let Some(month_str) = q.get("month") else {
        return bad_request(Some("month"), "month is required");
    };
    let month = match Month::parse(month_str) {
        Ok(m) => m,
        Err(msg) => return bad_request(Some("month"), msg),
    };
    let body: PutSubscriptionRequest = match read_json_body(req).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let now_ms = state.now_ms();
    let gate = state.make_commit_gate(&owner);
    let res = tokio::time::timeout(
        INSIGHTS_TIMEOUT,
        state
            .db
            .put_subscription(now_ms, &merchant_key_raw, month, body, gate),
    )
    .await;
    finish_write(StatusCode::OK, res)
}

fn validate_import_common(q: &BTreeMap<String, String>) -> Result<ImportPreviewParams, Response> {
    let Some(account) = q.get("account") else {
        return Err(bad_request(Some("account"), "account is required"));
    };
    if account.is_empty()
        || account.len() > 40
        || !account
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(map_error(InsightsError::Invalid {
            field: Some("account".to_owned()),
            message: "account alias must be 1–40 characters of [a-z0-9-]".to_owned(),
        }));
    }
    let Some(name) = q.get("name") else {
        return Err(bad_request(Some("name"), "name is required"));
    };
    if name.is_empty() || name.chars().count() > 120 || name.chars().any(char::is_control) {
        return Err(map_error(InsightsError::Invalid {
            field: Some("name".to_owned()),
            message: "file name must be 1–120 characters with no control characters".to_owned(),
        }));
    }
    let period = match (q.get("period_from"), q.get("period_to")) {
        (None, None) => None,
        (Some(pf_s), Some(pt_s)) => {
            let pf = Day::parse(pf_s).map_err(|m| bad_request(Some("period_from"), m))?;
            let pt = Day::parse(pt_s).map_err(|m| bad_request(Some("period_to"), m))?;
            if pt < pf {
                return Err(bad_request(
                    Some("period_to"),
                    "period_to must be on or after period_from",
                ));
            }
            Some((pf, pt))
        }
        _ => {
            return Err(bad_request(
                Some("period_from"),
                "period_from and period_to must both be present or both absent",
            ));
        }
    };
    Ok(ImportPreviewParams {
        account: account.clone(),
        name: name.clone(),
        period,
    })
}

pub(crate) async fn post_import_preview(
    State(state): State<InsightsState>,
    req: Request,
) -> Response {
    if req.method() != Method::POST {
        return fallback_not_found();
    }
    let Some(owner) = extract_owner(&req) else {
        return fallback_not_found();
    };
    let q = match parse_query_strict(
        req.uri().query(),
        &["account", "name", "period_from", "period_to"],
    ) {
        Ok(q) => q,
        Err(resp) => return resp,
    };
    let params = match validate_import_common(&q) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = check_content_type(&req, "text/csv") {
        return resp;
    }
    let bytes = match read_bounded_body(req, MAX_CSV_BYTES).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let now_ms = state.now_ms();
    let res = tokio::time::timeout(
        INSIGHTS_TIMEOUT,
        state.db.preview_import(now_ms, params, bytes),
    )
    .await;
    finish_read(&state, &owner, res).await
}

pub(crate) async fn post_import_commit(
    State(state): State<InsightsState>,
    req: Request,
) -> Response {
    if req.method() != Method::POST {
        return fallback_not_found();
    }
    let Some(owner) = extract_owner(&req) else {
        return fallback_not_found();
    };
    let q = match parse_query_strict(
        req.uri().query(),
        &[
            "account",
            "name",
            "period_from",
            "period_to",
            "sha256",
            "preview",
        ],
    ) {
        Ok(q) => q,
        Err(resp) => return resp,
    };
    let common = match validate_import_common(&q) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let Some(sha256) = q.get("sha256") else {
        return bad_request(Some("sha256"), "sha256 is required");
    };
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return bad_request(Some("sha256"), "sha256 must be 64 hex characters");
    }
    let Some(preview) = q.get("preview") else {
        return bad_request(Some("preview"), "preview is required");
    };
    if preview.len() != 64 || !preview.bytes().all(|b| b.is_ascii_hexdigit()) {
        return bad_request(Some("preview"), "preview must be 64 hex characters");
    }
    if let Err(resp) = check_content_type(&req, "text/csv") {
        return resp;
    }
    let bytes = match read_bounded_body(req, MAX_CSV_BYTES).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let params = ImportCommitParams {
        account: common.account,
        name: common.name,
        period: common.period,
        sha256: sha256.to_ascii_lowercase(),
        preview: preview.to_ascii_lowercase(),
    };
    let now_ms = state.now_ms();
    let gate = state.make_commit_gate(&owner);
    let res = tokio::time::timeout(
        INSIGHTS_TIMEOUT,
        state.db.commit_import(now_ms, params, bytes, gate),
    )
    .await;
    finish_write(StatusCode::CREATED, res)
}

pub(crate) async fn post_wealth_balance(
    State(state): State<InsightsState>,
    req: Request,
) -> Response {
    if req.method() != Method::POST {
        return fallback_not_found();
    }
    let Some(owner) = extract_owner(&req) else {
        return fallback_not_found();
    };
    if let Err(resp) = parse_query_strict(req.uri().query(), &[]) {
        return resp;
    }
    let body: PostManualBalanceRequest = match read_json_body(req).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let now_ms = state.now_ms();
    let gate = state.make_commit_gate(&owner);
    let res = tokio::time::timeout(
        INSIGHTS_TIMEOUT,
        state.db.set_manual_balance(now_ms, body, gate),
    )
    .await;
    finish_write(StatusCode::OK, res)
}

pub(crate) async fn post_wealth_price(
    State(state): State<InsightsState>,
    req: Request,
) -> Response {
    if req.method() != Method::POST {
        return fallback_not_found();
    }
    let Some(owner) = extract_owner(&req) else {
        return fallback_not_found();
    };
    if let Err(resp) = parse_query_strict(req.uri().query(), &[]) {
        return resp;
    }
    let body: PostManualPriceRequest = match read_json_body(req).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let now_ms = state.now_ms();
    let gate = state.make_commit_gate(&owner);
    let res = tokio::time::timeout(
        INSIGHTS_TIMEOUT,
        state.db.set_manual_price(now_ms, body, gate),
    )
    .await;
    finish_write(StatusCode::OK, res)
}
