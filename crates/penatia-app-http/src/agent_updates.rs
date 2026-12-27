//! HTTP handlers and service trait for signed agent releases and fleet update
//! rollout management (`/api/v1/agent-releases*`, `/api/v1/agent-updates*`).

use std::fmt;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use http_body_util::BodyExt;
use penatia_core::model::{Principal, UnixMillis};
use penatia_wire::release::{
    KeyId, MAX_ARTIFACT_SIZE, Manifest, Policy, ReleaseError, SignedRelease, Stage, Target,
    decode_signature_hex, verify_artifact,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json_, json};
use tokio::sync::Semaphore;

use crate::{App, authenticate_principal, is_global_user_admin, now};

/// Maximum time metadata operations may wait on the service.
pub const UPDATES_TIMEOUT: Duration = Duration::from_secs(4);
/// Maximum time a verified upload persistence call may take.
pub const UPDATES_PUBLISH_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum time streaming an upload body may take.
pub const UPLOAD_BODY_TIMEOUT: Duration = Duration::from_secs(120);
/// Maximum time reading a small JSON mutation body may take.
pub const JSON_BODY_TIMEOUT: Duration = Duration::from_secs(15);
/// Best-effort timeout for denial/rejection audit logging.
pub const UPDATES_AUDIT_TIMEOUT: Duration = Duration::from_secs(1);
/// Maximum JSON request body size for PATCH / PUT routes.
const MAX_JSON_BODY_BYTES: usize = 16 * 1024;
/// Maximum release notes length in characters.
const MAX_NOTES_CHARS: usize = 2000;

enum BodyReadError {
    TooLarge,
    TimedOut,
    Stream,
}

async fn read_bounded_body(
    mut body: Body,
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>, BodyReadError> {
    let mut out = Vec::new();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let frame = match tokio::time::timeout_at(deadline, body.frame()).await {
            Ok(Some(Ok(frame))) => frame,
            Ok(Some(Err(_))) => return Err(BodyReadError::Stream),
            Ok(None) => return Ok(out),
            Err(_) => return Err(BodyReadError::TimedOut),
        };
        if let Ok(data) = frame.into_data() {
            if out.len().saturating_add(data.len()) > max_bytes {
                return Err(BodyReadError::TooLarge);
            }
            out.extend_from_slice(&data);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ReleaseDto {
    pub id: String,
    pub version: String,
    pub platform: String,
    pub size: u32,
    pub sha256: String,
    pub manifest: String,
    pub signature: String,
    pub key_id: String,
    pub state: String,
    pub notes: String,
    pub created_at: UnixMillis,
    pub created_by: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ReleasesView {
    pub releases: Vec<ReleaseDto>,
    pub key_ids: Vec<String>,
    pub targets: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ComputerUpdateDto {
    pub enrollment: String,
    pub instance: String,
    pub device_id: Option<i64>,
    pub name: String,
    pub version: Option<String>,
    pub platform: Option<String>,
    pub key_ids: Vec<String>,
    pub mode: Option<String>,
    pub policy: String,
    pub state: Option<String>,
    pub subject: Option<String>,
    pub code: Option<String>,
    pub offered_version: Option<String>,
    pub eligible_version: Option<String>,
    pub last_check_at: Option<UnixMillis>,
    pub changed_at: Option<UnixMillis>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UpdateEventDto {
    pub seq: String,
    pub at: UnixMillis,
    pub principal: String,
    pub op: String,
    pub release_id: Option<String>,
    pub enrollment: Option<String>,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateServiceError {
    NotFound(String),
    Conflict(String),
    Invalid(String),
    Unprocessable { code: &'static str, message: String },
    Busy(String),
    Unavailable,
}

/// Async agent-updates boundary injected into [`App`].
pub trait AgentUpdatesService: Send + Sync {
    /// Synchronously verify a manifest signature against the gateway's active
    /// release keys before buffering an upload body.
    fn verify_manifest(&self, signed: &SignedRelease) -> Result<KeyId, ReleaseError>;

    /// Per-instance semaphore bounding concurrent binary uploads.
    fn upload_semaphore(&self) -> Arc<Semaphore>;

    fn releases(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<ReleasesView, UpdateServiceError>> + Send + '_>>;

    fn publish(
        &self,
        signed: SignedRelease,
        bytes: Vec<u8>,
        key_id: KeyId,
        notes: String,
        actor: Principal,
    ) -> Pin<Box<dyn Future<Output = Result<ReleaseDto, UpdateServiceError>> + Send + '_>>;

    fn patch(
        &self,
        id: i64,
        expected_state: Stage,
        new_state: Option<Stage>,
        new_notes: Option<String>,
        actor: Principal,
    ) -> Pin<Box<dyn Future<Output = Result<ReleaseDto, UpdateServiceError>> + Send + '_>>;

    fn delete(
        &self,
        id: i64,
        actor: Principal,
    ) -> Pin<Box<dyn Future<Output = Result<(), UpdateServiceError>> + Send + '_>>;

    fn fleet(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<ComputerUpdateDto>, UpdateServiceError>> + Send + '_>>;

    fn policy(
        &self,
        enrollment: String,
        expected_policy: Policy,
        new_policy: Policy,
        actor: Principal,
    ) -> Pin<Box<dyn Future<Output = Result<ComputerUpdateDto, UpdateServiceError>> + Send + '_>>;

    fn audit(
        &self,
        limit: u32,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<UpdateEventDto>, UpdateServiceError>> + Send + '_>>;

    fn log_denial(
        &self,
        principal: Principal,
        op: &'static str,
    ) -> Pin<Box<dyn Future<Output = Result<(), UpdateServiceError>> + Send + '_>>;

    fn log_rejection(
        &self,
        principal: Principal,
        code: &'static str,
    ) -> Pin<Box<dyn Future<Output = Result<(), UpdateServiceError>> + Send + '_>>;
}

fn json_no_store(status: StatusCode, body: Json_) -> Response {
    let mut response = (status, axum::Json(body)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn api_error(status: StatusCode, code: &str, message: impl fmt::Display) -> Response {
    json_no_store(
        status,
        json!({
            "error": message.to_string(),
            "code": code,
        }),
    )
}

fn map_service_error(err: UpdateServiceError) -> Response {
    match err {
        UpdateServiceError::NotFound(msg) => api_error(StatusCode::NOT_FOUND, "not_found", msg),
        UpdateServiceError::Conflict(msg) => api_error(StatusCode::CONFLICT, "conflict", msg),
        UpdateServiceError::Invalid(msg) => api_error(StatusCode::BAD_REQUEST, "bad_request", msg),
        UpdateServiceError::Unprocessable { code, message } => {
            api_error(StatusCode::UNPROCESSABLE_ENTITY, code, message)
        }
        UpdateServiceError::Busy(msg) => api_error(StatusCode::SERVICE_UNAVAILABLE, "busy", msg),
        UpdateServiceError::Unavailable => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "agent update storage is unavailable",
        ),
    }
}

async fn record_denial(app: &App, principal: Principal, op: &'static str) {
    let Some(service) = app.updates.as_ref() else {
        return;
    };
    let _ = tokio::time::timeout(UPDATES_AUDIT_TIMEOUT, service.log_denial(principal, op)).await;
}

async fn record_rejection(
    service: &Arc<dyn AgentUpdatesService>,
    principal: Principal,
    code: &'static str,
) {
    let _ = tokio::time::timeout(
        UPDATES_AUDIT_TIMEOUT,
        service.log_rejection(principal, code),
    )
    .await;
}

async fn require_global_admin(
    app: &App,
    headers: &HeaderMap,
    denial_op: Option<&'static str>,
) -> Result<(Principal, Arc<dyn AgentUpdatesService>), Response> {
    let Some(principal) = authenticate_principal(app, headers) else {
        return Err(api_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "a bearer token is required",
        ));
    };
    let allowed = {
        let Ok(core) = app.core.lock() else {
            return Err(api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "the core is unavailable",
            ));
        };
        is_global_user_admin(&core, &principal, now())
    };
    if !allowed {
        if let Some(op) = denial_op {
            record_denial(app, principal, op).await;
        }
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "global user admin access required",
        ));
    }
    let Some(service) = app.updates.clone() else {
        return Err(api_error(
            StatusCode::NOT_FOUND,
            "disabled",
            "agent updates are not enabled on this gateway",
        ));
    };
    Ok((principal, service))
}

fn recheck_global_admin(app: &App, principal: &Principal) -> Result<bool, Response> {
    let Ok(core) = app.core.lock() else {
        return Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "the core is unavailable",
        ));
    };
    Ok(is_global_user_admin(&core, principal, now()))
}

fn is_media_type(headers: &HeaderMap, expected: &str) -> bool {
    let Some(raw) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let media = raw.split(';').next().unwrap_or("").trim();
    media.eq_ignore_ascii_case(expected)
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Result<&'a str, &'static str> {
    let mut values = headers.get_all(name).iter();
    let first = values.next().ok_or("missing required header")?;
    if values.next().is_some() {
        return Err("duplicate header");
    }
    first.to_str().map_err(|_| "header must be ASCII")
}

fn parse_positive_i64(raw: &str) -> Result<i64, Response> {
    if raw.is_empty()
        || raw.len() > 19
        || !raw.bytes().all(|b| b.is_ascii_digit())
        || (raw.len() > 1 && raw.starts_with('0'))
    {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_id",
            "release id must be a positive decimal integer",
        ));
    }
    let id: i64 = raw.parse().map_err(|_| {
        api_error(
            StatusCode::BAD_REQUEST,
            "invalid_id",
            "release id must be a positive decimal integer",
        )
    })?;
    if id <= 0 {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_id",
            "release id must be positive",
        ));
    }
    Ok(id)
}

fn parse_audit_limit(query: Option<&str>) -> Result<u32, &'static str> {
    let Some(query) = query else {
        return Ok(50);
    };
    if query.is_empty() {
        return Err("invalid query parameter");
    }
    let Some((key, value)) = query.split_once('=') else {
        return Err("invalid query parameter");
    };
    if key != "limit" || value.contains('&') {
        return Err("only the `limit` query parameter is accepted");
    }
    if value.is_empty()
        || (value.len() > 1 && value.starts_with('0'))
        || !value.bytes().all(|b| b.is_ascii_digit())
    {
        return Err("`limit` must be a decimal integer between 1 and 200");
    }
    let parsed: u32 = value
        .parse()
        .map_err(|_| "`limit` must be a decimal integer between 1 and 200")?;
    if !(1..=200).contains(&parsed) {
        return Err("`limit` must be between 1 and 200");
    }
    Ok(parsed)
}

/// `GET /api/v1/agent-releases`
pub(crate) async fn get_releases(State(app): State<App>, headers: HeaderMap, uri: Uri) -> Response {
    let (_, service) = match require_global_admin(&app, &headers, None).await {
        Ok(ok) => ok,
        Err(resp) => return resp,
    };
    if uri.query().is_some() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "unexpected query parameters",
        );
    }
    match tokio::time::timeout(UPDATES_TIMEOUT, service.releases()).await {
        Ok(Ok(view)) => json_no_store(StatusCode::OK, json!(view)),
        Ok(Err(err)) => map_service_error(err),
        Err(_) => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "agent update storage timed out",
        ),
    }
}

/// `POST /api/v1/agent-releases`
pub(crate) async fn post_release(
    State(app): State<App>,
    headers: HeaderMap,
    uri: Uri,
    body: Body,
) -> Response {
    let (principal, service) = match require_global_admin(&app, &headers, Some("publish")).await {
        Ok(ok) => ok,
        Err(resp) => return resp,
    };
    if uri.query().is_some() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "unexpected query parameters",
        );
    }
    if !is_media_type(&headers, "application/octet-stream") {
        record_rejection(&service, principal, "unsupported_media_type").await;
        return api_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "Content-Type must be application/octet-stream",
        );
    }
    if headers.contains_key(header::CONTENT_ENCODING) {
        record_rejection(&service, principal, "unsupported_encoding").await;
        return api_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_encoding",
            "Content-Encoding is not permitted on release uploads",
        );
    }

    let manifest_hdr = match single_header(&headers, "x-penatia-manifest") {
        Ok(v) => v,
        Err(msg) => {
            record_rejection(&service, principal, "invalid_headers").await;
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_headers",
                format!("X-Penatia-Manifest: {msg}"),
            );
        }
    };
    let sig_hdr = match single_header(&headers, "x-penatia-signature") {
        Ok(v) => v,
        Err(msg) => {
            record_rejection(&service, principal, "invalid_headers").await;
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_headers",
                format!("X-Penatia-Signature: {msg}"),
            );
        }
    };

    let manifest = match Manifest::decode(manifest_hdr) {
        Ok(m) => m,
        Err(err) => {
            let code = match err {
                ReleaseError::InvalidTarget => "invalid_target",
                ReleaseError::InvalidSize => "invalid_size",
                _ => "invalid_manifest",
            };
            record_rejection(&service, principal, code).await;
            return api_error(StatusCode::UNPROCESSABLE_ENTITY, code, err);
        }
    };
    let signature = match decode_signature_hex(sig_hdr) {
        Ok(s) => s,
        Err(err) => {
            record_rejection(&service, principal, "invalid_signature").await;
            return api_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_signature", err);
        }
    };
    let signed = SignedRelease {
        manifest,
        signature,
    };

    // Verify signature against configured gateway keys BEFORE buffering any upload bytes.
    let key_id = match service.verify_manifest(&signed) {
        Ok(id) => id,
        Err(err) => {
            record_rejection(&service, principal, "untrusted_signature").await;
            return api_error(StatusCode::UNPROCESSABLE_ENTITY, "untrusted_signature", err);
        }
    };

    // Early Content-Length enforcement when present.
    if let Some(cl_val) = headers.get(header::CONTENT_LENGTH) {
        let Ok(cl_str) = cl_val.to_str() else {
            return api_error(
                StatusCode::BAD_REQUEST,
                "bad_request",
                "invalid Content-Length header",
            );
        };
        let Ok(cl) = cl_str.trim().parse::<u64>() else {
            return api_error(
                StatusCode::BAD_REQUEST,
                "bad_request",
                "invalid Content-Length header",
            );
        };
        if cl > u64::from(MAX_ARTIFACT_SIZE) {
            record_rejection(&service, principal, "payload_too_large").await;
            return api_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "artifact exceeds maximum size of 32 MiB",
            );
        }
        if cl != u64::from(signed.manifest.size) {
            record_rejection(&service, principal, "size_mismatch").await;
            return api_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "size_mismatch",
                "Content-Length does not match manifest size",
            );
        }
    }

    // Bound concurrent uploads before buffering into memory. Keep the permit
    // alive through both body streaming AND off-thread verification so a
    // cancelled request cannot release the permit while hashing is running.
    let sem = service.upload_semaphore();
    let Ok(permit) = sem.try_acquire_owned() else {
        record_rejection(&service, principal, "upload_busy").await;
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "busy",
            "another release upload is already in progress",
        );
    };

    let bytes = match read_bounded_body(body, MAX_ARTIFACT_SIZE as usize, UPLOAD_BODY_TIMEOUT).await
    {
        Ok(buf) => buf,
        Err(BodyReadError::TooLarge) => {
            record_rejection(&service, principal, "payload_too_large").await;
            return api_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "artifact exceeds maximum size of 32 MiB",
            );
        }
        Err(BodyReadError::TimedOut) => {
            record_rejection(&service, principal, "upload_timeout").await;
            return api_error(
                StatusCode::REQUEST_TIMEOUT,
                "upload_timeout",
                "upload body timed out",
            );
        }
        Err(BodyReadError::Stream) => {
            record_rejection(&service, principal, "upload_aborted").await;
            return api_error(
                StatusCode::BAD_REQUEST,
                "upload_aborted",
                "upload body stream terminated unexpectedly",
            );
        }
    };

    // Recheck global admin authorization after awaiting the slow upload body.
    match recheck_global_admin(&app, &principal) {
        Ok(true) => {}
        Ok(false) => {
            record_denial(&app, principal, "publish").await;
            return api_error(
                StatusCode::FORBIDDEN,
                "forbidden",
                "global user admin access required",
            );
        }
        Err(resp) => return resp,
    }

    // Hash and inspect executable header off the async worker pool, holding the
    // upload concurrency permit inside the blocking task until work completes.
    let verify_manifest = signed.manifest.clone();
    let (bytes, verify_result, _permit) = match tokio::task::spawn_blocking(move || {
        let res = verify_artifact(&verify_manifest, &bytes);
        (bytes, res, permit)
    })
    .await
    {
        Ok(triple) => triple,
        Err(_) => {
            return api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "artifact verification worker failed",
            );
        }
    };
    if let Err(err) = verify_result {
        let code = match err {
            ReleaseError::SizeMismatch => "size_mismatch",
            ReleaseError::DigestMismatch => "digest_mismatch",
            ReleaseError::InvalidExecutableFormat => "invalid_executable_format",
            _ => "invalid_artifact",
        };
        record_rejection(&service, principal, code).await;
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, code, err);
    }

    match tokio::time::timeout(
        UPDATES_PUBLISH_TIMEOUT,
        service.publish(signed, bytes, key_id, String::new(), principal.clone()),
    )
    .await
    {
        Ok(Ok(release)) => json_no_store(StatusCode::CREATED, json!({ "release": release })),
        Ok(Err(err)) => {
            if matches!(err, UpdateServiceError::Conflict(_)) {
                record_rejection(&service, principal, "release_conflict").await;
            }
            map_service_error(err)
        }
        Err(_) => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "publishing release timed out",
        ),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchReleaseRequest {
    expected_state: String,
    state: Option<String>,
    notes: Option<String>,
}

/// `PATCH /api/v1/agent-releases/{id}`
pub(crate) async fn patch_release(
    State(app): State<App>,
    headers: HeaderMap,
    uri: Uri,
    Path(raw_id): Path<String>,
    body: Body,
) -> Response {
    let (principal, service) = match require_global_admin(&app, &headers, Some("state")).await {
        Ok(ok) => ok,
        Err(resp) => return resp,
    };
    if uri.query().is_some() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "unexpected query parameters",
        );
    }
    let id = match parse_positive_i64(&raw_id) {
        Ok(id) => id,
        Err(resp) => {
            record_rejection(&service, principal, "invalid_release_id").await;
            return resp;
        }
    };
    if !is_media_type(&headers, "application/json") {
        record_rejection(&service, principal, "unsupported_media_type").await;
        return api_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "Content-Type must be application/json",
        );
    }
    let raw = match read_bounded_body(body, MAX_JSON_BODY_BYTES, JSON_BODY_TIMEOUT).await {
        Ok(b) => b,
        Err(BodyReadError::TooLarge) => {
            record_rejection(&service, principal, "payload_too_large").await;
            return api_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "request body is too large",
            );
        }
        Err(BodyReadError::TimedOut) => {
            record_rejection(&service, principal, "body_timeout").await;
            return api_error(
                StatusCode::REQUEST_TIMEOUT,
                "body_timeout",
                "request body timed out",
            );
        }
        Err(BodyReadError::Stream) => {
            record_rejection(&service, principal, "bad_request").await;
            return api_error(
                StatusCode::BAD_REQUEST,
                "bad_request",
                "request body stream error",
            );
        }
    };
    match recheck_global_admin(&app, &principal) {
        Ok(true) => {}
        Ok(false) => {
            record_denial(&app, principal, "state").await;
            return api_error(
                StatusCode::FORBIDDEN,
                "forbidden",
                "global user admin access required",
            );
        }
        Err(resp) => return resp,
    }
    let req: PatchReleaseRequest = match serde_json::from_slice(&raw) {
        Ok(r) => r,
        Err(err) => {
            record_rejection(&service, principal, "invalid_json").await;
            return api_error(StatusCode::BAD_REQUEST, "bad_request", err);
        }
    };
    let expected_state: Stage = match req.expected_state.parse() {
        Ok(s) => s,
        Err(_) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "bad_request",
                "invalid `expected_state`",
            );
        }
    };
    let new_state: Option<Stage> = match req.state.as_deref() {
        Some(s) => match s.parse() {
            Ok(stage) => Some(stage),
            Err(_) => return api_error(StatusCode::BAD_REQUEST, "bad_request", "invalid `state`"),
        },
        None => None,
    };
    if new_state.is_none() && req.notes.is_none() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "at least one of `state` or `notes` must be specified",
        );
    }
    if let Some(ref notes) = req.notes
        && notes.chars().count() > MAX_NOTES_CHARS
    {
        return api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_notes",
            "notes must be at most 2000 characters",
        );
    }

    match tokio::time::timeout(
        UPDATES_TIMEOUT,
        service.patch(id, expected_state, new_state, req.notes, principal),
    )
    .await
    {
        Ok(Ok(release)) => json_no_store(StatusCode::OK, json!({ "release": release })),
        Ok(Err(err)) => map_service_error(err),
        Err(_) => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "updating release timed out",
        ),
    }
}

/// `DELETE /api/v1/agent-releases/{id}`
pub(crate) async fn delete_release(
    State(app): State<App>,
    headers: HeaderMap,
    uri: Uri,
    Path(raw_id): Path<String>,
) -> Response {
    let (principal, service) = match require_global_admin(&app, &headers, Some("delete")).await {
        Ok(ok) => ok,
        Err(resp) => return resp,
    };
    if uri.query().is_some() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "unexpected query parameters",
        );
    }
    let id = match parse_positive_i64(&raw_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match tokio::time::timeout(UPDATES_TIMEOUT, service.delete(id, principal)).await {
        Ok(Ok(())) => json_no_store(StatusCode::OK, json!({ "deleted": id.to_string() })),
        Ok(Err(err)) => map_service_error(err),
        Err(_) => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "deleting release timed out",
        ),
    }
}

/// `GET /api/v1/agent-updates`
pub(crate) async fn get_fleet(State(app): State<App>, headers: HeaderMap, uri: Uri) -> Response {
    let (_, service) = match require_global_admin(&app, &headers, None).await {
        Ok(ok) => ok,
        Err(resp) => return resp,
    };
    if uri.query().is_some() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "unexpected query parameters",
        );
    }
    match tokio::time::timeout(UPDATES_TIMEOUT, service.fleet()).await {
        Ok(Ok(computers)) => json_no_store(StatusCode::OK, json!({ "computers": computers })),
        Ok(Err(err)) => map_service_error(err),
        Err(_) => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "reading agent fleet timed out",
        ),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PutPolicyRequest {
    expected_policy: String,
    policy: String,
}

/// `PUT /api/v1/agent-updates/{enrollment}`
pub(crate) async fn put_policy(
    State(app): State<App>,
    headers: HeaderMap,
    uri: Uri,
    Path(enrollment): Path<String>,
    body: Body,
) -> Response {
    let (principal, service) = match require_global_admin(&app, &headers, Some("policy")).await {
        Ok(ok) => ok,
        Err(resp) => return resp,
    };
    if uri.query().is_some() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "unexpected query parameters",
        );
    }
    if !penatia_wire::is_hex(&enrollment, 32) {
        record_rejection(&service, principal, "invalid_enrollment").await;
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_enrollment",
            "enrollment must be 32 lowercase hex characters",
        );
    }
    if !is_media_type(&headers, "application/json") {
        record_rejection(&service, principal, "unsupported_media_type").await;
        return api_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "Content-Type must be application/json",
        );
    }
    let raw = match read_bounded_body(body, MAX_JSON_BODY_BYTES, JSON_BODY_TIMEOUT).await {
        Ok(b) => b,
        Err(BodyReadError::TooLarge) => {
            record_rejection(&service, principal, "payload_too_large").await;
            return api_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "request body is too large",
            );
        }
        Err(BodyReadError::TimedOut) => {
            record_rejection(&service, principal, "body_timeout").await;
            return api_error(
                StatusCode::REQUEST_TIMEOUT,
                "body_timeout",
                "request body timed out",
            );
        }
        Err(BodyReadError::Stream) => {
            record_rejection(&service, principal, "bad_request").await;
            return api_error(
                StatusCode::BAD_REQUEST,
                "bad_request",
                "request body stream error",
            );
        }
    };
    match recheck_global_admin(&app, &principal) {
        Ok(true) => {}
        Ok(false) => {
            record_denial(&app, principal, "policy").await;
            return api_error(
                StatusCode::FORBIDDEN,
                "forbidden",
                "global user admin access required",
            );
        }
        Err(resp) => return resp,
    }
    let req: PutPolicyRequest = match serde_json::from_slice(&raw) {
        Ok(r) => r,
        Err(err) => {
            record_rejection(&service, principal, "invalid_json").await;
            return api_error(StatusCode::BAD_REQUEST, "bad_request", err);
        }
    };
    let expected_policy: Policy = match req.expected_policy.parse() {
        Ok(p) => p,
        Err(_) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "bad_request",
                "invalid `expected_policy`",
            );
        }
    };
    let new_policy: Policy = match req.policy.parse() {
        Ok(p) => p,
        Err(_) => return api_error(StatusCode::BAD_REQUEST, "bad_request", "invalid `policy`"),
    };

    match tokio::time::timeout(
        UPDATES_TIMEOUT,
        service.policy(enrollment, expected_policy, new_policy, principal),
    )
    .await
    {
        Ok(Ok(computer)) => json_no_store(StatusCode::OK, json!({ "computer": computer })),
        Ok(Err(err)) => map_service_error(err),
        Err(_) => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "updating rollout policy timed out",
        ),
    }
}

/// `GET /api/v1/agent-updates/audit`
pub(crate) async fn get_audit(State(app): State<App>, headers: HeaderMap, uri: Uri) -> Response {
    let (_, service) = match require_global_admin(&app, &headers, Some("audit")).await {
        Ok(ok) => ok,
        Err(resp) => return resp,
    };
    let limit = match parse_audit_limit(uri.query()) {
        Ok(n) => n,
        Err(msg) => return api_error(StatusCode::BAD_REQUEST, "bad_request", msg),
    };
    match tokio::time::timeout(UPDATES_TIMEOUT, service.audit(limit)).await {
        Ok(Ok(events)) => json_no_store(StatusCode::OK, json!({ "events": events })),
        Ok(Err(err)) => map_service_error(err),
        Err(_) => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "reading agent update audit timed out",
        ),
    }
}

pub fn supported_targets() -> Vec<String> {
    Target::ALL.iter().map(ToString::to_string).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn read_bounded_body_enforces_timeout() {
        let (tx, rx) = tokio::sync::oneshot::channel::<bool>();
        let tx = Arc::new(std::sync::Mutex::new(Some(tx)));
        let tx_h = Arc::clone(&tx);
        let app = axum::Router::new().route(
            "/slow",
            axum::routing::post(move |body: Body| {
                let tx_h = Arc::clone(&tx_h);
                async move {
                    let res = read_bounded_body(body, 1024, Duration::from_millis(50)).await;
                    if let Some(sender) = tx_h.lock().unwrap().take() {
                        let _ = sender.send(matches!(res, Err(BodyReadError::TimedOut)));
                    }
                    StatusCode::REQUEST_TIMEOUT
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(
                b"POST /slow HTTP/1.1\r\nHost: localhost\r\nContent-Length: 64\r\n\r\npartial",
            )
            .await
            .unwrap();
        let timed_out = tokio::time::timeout(Duration::from_secs(2), rx)
            .await
            .unwrap()
            .unwrap();
        assert!(timed_out, "read_bounded_body must return TimedOut");
        srv.abort();
    }
}
