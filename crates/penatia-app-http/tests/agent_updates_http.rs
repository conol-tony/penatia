//! HTTP authorization, upload bounds/headers, and conflict/state-graph tests
//! for `/api/v1/agent-releases*` and `/api/v1/agent-updates*`.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use ed25519_dalek::SigningKey;
use http_body_util::BodyExt;
use penatia_app_http::{
    AgentUpdatesService, App, ComputerUpdateDto, ReleaseDto, ReleasesView, Tokens, UpdateEventDto,
    UpdateServiceError, router, supported_targets,
};
use penatia_core::Core;
use penatia_core::grants::Scope;
use penatia_core::model::{DeviceId, Principal, Privilege};
use penatia_wire::release::{
    KeyId, MAX_ARTIFACT_SIZE, Manifest, Policy, ReleaseError, ReleaseKeys, SignedRelease, Stage,
    Target, Version, verify_manifest,
};
use serde_json::{Value as Json_, json};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use tower::ServiceExt;

#[derive(Default)]
struct FakeState {
    next_id: i64,
    next_seq: i64,
    releases: HashMap<i64, ReleaseDto>,
    fleet: HashMap<String, ComputerUpdateDto>,
    events: Vec<UpdateEventDto>,
}

struct FakeUpdates {
    keys: ReleaseKeys,
    sem: Arc<Semaphore>,
    state: Mutex<FakeState>,
}

impl FakeUpdates {
    fn new(keys: ReleaseKeys, enrollment: &str) -> Arc<Self> {
        let mut st = FakeState {
            next_id: 1,
            next_seq: 1,
            ..Default::default()
        };
        st.fleet.insert(
            enrollment.to_owned(),
            ComputerUpdateDto {
                enrollment: enrollment.to_owned(),
                instance: format!("dev.conol.host@{enrollment}"),
                device_id: Some(1),
                name: "Test Host".to_owned(),
                version: Some("0.2.0".to_owned()),
                platform: Some("linux-x86_64".to_owned()),
                key_ids: keys.key_ids().into_iter().map(|k| k.to_string()).collect(),
                mode: Some("auto".to_owned()),
                policy: "auto".to_owned(),
                state: Some("idle".to_owned()),
                subject: None,
                code: None,
                offered_version: None,
                eligible_version: None,
                last_check_at: Some(1_700_000_000_000),
                changed_at: Some(1_700_000_000_000),
            },
        );
        Arc::new(Self {
            keys,
            sem: Arc::new(Semaphore::new(1)),
            state: Mutex::new(st),
        })
    }

    fn events(&self) -> Vec<UpdateEventDto> {
        self.state.lock().unwrap().events.clone()
    }
}

fn principal_str(p: &Principal) -> String {
    match p {
        Principal::User(id) => format!("user:{id}"),
        Principal::Agent(id) => format!("agent:{id}"),
        Principal::Integration(name) => format!("integration:{name}"),
    }
}

impl AgentUpdatesService for FakeUpdates {
    fn verify_manifest(&self, signed: &SignedRelease) -> Result<KeyId, ReleaseError> {
        verify_manifest(&self.keys, signed)
    }

    fn upload_semaphore(&self) -> Arc<Semaphore> {
        Arc::clone(&self.sem)
    }

    fn releases(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<ReleasesView, UpdateServiceError>> + Send + '_>> {
        Box::pin(async move {
            let st = self.state.lock().unwrap();
            let mut releases: Vec<_> = st.releases.values().cloned().collect();
            releases.sort_by(|a, b| b.id.cmp(&a.id));
            Ok(ReleasesView {
                releases,
                key_ids: self
                    .keys
                    .key_ids()
                    .into_iter()
                    .map(|k| k.to_string())
                    .collect(),
                targets: supported_targets(),
            })
        })
    }

    fn publish(
        &self,
        signed: SignedRelease,
        _bytes: Vec<u8>,
        key_id: KeyId,
        notes: String,
        actor: Principal,
    ) -> Pin<Box<dyn Future<Output = Result<ReleaseDto, UpdateServiceError>> + Send + '_>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            let version = signed.manifest.version.to_string();
            let platform = signed.manifest.target.to_string();
            if st
                .releases
                .values()
                .any(|r| r.version == version && r.platform == platform)
            {
                return Err(UpdateServiceError::Conflict("duplicate release".into()));
            }
            let id = st.next_id;
            st.next_id += 1;
            let dto = ReleaseDto {
                id: id.to_string(),
                version,
                platform,
                size: signed.manifest.size,
                sha256: hex::encode(signed.manifest.sha256),
                manifest: signed.manifest.encode(),
                signature: hex::encode(signed.signature),
                key_id: key_id.to_string(),
                state: "draft".to_owned(),
                notes,
                created_at: 1_700_000_000_000,
                created_by: principal_str(&actor),
            };
            st.releases.insert(id, dto.clone());
            Ok(dto)
        })
    }

    fn patch(
        &self,
        id: i64,
        expected_state: Stage,
        new_state: Option<Stage>,
        new_notes: Option<String>,
        _actor: Principal,
    ) -> Pin<Box<dyn Future<Output = Result<ReleaseDto, UpdateServiceError>> + Send + '_>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            let Some(rel) = st.releases.get_mut(&id) else {
                return Err(UpdateServiceError::NotFound("release not found".into()));
            };
            let current: Stage = rel.state.parse().unwrap();
            if current != expected_state {
                return Err(UpdateServiceError::Conflict("stale state".into()));
            }
            if let Some(next) = new_state {
                if next == current {
                    return Err(UpdateServiceError::Invalid("same state".into()));
                }
                if !current.can_transition_to(next) {
                    return Err(UpdateServiceError::Conflict("invalid transition".into()));
                }
                rel.state = next.as_str().to_owned();
            }
            if let Some(notes) = new_notes {
                rel.notes = notes;
            }
            Ok(rel.clone())
        })
    }

    fn delete(
        &self,
        id: i64,
        _actor: Principal,
    ) -> Pin<Box<dyn Future<Output = Result<(), UpdateServiceError>> + Send + '_>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            let Some(rel) = st.releases.get(&id) else {
                return Err(UpdateServiceError::NotFound("release not found".into()));
            };
            let stage: Stage = rel.state.parse().unwrap();
            if !stage.can_delete_artifact() {
                return Err(UpdateServiceError::Conflict(
                    "cannot delete live release".into(),
                ));
            }
            st.releases.remove(&id);
            Ok(())
        })
    }

    fn fleet(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<ComputerUpdateDto>, UpdateServiceError>> + Send + '_>>
    {
        Box::pin(async move {
            let st = self.state.lock().unwrap();
            Ok(st.fleet.values().cloned().collect())
        })
    }

    fn policy(
        &self,
        enrollment: String,
        expected_policy: Policy,
        new_policy: Policy,
        _actor: Principal,
    ) -> Pin<Box<dyn Future<Output = Result<ComputerUpdateDto, UpdateServiceError>> + Send + '_>>
    {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            let Some(row) = st.fleet.get_mut(&enrollment) else {
                return Err(UpdateServiceError::NotFound("enrollment not found".into()));
            };
            let cur: Policy = row.policy.parse().unwrap();
            if cur != expected_policy {
                return Err(UpdateServiceError::Conflict("stale policy".into()));
            }
            row.policy = new_policy.as_str().to_owned();
            Ok(row.clone())
        })
    }

    fn audit(
        &self,
        limit: u32,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<UpdateEventDto>, UpdateServiceError>> + Send + '_>>
    {
        Box::pin(async move {
            let st = self.state.lock().unwrap();
            Ok(st
                .events
                .iter()
                .rev()
                .take(limit as usize)
                .cloned()
                .collect())
        })
    }

    fn log_denial(
        &self,
        principal: Principal,
        op: &'static str,
    ) -> Pin<Box<dyn Future<Output = Result<(), UpdateServiceError>> + Send + '_>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            let seq = st.next_seq;
            st.next_seq += 1;
            st.events.push(UpdateEventDto {
                seq: seq.to_string(),
                at: 1_700_000_000_000,
                principal: principal_str(&principal),
                op: "denied".to_owned(),
                release_id: None,
                enrollment: None,
                detail: format!("op={op}"),
            });
            Ok(())
        })
    }

    fn log_rejection(
        &self,
        principal: Principal,
        code: &'static str,
    ) -> Pin<Box<dyn Future<Output = Result<(), UpdateServiceError>> + Send + '_>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            let seq = st.next_seq;
            st.next_seq += 1;
            st.events.push(UpdateEventDto {
                seq: seq.to_string(),
                at: 1_700_000_000_000,
                principal: principal_str(&principal),
                op: "rejected".to_owned(),
                release_id: None,
                enrollment: None,
                detail: format!("code={code}"),
            });
            Ok(())
        })
    }
}

fn elf_x86_64(len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len.max(64)];
    buf[0..4].copy_from_slice(b"\x7fELF");
    buf[4] = 2;
    buf[5] = 1;
    buf[6] = 1;
    buf[16..18].copy_from_slice(&3u16.to_le_bytes());
    buf[18..20].copy_from_slice(&62u16.to_le_bytes());
    buf
}

fn make_app(updates: Option<Arc<dyn AgentUpdatesService>>) -> App {
    let mut core = Core::in_memory();
    // Global user admin
    core.grants_mut()
        .grant(Principal::User(1), Scope::All, Privilege::Admin, None);
    // Global user viewer
    core.grants_mut()
        .grant(Principal::User(2), Scope::All, Privilege::View, None);
    // Scoped user admin (not global!)
    core.grants_mut().grant(
        Principal::User(3),
        Scope::Device(DeviceId(1)),
        Privilege::Admin,
        None,
    );
    // Expired user admin
    core.grants_mut()
        .grant(Principal::User(4), Scope::All, Privilege::Admin, Some(1));
    // Agent with global admin (must still be rejected — user admin required)
    core.grants_mut()
        .grant(Principal::Agent(1), Scope::All, Privilege::Admin, None);

    let mut tokens = Tokens::new();
    tokens.insert("admin", Principal::User(1));
    tokens.insert("viewer", Principal::User(2));
    tokens.insert("scoped", Principal::User(3));
    tokens.insert("expired", Principal::User(4));
    tokens.insert("agent-admin", Principal::Agent(1));

    App {
        core: Arc::new(Mutex::new(core)),
        tokens: Arc::new(tokens),
        provision: None,
        catalog: Arc::default(),
        dispatch: None,
        history: None,
        locations: None,
        updates,
        web: None,
    }
}

async fn send(app: &App, req: Request<Body>) -> (StatusCode, HeaderMap, Json_) {
    let resp = router(app.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or(Json_::Null);
    (status, headers, json)
}

#[tokio::test]
async fn global_user_admin_required_for_all_seven_routes() {
    let signing = SigningKey::from_bytes(&[1u8; 32]);
    let keys = ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap();
    let enr = "a".repeat(32);
    let svc = FakeUpdates::new(keys, &enr);
    let app = make_app(Some(svc.clone()));

    let routes = [
        ("GET", "/api/v1/agent-releases"),
        ("POST", "/api/v1/agent-releases"),
        ("PATCH", "/api/v1/agent-releases/1"),
        ("DELETE", "/api/v1/agent-releases/1"),
        ("GET", "/api/v1/agent-updates"),
        ("PUT", &format!("/api/v1/agent-updates/{enr}")),
        ("GET", "/api/v1/agent-updates/audit"),
    ];

    // Unauthenticated -> 401 and no denial audit rows.
    for (method, path) in routes {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) = send(&app, req).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
        assert!(body.get("status").is_none());
        assert_eq!(body["code"], "unauthorized");
    }
    assert!(svc.events().is_empty());

    // Non-global-user-admin principals -> 403.
    for token in ["viewer", "scoped", "expired", "agent-admin"] {
        for (method, path) in routes {
            let req = Request::builder()
                .method(method)
                .uri(path)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap();
            let (status, headers, body) = send(&app, req).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{token} {method} {path}");
            assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
            assert!(body.get("status").is_none());
            assert_eq!(body["code"], "forbidden");
        }
    }
    // Writes (4) + audit (1) per denied principal (4) = 20 sanitized denial events.
    assert_eq!(svc.events().len(), 20);
    assert!(svc.events().iter().all(|e| e.op == "denied"));

    // Absent service for admin -> 404.
    let disabled_app = make_app(None);
    for (method, path) in routes {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, "Bearer admin")
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) = send(&disabled_app, req).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
        assert_eq!(body["code"], "disabled");
    }
}

#[tokio::test]
async fn bounded_upload_rejects_bad_headers_and_streams() {
    let signing = SigningKey::from_bytes(&[2u8; 32]);
    let other = SigningKey::from_bytes(&[9u8; 32]);
    let keys = ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap();
    let enr = "b".repeat(32);
    let svc = FakeUpdates::new(keys, &enr);
    let app = make_app(Some(svc.clone()));

    let bin = elf_x86_64(256);
    let digest: [u8; 32] = Sha256::digest(&bin).into();
    let manifest = Manifest::new(
        Version(0, 2, 1),
        Target::LinuxX86_64,
        bin.len() as u32,
        digest,
    )
    .unwrap();
    let signed = SignedRelease::sign(&signing, manifest.clone());
    let manifest_str = manifest.encode();
    let sig_hex = hex::encode(signed.signature);

    // Wrong media type -> 415.
    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/agent-releases")
        .header(header::AUTHORIZATION, "Bearer admin")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(bin.clone()))
        .unwrap();
    assert_eq!(send(&app, req).await.0, StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // Content-Encoding refused -> 415.
    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/agent-releases")
        .header(header::AUTHORIZATION, "Bearer admin")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_ENCODING, "gzip")
        .header("X-Penatia-Manifest", &manifest_str)
        .header("X-Penatia-Signature", &sig_hex)
        .body(Body::from(bin.clone()))
        .unwrap();
    assert_eq!(send(&app, req).await.0, StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // Duplicate manifest header -> 400.
    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/agent-releases")
        .header(header::AUTHORIZATION, "Bearer admin")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header("X-Penatia-Manifest", &manifest_str)
        .header("X-Penatia-Manifest", &manifest_str)
        .header("X-Penatia-Signature", &sig_hex)
        .body(Body::from(bin.clone()))
        .unwrap();
    assert_eq!(send(&app, req).await.0, StatusCode::BAD_REQUEST);

    // Untrusted signer -> 422 untrusted_signature.
    let bad_signed = SignedRelease::sign(&other, manifest.clone());
    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/agent-releases")
        .header(header::AUTHORIZATION, "Bearer admin")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header("X-Penatia-Manifest", &manifest_str)
        .header("X-Penatia-Signature", hex::encode(bad_signed.signature))
        .body(Body::from(bin.clone()))
        .unwrap();
    let (status, _, body) = send(&app, req).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["code"], "untrusted_signature");

    // Early Content-Length > 32 MiB -> 413.
    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/agent-releases")
        .header(header::AUTHORIZATION, "Bearer admin")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, (MAX_ARTIFACT_SIZE + 1).to_string())
        .header("X-Penatia-Manifest", &manifest_str)
        .header("X-Penatia-Signature", &sig_hex)
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&app, req).await.0, StatusCode::PAYLOAD_TOO_LARGE);

    // Flipped byte in body -> 422 digest_mismatch.
    let mut flipped = bin.clone();
    flipped[100] ^= 1;
    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/agent-releases")
        .header(header::AUTHORIZATION, "Bearer admin")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header("X-Penatia-Manifest", &manifest_str)
        .header("X-Penatia-Signature", &sig_hex)
        .body(Body::from(flipped))
        .unwrap();
    let (status, _, body) = send(&app, req).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["code"], "digest_mismatch");

    // Wrong CPU header (valid signature for aarch64 over x86_64 bytes) -> 422 invalid_executable_format.
    let wrong_cpu_m = Manifest::new(
        Version(0, 2, 1),
        Target::LinuxAarch64,
        bin.len() as u32,
        digest,
    )
    .unwrap();
    let wrong_cpu_s = SignedRelease::sign(&signing, wrong_cpu_m.clone());
    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/agent-releases")
        .header(header::AUTHORIZATION, "Bearer admin")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header("X-Penatia-Manifest", wrong_cpu_m.encode())
        .header("X-Penatia-Signature", hex::encode(wrong_cpu_s.signature))
        .body(Body::from(bin.clone()))
        .unwrap();
    let (status, _, body) = send(&app, req).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["code"], "invalid_executable_format");

    // Valid upload -> 201 Created as draft.
    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/agent-releases")
        .header(header::AUTHORIZATION, "Bearer admin")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header("X-Penatia-Manifest", &manifest_str)
        .header("X-Penatia-Signature", &sig_hex)
        .body(Body::from(bin))
        .unwrap();
    let (status, headers, body) = send(&app, req).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    assert_eq!(body["release"]["id"], "1");
    assert_eq!(body["release"]["state"], "draft");
    assert_eq!(body["release"]["version"], "0.2.1");
}

#[tokio::test]
async fn chunked_upload_caps_permit_prebuffer_and_stream_errors() {
    use axum::body::Bytes;
    use http_body_util::{BodyExt, Full};
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let signing = SigningKey::from_bytes(&[8u8; 32]);
    let other = SigningKey::from_bytes(&[7u8; 32]);
    let keys = ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap();
    let enr = "d".repeat(32);
    let svc = FakeUpdates::new(keys, &enr);
    let app = make_app(Some(svc.clone()));

    let bin = elf_x86_64(256);
    let digest: [u8; 32] = Sha256::digest(&bin).into();
    let manifest = Manifest::new(
        Version(0, 2, 1),
        Target::LinuxX86_64,
        bin.len() as u32,
        digest,
    )
    .unwrap();
    let signed = SignedRelease::sign(&signing, manifest.clone());
    let manifest_str = manifest.encode();
    let sig_hex = hex::encode(signed.signature);

    // 1. Pre-buffer signature rejection must NOT pull any chunk from the body stream.
    let pulled = Arc::new(AtomicBool::new(false));
    let pulled_clone = Arc::clone(&pulled);
    let unread_body = Body::new(
        Full::new(Bytes::from_static(b"should never be read")).map_frame(move |f| {
            pulled_clone.store(true, Ordering::SeqCst);
            f
        }),
    );
    let bad_signed = SignedRelease::sign(&other, manifest.clone());
    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/agent-releases")
        .header(header::AUTHORIZATION, "Bearer admin")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header("X-Penatia-Manifest", &manifest_str)
        .header("X-Penatia-Signature", hex::encode(bad_signed.signature))
        .body(unread_body)
        .unwrap();
    assert_eq!(send(&app, req).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        !pulled.load(Ordering::SeqCst),
        "body stream must not be read when signature verification fails"
    );

    // 2. Concurrent upload permit returns 503 busy when one upload is already in flight.
    let held_permit = svc.upload_semaphore().try_acquire_owned().unwrap();
    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/agent-releases")
        .header(header::AUTHORIZATION, "Bearer admin")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header("X-Penatia-Manifest", &manifest_str)
        .header("X-Penatia-Signature", &sig_hex)
        .body(Body::from(bin.clone()))
        .unwrap();
    let (status, _, body) = send(&app, req).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["code"], "busy");
    drop(held_permit);

    // Real HTTP/1.1 server on loopback for genuine chunked Transfer-Encoding (no Content-Length)
    // and mid-stream client disconnect tests!
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_router = router(app.clone());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, srv_router).await;
    });

    // 3. Malformed chunked stream -> deterministically returns 400 upload_aborted (NOT 413!).
    {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let hdr = format!(
            "POST /api/v1/agent-releases HTTP/1.1\r\n\
             Host: localhost\r\n\
             Connection: close\r\n\
             Authorization: Bearer admin\r\n\
             Content-Type: application/octet-stream\r\n\
             Transfer-Encoding: chunked\r\n\
             X-Penatia-Manifest: {manifest_str}\r\n\
             X-Penatia-Signature: {sig_hex}\r\n\
             \r\n\
             ZZZ\r\nhello\r\n"
        );
        s.write_all(hdr.as_bytes()).await.unwrap();
        s.flush().await.unwrap();
        let mut resp = String::new();
        let _ = s.read_to_string(&mut resp).await;
        assert!(
            resp.contains("400") && resp.contains("upload_aborted"),
            "expected deterministic 400 upload_aborted on malformed chunked stream, got: {resp}"
        );
    }

    // 4. Chunked stream (no Content-Length) exceeding 32 MiB returns 413 payload_too_large.
    {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let hdr = format!(
            "POST /api/v1/agent-releases HTTP/1.1\r\n\
             Host: localhost\r\n\
             Connection: close\r\n\
             Authorization: Bearer admin\r\n\
             Content-Type: application/octet-stream\r\n\
             Transfer-Encoding: chunked\r\n\
             X-Penatia-Manifest: {manifest_str}\r\n\
             X-Penatia-Signature: {sig_hex}\r\n\
             \r\n"
        );
        s.write_all(hdr.as_bytes()).await.unwrap();
        let one_mib = vec![0u8; 1024 * 1024];
        let chunk_hdr = format!("{:x}\r\n", one_mib.len());
        for _ in 0..33 {
            if s.write_all(chunk_hdr.as_bytes()).await.is_err()
                || s.write_all(&one_mib).await.is_err()
                || s.write_all(b"\r\n").await.is_err()
            {
                break;
            }
        }
        let _ = s.write_all(b"0\r\n\r\n").await;
        let mut resp = String::new();
        let _ = s.read_to_string(&mut resp).await;
        assert!(
            resp.contains("413") && resp.contains("payload_too_large"),
            "expected 413 payload_too_large, got: {resp}"
        );
    }

    // 5. Chunked stream (no Content-Length) at exact 32 MiB cap returns 201 Created!
    {
        let mut exact_cap = vec![0u8; MAX_ARTIFACT_SIZE as usize];
        exact_cap[..64].copy_from_slice(&elf_x86_64(64));
        let cap_digest: [u8; 32] = Sha256::digest(&exact_cap).into();
        let cap_manifest = Manifest::new(
            Version(0, 2, 2),
            Target::LinuxX86_64,
            MAX_ARTIFACT_SIZE,
            cap_digest,
        )
        .unwrap();
        let cap_signed = SignedRelease::sign(&signing, cap_manifest.clone());

        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let hdr = format!(
            "POST /api/v1/agent-releases HTTP/1.1\r\n\
             Host: localhost\r\n\
             Connection: close\r\n\
             Authorization: Bearer admin\r\n\
             Content-Type: application/octet-stream\r\n\
             Transfer-Encoding: chunked\r\n\
             X-Penatia-Manifest: {}\r\n\
             X-Penatia-Signature: {}\r\n\
             \r\n",
            cap_manifest.encode(),
            hex::encode(cap_signed.signature)
        );
        s.write_all(hdr.as_bytes()).await.unwrap();
        for piece in exact_cap.chunks(1024 * 1024) {
            s.write_all(format!("{:x}\r\n", piece.len()).as_bytes())
                .await
                .unwrap();
            s.write_all(piece).await.unwrap();
            s.write_all(b"\r\n").await.unwrap();
        }
        s.write_all(b"0\r\n\r\n").await.unwrap();
        s.flush().await.unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        assert!(
            resp.contains("201") && resp.contains("\"version\":\"0.2.2\""),
            "expected 201 Created for exact 32 MiB chunked upload, got: {resp}"
        );
    }

    // 6. Revoking admin grant mid-upload MUST reject with 403 forbidden after
    //    body read and NEVER publish the release (N4)!
    {
        let mut revoke_bin = elf_x86_64(256);
        revoke_bin[80] = 0x77;
        let revoke_digest: [u8; 32] = Sha256::digest(&revoke_bin).into();
        let revoke_manifest = Manifest::new(
            Version(0, 2, 3),
            Target::LinuxX86_64,
            revoke_bin.len() as u32,
            revoke_digest,
        )
        .unwrap();
        let revoke_signed = SignedRelease::sign(&signing, revoke_manifest.clone());

        let core_handle = Arc::clone(&app.core);
        let revoking_body = Body::new(Full::new(Bytes::from(revoke_bin)).map_frame(move |frame| {
            core_handle
                .lock()
                .unwrap()
                .grants_mut()
                .revoke(penatia_core::grants::GrantId(1));
            frame
        }));
        let req = Request::builder()
            .method("POST")
            .uri("/api/v1/agent-releases")
            .header(header::AUTHORIZATION, "Bearer admin")
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header("X-Penatia-Manifest", revoke_manifest.encode())
            .header("X-Penatia-Signature", hex::encode(revoke_signed.signature))
            .body(revoking_body)
            .unwrap();
        let (status, _, body) = send(&app, req).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["code"], "forbidden");
        let listed = svc.releases().await.unwrap();
        assert!(
            listed.releases.iter().all(|r| r.version != "0.2.3"),
            "revoked mid-upload release must NOT be published"
        );
    }

    server.abort();
}

#[tokio::test]
async fn release_and_policy_conflicts_are_explicit() {
    let signing = SigningKey::from_bytes(&[3u8; 32]);
    let keys = ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap();
    let enr = "c".repeat(32);
    let svc = FakeUpdates::new(keys, &enr);
    let app = make_app(Some(svc));

    let bin = elf_x86_64(128);
    let digest: [u8; 32] = Sha256::digest(&bin).into();
    let m = Manifest::new(
        Version(0, 2, 1),
        Target::LinuxX86_64,
        bin.len() as u32,
        digest,
    )
    .unwrap();
    let s = SignedRelease::sign(&signing, m.clone());

    let upload = Request::builder()
        .method("POST")
        .uri("/api/v1/agent-releases")
        .header(header::AUTHORIZATION, "Bearer admin")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header("X-Penatia-Manifest", m.encode())
        .header("X-Penatia-Signature", hex::encode(s.signature))
        .body(Body::from(bin))
        .unwrap();
    assert_eq!(send(&app, upload).await.0, StatusCode::CREATED);

    // Bad release id -> 400.
    let bad_id = Request::builder()
        .method("DELETE")
        .uri("/api/v1/agent-releases/01")
        .header(header::AUTHORIZATION, "Bearer admin")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&app, bad_id).await.0, StatusCode::BAD_REQUEST);

    // PATCH with no change -> 400.
    let empty_patch = Request::builder()
        .method("PATCH")
        .uri("/api/v1/agent-releases/1")
        .header(header::AUTHORIZATION, "Bearer admin")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"expected_state": "draft"}).to_string()))
        .unwrap();
    assert_eq!(send(&app, empty_patch).await.0, StatusCode::BAD_REQUEST);

    // PATCH draft -> canary succeeds; stale draft -> active returns 409.
    let to_canary = Request::builder()
        .method("PATCH")
        .uri("/api/v1/agent-releases/1")
        .header(header::AUTHORIZATION, "Bearer admin")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"expected_state": "draft", "state": "canary", "notes": "hello"}).to_string(),
        ))
        .unwrap();
    assert_eq!(send(&app, to_canary).await.0, StatusCode::OK);

    let stale = Request::builder()
        .method("PATCH")
        .uri("/api/v1/agent-releases/1")
        .header(header::AUTHORIZATION, "Bearer admin")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"expected_state": "draft", "state": "active"}).to_string(),
        ))
        .unwrap();
    assert_eq!(send(&app, stale).await.0, StatusCode::CONFLICT);

    // DELETE live canary -> 409; withdraw then delete -> 200.
    let del_live = Request::builder()
        .method("DELETE")
        .uri("/api/v1/agent-releases/1")
        .header(header::AUTHORIZATION, "Bearer admin")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&app, del_live).await.0, StatusCode::CONFLICT);

    let withdraw = Request::builder()
        .method("PATCH")
        .uri("/api/v1/agent-releases/1")
        .header(header::AUTHORIZATION, "Bearer admin")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"expected_state": "canary", "state": "withdrawn"}).to_string(),
        ))
        .unwrap();
    assert_eq!(send(&app, withdraw).await.0, StatusCode::OK);

    // Withdrawn is terminal -> cannot go back to active.
    let reopen = Request::builder()
        .method("PATCH")
        .uri("/api/v1/agent-releases/1")
        .header(header::AUTHORIZATION, "Bearer admin")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"expected_state": "withdrawn", "state": "active"}).to_string(),
        ))
        .unwrap();
    assert_eq!(send(&app, reopen).await.0, StatusCode::CONFLICT);

    let del_ok = Request::builder()
        .method("DELETE")
        .uri("/api/v1/agent-releases/1")
        .header(header::AUTHORIZATION, "Bearer admin")
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = send(&app, del_ok).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"deleted": "1"}));

    // Policy change + stale conflict + bad enrollment.
    let pol_ok = Request::builder()
        .method("PUT")
        .uri(format!("/api/v1/agent-updates/{enr}"))
        .header(header::AUTHORIZATION, "Bearer admin")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"expected_policy": "auto", "policy": "canary"}).to_string(),
        ))
        .unwrap();
    assert_eq!(send(&app, pol_ok).await.0, StatusCode::OK);

    let pol_stale = Request::builder()
        .method("PUT")
        .uri(format!("/api/v1/agent-updates/{enr}"))
        .header(header::AUTHORIZATION, "Bearer admin")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"expected_policy": "auto", "policy": "hold"}).to_string(),
        ))
        .unwrap();
    assert_eq!(send(&app, pol_stale).await.0, StatusCode::CONFLICT);

    let bad_enr = Request::builder()
        .method("PUT")
        .uri("/api/v1/agent-updates/not-hex")
        .header(header::AUTHORIZATION, "Bearer admin")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"expected_policy": "auto", "policy": "hold"}).to_string(),
        ))
        .unwrap();
    assert_eq!(send(&app, bad_enr).await.0, StatusCode::BAD_REQUEST);

    // Audit limit validation.
    for bad_q in [
        "?limit=0",
        "?limit=201",
        "?limit=05",
        "?foo=1",
        "?limit=10&extra=1",
    ] {
        let req = Request::builder()
            .method("GET")
            .uri(format!("/api/v1/agent-updates/audit{bad_q}"))
            .header(header::AUTHORIZATION, "Bearer admin")
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&app, req).await.0, StatusCode::BAD_REQUEST, "{bad_q}");
    }
    let ok_audit = Request::builder()
        .method("GET")
        .uri("/api/v1/agent-updates/audit?limit=10")
        .header(header::AUTHORIZATION, "Bearer admin")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&app, ok_audit).await.0, StatusCode::OK);
}
