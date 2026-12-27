//! Gateway agent-update service: implements `AgentUpdatesService` for HTTP
//! administration and per-connection `au1` P1 control handlers for enrolled
//! host sessions.

use std::collections::HashMap;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use penatia_app_http::{
    AgentUpdatesService, ComputerUpdateDto, ReleaseDto, ReleasesView, UpdateEventDto,
    UpdateServiceError, supported_targets,
};
use penatia_core::model::Principal;
use penatia_plugin_host::session::{Control, ControlFactory};
use penatia_store::Store;
use penatia_store::agent_updates::{
    AuditRow, FleetRow, MAX_ARTIFACT_SLICE, ReleaseRow, UpdateStoreError,
};
use penatia_wire::release::{
    CHUNK_SIZE, ControlRequest, ControlResponse, KeyId, Mode, Policy, ReleaseError, ReleaseKeys,
    SignedRelease, Stage, Target, verify_manifest,
};
use tokio::runtime::Handle;
use tokio::sync::Semaphore;

const CONTROL_DB_TIMEOUT: Duration = Duration::from_secs(3);
const BLOCK_CACHE_TTL: Duration = Duration::from_secs(2);
const BUDGET_COOLDOWN: Duration = Duration::from_secs(60);
const MAX_SESSION_TRANSFERS: usize = 32;

/// Exact integer-nanosecond token bucket for check and get rate limiting.
#[derive(Clone, Debug)]
struct TokenBucket {
    /// Available credit in nanoseconds (1 token = `period_ns`).
    credit_ns: u128,
    max_credit_ns: u128,
    period_ns: u128,
    last: Instant,
}

impl TokenBucket {
    fn new(burst: u32, period: Duration) -> Self {
        let period_ns = period.as_nanos().max(1);
        let max_credit_ns = period_ns.saturating_mul(u128::from(burst));
        Self {
            credit_ns: max_credit_ns,
            max_credit_ns,
            period_ns,
            last: Instant::now(),
        }
    }

    fn take(&mut self, now: Instant) -> bool {
        let elapsed_ns = now.saturating_duration_since(self.last).as_nanos();
        self.last = now;
        self.credit_ns = self
            .credit_ns
            .saturating_add(elapsed_ns)
            .min(self.max_credit_ns);
        if self.credit_ns >= self.period_ns {
            self.credit_ns -= self.period_ns;
            true
        } else {
            false
        }
    }
}

struct CachedBlock {
    offset: u32,
    bytes: Vec<u8>,
    loaded_at: Instant,
}

struct Grant {
    id: i64,
    target: Target,
    key_id: KeyId,
    sha256: [u8; 32],
    size: u32,
    expected_next_offset: Option<u32>,
    generation: u64,
    block: Option<CachedBlock>,
}

struct TransferTracker {
    bytes_served: u64,
    cooldown_until: Option<Instant>,
}

struct SessionState {
    grant: Option<Grant>,
    get_bucket: TokenBucket,
    transfers: HashMap<i64, TransferTracker>,
}

enum SliceFetch {
    Bytes(Vec<u8>),
    Gone,
    Busy,
}

impl SessionState {
    fn new() -> Self {
        Self {
            grant: None,
            // Burst 4096, refill 2048 chunks/sec (~488.28 us per token).
            get_bucket: TokenBucket::new(4096, Duration::from_nanos(1_000_000_000 / 2048)),
            transfers: HashMap::new(),
        }
    }

    /// Production per-session `au1 get` state machine: rate limit, grant
    /// verification, sequential offset check, 3x byte-budget + 60 s cooldown,
    /// cooldown-preserving transfer eviction (N3), and generation-checked 2 s
    /// block caching. Shared directly between `Updates::handle_get` and unit tests!
    fn serve_chunk<F>(
        &mut self,
        generation: &AtomicU64,
        sha256: [u8; 32],
        offset: u32,
        now: Instant,
        fetch_slice: F,
    ) -> ControlResponse
    where
        F: FnOnce(i64, Target, KeyId, u32) -> SliceFetch,
    {
        if !self.get_bucket.take(now) {
            self.grant = None;
            return ControlResponse::Busy;
        }
        let Some(grant) = self.grant.as_mut() else {
            return ControlResponse::Gone;
        };
        if grant.sha256 != sha256 || offset >= grant.size {
            self.grant = None;
            return ControlResponse::Gone;
        }
        if let Some(expected) = grant.expected_next_offset
            && offset != expected
        {
            self.grant = None;
            return ControlResponse::Gone;
        }
        let chunk_len = (grant.size - offset).min(CHUNK_SIZE as u32);
        let budget = u64::from(grant.size).saturating_mul(3);
        // Bound per-session transfer history while NEVER evicting an active
        // unexpired cooldown entry (N3): drop idle/expired entries first; if
        // every slot is committed to an active cooldown, refuse with Busy!
        if self.transfers.len() >= MAX_SESSION_TRANSFERS && !self.transfers.contains_key(&grant.id)
        {
            self.transfers
                .retain(|_, t| t.cooldown_until.is_some_and(|u| now < u));
            if self.transfers.len() >= MAX_SESSION_TRANSFERS {
                self.grant = None;
                return ControlResponse::Busy;
            }
        }
        let tracker = self.transfers.entry(grant.id).or_insert(TransferTracker {
            bytes_served: 0,
            cooldown_until: None,
        });
        if let Some(until) = tracker.cooldown_until {
            if now < until {
                self.grant = None;
                return ControlResponse::Gone;
            }
            tracker.bytes_served = 0;
            tracker.cooldown_until = None;
        }
        if tracker.bytes_served.saturating_add(u64::from(chunk_len)) > budget {
            tracker.cooldown_until = Some(now + BUDGET_COOLDOWN);
            self.grant = None;
            return ControlResponse::Gone;
        }

        let current_gen = generation.load(Ordering::Acquire);
        if grant.generation != current_gen {
            grant.block = None;
        }

        let need_fetch = !matches!(
            &grant.block,
            Some(block)
                if now.saturating_duration_since(block.loaded_at) < BLOCK_CACHE_TTL
                    && offset >= block.offset
                    && u64::from(offset) + u64::from(chunk_len)
                        <= u64::from(block.offset) + block.bytes.len() as u64
        );

        if need_fetch {
            match fetch_slice(grant.id, grant.target, grant.key_id, offset) {
                SliceFetch::Bytes(bytes) if bytes.len() >= chunk_len as usize => {
                    grant.generation = current_gen;
                    grant.block = Some(CachedBlock {
                        offset,
                        bytes,
                        loaded_at: now,
                    });
                }
                SliceFetch::Bytes(_) | SliceFetch::Gone => {
                    self.grant = None;
                    return ControlResponse::Gone;
                }
                SliceFetch::Busy => {
                    self.grant = None;
                    return ControlResponse::Busy;
                }
            }
        }

        let block = grant.block.as_ref().expect("block populated above");
        let start = (offset - block.offset) as usize;
        let end = start + chunk_len as usize;
        let chunk = block.bytes[start..end].to_vec();
        grant.expected_next_offset = offset.checked_add(chunk_len);
        tracker.bytes_served = tracker.bytes_served.saturating_add(u64::from(chunk_len));
        ControlResponse::Data {
            offset,
            bytes: chunk,
        }
    }
}

/// RAII cache-invalidation guard: bumps `generation` on drop unless explicitly
/// disarmed for a guaranteed pre-commit error (`Missing`/`Conflict`/`Invalid`).
/// Used on BOTH the outer future and the spawned inner DB task so dropping or
/// timing out an HTTP mutation mid-`COMMIT` still invalidates active sessions
/// immediately AND upon commit completion (R2-12).
struct InvalidateGuard {
    generation: Arc<AtomicU64>,
    armed: bool,
}

impl InvalidateGuard {
    fn new(generation: Arc<AtomicU64>) -> Self {
        Self {
            generation,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    fn fire_now(&mut self) {
        if self.armed {
            self.armed = false;
            self.generation.fetch_add(1, Ordering::Release);
        }
    }
}

impl Drop for InvalidateGuard {
    fn drop(&mut self) {
        self.fire_now();
    }
}

fn is_guaranteed_pre_commit_error(err: &UpdateStoreError) -> bool {
    matches!(
        err,
        UpdateStoreError::Missing(_) | UpdateStoreError::Conflict(_) | UpdateStoreError::Invalid(_)
    )
}

/// Production cancellation-safe mutation helper (R2-12, R3-4): spawns the
/// store operation onto `handle` so dropping/timing out an outer HTTP handler
/// mid-`COMMIT` cannot orphan an un-invalidated commit, and arms RAII drop
/// guards on BOTH the outer future and the spawned inner task.
async fn run_invalidating_with_gen<T, F>(
    handle: &Handle,
    generation: &Arc<AtomicU64>,
    op: F,
) -> Result<T, UpdateServiceError>
where
    T: Send + 'static,
    F: Future<Output = Result<T, UpdateStoreError>> + Send + 'static,
{
    let mut outer_guard = InvalidateGuard::new(Arc::clone(generation));
    let inner_gen = Arc::clone(generation);
    let join = handle.spawn(async move {
        let mut inner_guard = InvalidateGuard::new(inner_gen);
        let res = op.await;
        match &res {
            Err(err) if is_guaranteed_pre_commit_error(err) => inner_guard.disarm(),
            _ => inner_guard.fire_now(),
        }
        res
    });
    match join.await {
        Ok(res) => {
            // Inner task already fired (or disarmed on clean pre-commit error).
            outer_guard.disarm();
            res.map_err(map_store_error)
        }
        Err(err) => {
            // Inner task panicked/cancelled -> fire outer guard to stay safe!
            outer_guard.fire_now();
            tracing::warn!(%err, "agent update mutation task failed");
            Err(UpdateServiceError::Unavailable)
        }
    }
}

pub struct Updates {
    store: Store,
    handle: Handle,
    keys: ReleaseKeys,
    generation: Arc<AtomicU64>,
    check_limiters: Mutex<HashMap<String, TokenBucket>>,
    upload_sem: Arc<Semaphore>,
}

impl Updates {
    pub fn new(store: Store, handle: Handle, keys: ReleaseKeys) -> Self {
        Self {
            store,
            handle,
            keys,
            generation: Arc::new(AtomicU64::new(1)),
            check_limiters: Mutex::new(HashMap::new()),
            upload_sem: Arc::new(Semaphore::new(1)),
        }
    }

    /// Invalidate cached grants/blocks across active host sessions after a
    /// policy change, release withdrawal/deletion, or enrollment retirement.
    pub fn notify_change(&self) {
        self.generation.fetch_add(1, Ordering::Release);
    }

    fn allow_check(&self, enrollment: &str, now: Instant) -> bool {
        let Ok(mut map) = self.check_limiters.lock() else {
            return false;
        };
        // Bound map size if many enrollments ever churn.
        if map.len() > 4096 && !map.contains_key(enrollment) {
            map.retain(|_, b| now.saturating_duration_since(b.last) < Duration::from_secs(600));
        }
        let bucket = map
            .entry(enrollment.to_owned())
            .or_insert_with(|| TokenBucket::new(8, Duration::from_secs(6)));
        bucket.take(now)
    }

    /// Create a `ControlFactory` bound to one host enrollment. Each new P1
    /// connection invokes the factory to obtain isolated per-session state.
    pub fn control_for(self: &Arc<Self>, enrollment: String) -> ControlFactory {
        let service = Arc::clone(self);
        Arc::new(move || -> Control {
            let service = Arc::clone(&service);
            let enrollment = enrollment.clone();
            let mut state = SessionState::new();
            Box::new(move |body: &[u8]| service.handle_control(&enrollment, &mut state, body))
        })
    }

    fn handle_control(
        &self,
        enrollment: &str,
        state: &mut SessionState,
        body: &[u8],
    ) -> io::Result<Vec<u8>> {
        let req = ControlRequest::decode(body).map_err(|_| io::ErrorKind::InvalidData)?;
        let now = Instant::now();
        let response = match req {
            ControlRequest::Check(check) => {
                if !self.allow_check(enrollment, now) {
                    state.grant = None;
                    ControlResponse::Busy
                } else {
                    let current_gen = self.generation.load(Ordering::Acquire);
                    let res = self.handle.block_on(async {
                        tokio::time::timeout(
                            CONTROL_DB_TIMEOUT,
                            self.store
                                .record_agent_check(enrollment, &check, &self.keys),
                        )
                        .await
                    });
                    match res {
                        Ok(Ok(decision)) => {
                            if let Some(auth) = decision.offer {
                                if check.mode == Mode::Auto {
                                    // Clear expired cooldowns; keep byte counter for active release.
                                    if let Some(tracker) = state.transfers.get_mut(&auth.id)
                                        && tracker.cooldown_until.is_some_and(|t| now >= t)
                                    {
                                        tracker.bytes_served = 0;
                                        tracker.cooldown_until = None;
                                    }
                                    state.grant = Some(Grant {
                                        id: auth.id,
                                        target: auth.signed.manifest.target,
                                        key_id: auth.key_id,
                                        sha256: auth.signed.manifest.sha256,
                                        size: auth.signed.manifest.size,
                                        expected_next_offset: None,
                                        generation: current_gen,
                                        block: None,
                                    });
                                } else {
                                    state.grant = None;
                                }
                                ControlResponse::Offer(auth.signed)
                            } else {
                                state.grant = None;
                                ControlResponse::None
                            }
                        }
                        Ok(Err(UpdateStoreError::Missing(_))) => {
                            state.grant = None;
                            ControlResponse::None
                        }
                        Ok(Err(err)) => {
                            tracing::warn!(%err, "agent check storage error");
                            state.grant = None;
                            ControlResponse::Busy
                        }
                        Err(_) => {
                            tracing::warn!("agent check timed out");
                            state.grant = None;
                            ControlResponse::Busy
                        }
                    }
                }
            }
            ControlRequest::Get { sha256, offset } => {
                self.handle_get(enrollment, state, sha256, offset, now)
            }
        };
        let encoded = response.encode().map_err(|_| io::ErrorKind::InvalidData)?;
        Ok(encoded.into_bytes())
    }

    /// Run a store mutation with cancellation-safe cache invalidation (R2-12).
    async fn run_invalidating<T, F>(&self, op: F) -> Result<T, UpdateServiceError>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, UpdateStoreError>> + Send + 'static,
    {
        run_invalidating_with_gen(&self.handle, &self.generation, op).await
    }

    fn handle_get(
        &self,
        enrollment: &str,
        state: &mut SessionState,
        sha256: [u8; 32],
        offset: u32,
        now: Instant,
    ) -> ControlResponse {
        state.serve_chunk(
            &self.generation,
            sha256,
            offset,
            now,
            |release_id, expected_target, expected_key_id, off| {
                let res = self.handle.block_on(async {
                    tokio::time::timeout(
                        CONTROL_DB_TIMEOUT,
                        self.store.artifact_slice(
                            enrollment,
                            release_id,
                            expected_target,
                            expected_key_id,
                            &sha256,
                            off,
                            MAX_ARTIFACT_SLICE,
                            &self.keys,
                        ),
                    )
                    .await
                });
                match res {
                    Ok(Ok(Some(bytes))) => SliceFetch::Bytes(bytes),
                    Ok(Ok(None)) => SliceFetch::Gone,
                    Ok(Err(err)) => {
                        tracing::warn!(%err, "agent artifact slice storage error");
                        SliceFetch::Busy
                    }
                    Err(_) => {
                        tracing::warn!("agent artifact slice timed out");
                        SliceFetch::Busy
                    }
                }
            },
        )
    }
}

fn principal_label(principal: &Principal) -> String {
    match principal {
        Principal::User(id) => format!("user:{id}"),
        Principal::Agent(id) => format!("agent:{id}"),
        Principal::Integration(name) => format!("integration:{name}"),
    }
}

fn map_store_error(err: UpdateStoreError) -> UpdateServiceError {
    match err {
        UpdateStoreError::Missing(msg) => UpdateServiceError::NotFound(msg),
        UpdateStoreError::Conflict(msg) => UpdateServiceError::Conflict(msg),
        UpdateStoreError::Invalid(msg) => UpdateServiceError::Invalid(msg),
        UpdateStoreError::Store(err) => {
            tracing::warn!(%err, "agent updates store error");
            UpdateServiceError::Unavailable
        }
    }
}

fn release_dto(r: ReleaseRow) -> ReleaseDto {
    ReleaseDto {
        id: r.id.to_string(),
        version: r.version.to_string(),
        platform: r.target.to_string(),
        size: r.size,
        sha256: r.sha256,
        manifest: r.manifest,
        signature: r.signature,
        key_id: r.key_id.to_string(),
        state: r.state.as_str().to_owned(),
        notes: r.notes,
        created_at: r.created_at,
        created_by: r.created_by,
    }
}

fn computer_dto(r: FleetRow) -> ComputerUpdateDto {
    ComputerUpdateDto {
        enrollment: r.enrollment,
        instance: r.instance,
        device_id: r.device_id,
        name: r.name,
        version: r.version.map(|v| v.to_string()),
        platform: r.target.map(|t| t.to_string()),
        key_ids: r.key_ids.into_iter().map(|k| k.to_string()).collect(),
        mode: r.mode.map(|m| m.as_str().to_owned()),
        policy: r.policy.as_str().to_owned(),
        state: r.state.map(|s| s.as_str().to_owned()),
        subject: r.subject.map(|v| v.to_string()),
        code: r.code.map(|c| c.as_str().to_owned()),
        offered_version: r.offered_version.map(|v| v.to_string()),
        eligible_version: r.eligible_version.map(|v| v.to_string()),
        last_check_at: r.last_check_at,
        changed_at: r.changed_at,
    }
}

fn audit_dto(r: AuditRow) -> UpdateEventDto {
    UpdateEventDto {
        seq: r.seq.to_string(),
        at: r.at,
        principal: r.principal,
        op: r.op,
        release_id: r.release_id.map(|id| id.to_string()),
        enrollment: r.enrollment,
        detail: r.detail,
    }
}

impl AgentUpdatesService for Updates {
    fn verify_manifest(&self, signed: &SignedRelease) -> Result<KeyId, ReleaseError> {
        verify_manifest(&self.keys, signed)
    }

    fn upload_semaphore(&self) -> Arc<Semaphore> {
        Arc::clone(&self.upload_sem)
    }

    fn releases(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<ReleasesView, UpdateServiceError>> + Send + '_>> {
        Box::pin(async move {
            let rows = self
                .store
                .list_agent_releases(false)
                .await
                .map_err(map_store_error)?;
            Ok(ReleasesView {
                releases: rows.into_iter().map(release_dto).collect(),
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
        bytes: Vec<u8>,
        key_id: KeyId,
        notes: String,
        actor: Principal,
    ) -> Pin<Box<dyn Future<Output = Result<ReleaseDto, UpdateServiceError>> + Send + '_>> {
        Box::pin(async move {
            let actor = principal_label(&actor);
            let row = self
                .store
                .publish_agent_release_verified(&signed, &bytes, key_id, &notes, &actor)
                .await
                .map_err(map_store_error)?;
            Ok(release_dto(row))
        })
    }

    fn patch(
        &self,
        id: i64,
        expected_state: Stage,
        new_state: Option<Stage>,
        new_notes: Option<String>,
        actor: Principal,
    ) -> Pin<Box<dyn Future<Output = Result<ReleaseDto, UpdateServiceError>> + Send + '_>> {
        Box::pin(async move {
            let actor = principal_label(&actor);
            let store = self.store.clone();
            let row = self
                .run_invalidating(async move {
                    store
                        .patch_agent_release(
                            id,
                            expected_state,
                            new_state,
                            new_notes.as_deref(),
                            &actor,
                        )
                        .await
                })
                .await?;
            Ok(release_dto(row))
        })
    }

    fn delete(
        &self,
        id: i64,
        actor: Principal,
    ) -> Pin<Box<dyn Future<Output = Result<(), UpdateServiceError>> + Send + '_>> {
        Box::pin(async move {
            let actor = principal_label(&actor);
            let store = self.store.clone();
            self.run_invalidating(
                async move { store.delete_agent_release_artifact(id, &actor).await },
            )
            .await?;
            Ok(())
        })
    }

    fn fleet(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<ComputerUpdateDto>, UpdateServiceError>> + Send + '_>>
    {
        Box::pin(async move {
            let rows = self
                .store
                .agent_update_fleet(&self.keys)
                .await
                .map_err(map_store_error)?;
            Ok(rows.into_iter().map(computer_dto).collect())
        })
    }

    fn policy(
        &self,
        enrollment: String,
        expected_policy: Policy,
        new_policy: Policy,
        actor: Principal,
    ) -> Pin<Box<dyn Future<Output = Result<ComputerUpdateDto, UpdateServiceError>> + Send + '_>>
    {
        Box::pin(async move {
            let actor = principal_label(&actor);
            let store = self.store.clone();
            let keys = self.keys.clone();
            let row = self
                .run_invalidating(async move {
                    store
                        .set_agent_update_policy(
                            &enrollment,
                            expected_policy,
                            new_policy,
                            &actor,
                            &keys,
                        )
                        .await
                })
                .await?;
            Ok(computer_dto(row))
        })
    }

    fn audit(
        &self,
        limit: u32,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<UpdateEventDto>, UpdateServiceError>> + Send + '_>>
    {
        Box::pin(async move {
            let rows = self
                .store
                .recent_update_audit(limit)
                .await
                .map_err(map_store_error)?;
            Ok(rows.into_iter().map(audit_dto).collect())
        })
    }

    fn log_denial(
        &self,
        principal: Principal,
        op: &'static str,
    ) -> Pin<Box<dyn Future<Output = Result<(), UpdateServiceError>> + Send + '_>> {
        Box::pin(async move {
            let actor = principal_label(&principal);
            self.store
                .record_update_rejection(&actor, "denied", None, None, &format!("op={op}"))
                .await
                .map_err(map_store_error)
        })
    }

    fn log_rejection(
        &self,
        principal: Principal,
        code: &'static str,
    ) -> Pin<Box<dyn Future<Output = Result<(), UpdateServiceError>> + Send + '_>> {
        Box::pin(async move {
            let actor = principal_label(&principal);
            self.store
                .record_update_rejection(&actor, "rejected", None, None, &format!("code={code}"))
                .await
                .map_err(map_store_error)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use penatia_wire::release::{Check, Manifest, UpdateState, Version};
    use sha2::{Digest, Sha256};
    use tokio_postgres::NoTls;

    fn replace_db_name(url: &str, new_db: &str) -> String {
        let (without_query, query) = match url.split_once('?') {
            Some((a, b)) => (a, Some(b)),
            None => (url, None),
        };
        let slash = without_query.rfind('/').expect("postgres URL has /dbname");
        let base = &without_query[..=slash];
        match query {
            Some(q) => format!("{base}{new_db}?{q}"),
            None => format!("{base}{new_db}"),
        }
    }

    struct ServiceTestDb {
        admin_url: String,
        db_name: String,
        owner_url: String,
    }

    impl ServiceTestDb {
        async fn create() -> Option<Self> {
            let base_url = std::env::var("PENATIA_TEST_DATABASE_URL").ok()?;
            let mut raw = [0u8; 4];
            getrandom::fill(&mut raw).unwrap();
            let suffix = u32::from_le_bytes(raw);
            let db_name = format!("penatia_svc_upd_{}_{suffix:08x}", std::process::id());
            let (client, conn) = tokio_postgres::connect(&base_url, NoTls).await.unwrap();
            tokio::spawn(conn);
            client
                .batch_execute(&format!("CREATE DATABASE \"{db_name}\""))
                .await
                .unwrap();
            let owner_url = replace_db_name(&base_url, &db_name);
            Some(Self {
                admin_url: base_url,
                db_name,
                owner_url,
            })
        }

        async fn drop_db(self) {
            let (client, conn) = tokio_postgres::connect(&self.admin_url, NoTls)
                .await
                .unwrap();
            tokio::spawn(conn);
            let _ = client
                .execute(
                    "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1",
                    &[&self.db_name],
                )
                .await;
            let _ = client
                .batch_execute(&format!("DROP DATABASE IF EXISTS \"{}\"", self.db_name))
                .await;
        }
    }

    #[test]
    fn token_bucket_enforces_burst_and_refill() {
        let start = Instant::now();
        let mut bucket = TokenBucket::new(8, Duration::from_secs(6));
        bucket.last = start;
        for _ in 0..8 {
            assert!(bucket.take(start));
        }
        assert!(!bucket.take(start));
        assert!(!bucket.take(start + Duration::from_secs(5)));
        assert!(bucket.take(start + Duration::from_secs(6)));
        assert!(!bucket.take(start + Duration::from_secs(6)));
    }

    #[test]
    fn session_serve_chunk_enforces_digest_sequence_budget_cooldown_eviction_and_invalidation() {
        let generation = AtomicU64::new(1);
        let payload = vec![0x5au8; CHUNK_SIZE * 3 + 100];
        let sha: [u8; 32] = Sha256::digest(&payload).into();
        let wrong_sha = [0x99u8; 32];
        let key_id = KeyId::from_verifying_key(&SigningKey::from_bytes(&[1u8; 32]).verifying_key());
        let start = Instant::now();

        let make_grant = |id: i64, generation_num: u64| Grant {
            id,
            target: Target::LinuxX86_64,
            key_id,
            sha256: sha,
            size: payload.len() as u32,
            expected_next_offset: None,
            generation: generation_num,
            block: None,
        };

        // 1. No-grant reconnect -> Gone (calling PRODUCTION SessionState::serve_chunk!).
        let mut state = SessionState::new();
        assert_eq!(
            state.serve_chunk(&generation, sha, 0, start, |_, _, _, _| {
                SliceFetch::Bytes(payload.clone())
            }),
            ControlResponse::Gone
        );

        // 2. Wrong digest revokes grant -> Gone.
        state.grant = Some(make_grant(7, 1));
        assert_eq!(
            state.serve_chunk(&generation, wrong_sha, 0, start, |_, _, _, _| {
                SliceFetch::Bytes(payload.clone())
            }),
            ControlResponse::Gone
        );
        assert!(state.grant.is_none());

        // 3. Random initial resume offset succeeds, sequential hits cache, non-sequential revokes grant.
        state.grant = Some(make_grant(7, 1));
        let mut fetches = 0usize;
        let resp = state.serve_chunk(&generation, sha, 100, start, |_, _, _, off| {
            fetches += 1;
            SliceFetch::Bytes(payload[off as usize..].to_vec())
        });
        assert!(matches!(resp, ControlResponse::Data { offset: 100, .. }));
        assert_eq!(fetches, 1);

        let next_off = 100 + CHUNK_SIZE as u32;
        let resp2 = state.serve_chunk(&generation, sha, next_off, start, |_, _, _, _| {
            fetches += 1;
            SliceFetch::Bytes(vec![])
        });
        assert!(matches!(resp2, ControlResponse::Data { offset, .. } if offset == next_off));
        assert_eq!(fetches, 1);

        // Non-sequential offset revokes grant immediately!
        let bad_seq = state.serve_chunk(&generation, sha, 0, start, |_, _, _, _| {
            SliceFetch::Bytes(payload.clone())
        });
        assert_eq!(bad_seq, ControlResponse::Gone);
        assert!(state.grant.is_none());

        // Generation bump (hold/withdraw) invalidates cache and forces DB re-check -> Gone!
        state.grant = Some(make_grant(7, 1));
        let _ = state.serve_chunk(&generation, sha, 0, start, |_, _, _, off| {
            fetches += 1;
            SliceFetch::Bytes(payload[off as usize..].to_vec())
        });
        assert_eq!(fetches, 2);
        generation.fetch_add(1, Ordering::Release);
        let resp3 = state.serve_chunk(&generation, sha, CHUNK_SIZE as u32, start, |_, _, _, _| {
            fetches += 1;
            SliceFetch::Gone
        });
        assert_eq!(fetches, 3);
        assert_eq!(resp3, ControlResponse::Gone);
        assert!(state.grant.is_none());

        // 4. DB error returns Busy and clears grant (forcing fresh check).
        state.grant = Some(make_grant(7, 2));
        let busy = state.serve_chunk(&generation, sha, 0, start, |_, _, _, _| SliceFetch::Busy);
        assert_eq!(busy, ControlResponse::Busy);
        assert!(state.grant.is_none());

        // 5. 3x byte budget enforces 60s cooldown and recovers after cooldown expires.
        let mut state_b = SessionState::new();
        let mut t = start;
        for _ in 0..3 {
            state_b.grant = Some(make_grant(7, 2));
            let mut off = 0u32;
            while off < payload.len() as u32 {
                let r = state_b.serve_chunk(&generation, sha, off, t, |_, _, _, o| {
                    SliceFetch::Bytes(payload[o as usize..].to_vec())
                });
                match r {
                    ControlResponse::Data { bytes, .. } => off += bytes.len() as u32,
                    other => panic!("unexpected {other:?}"),
                }
            }
        }
        // 4th pass exceeds 3x budget -> Gone + 60s cooldown.
        state_b.grant = Some(make_grant(7, 2));
        assert_eq!(
            state_b.serve_chunk(&generation, sha, 0, t, |_, _, _, _| {
                SliceFetch::Bytes(payload.clone())
            }),
            ControlResponse::Gone
        );
        // During cooldown -> still Gone.
        state_b.grant = Some(make_grant(7, 2));
        assert_eq!(
            state_b.serve_chunk(
                &generation,
                sha,
                0,
                t + Duration::from_secs(30),
                |_, _, _, _| SliceFetch::Bytes(payload.clone())
            ),
            ControlResponse::Gone
        );
        // N3: Transfer table eviction preserves unexpired cooldown entries while
        // evicting idle entries!
        for id in 100..100 + MAX_SESSION_TRANSFERS as i64 {
            state_b.transfers.insert(
                id,
                TransferTracker {
                    bytes_served: 690,
                    cooldown_until: None,
                },
            );
        }
        state_b.grant = Some(make_grant(999, 2));
        assert!(matches!(
            state_b.serve_chunk(
                &generation,
                sha,
                0,
                t + Duration::from_secs(31),
                |_, _, _, _| SliceFetch::Bytes(payload.clone())
            ),
            ControlResponse::Data { offset: 0, .. }
        ));
        assert!(
            state_b.transfers.contains_key(&7),
            "unexpired cooldown entry MUST be preserved across eviction"
        );
        assert!(
            !state_b.transfers.contains_key(&100),
            "idle entries must be evicted before unexpired cooldown entries"
        );

        // Saturation test (Astra R3 non-blocking): when ALL MAX_SESSION_TRANSFERS
        // slots hold unexpired cooldowns, a new release returns Busy without
        // evicting any active cooldown!
        let mut state_sat = SessionState::new();
        for id in 1..=MAX_SESSION_TRANSFERS as i64 {
            state_sat.transfers.insert(
                id,
                TransferTracker {
                    bytes_served: 1000,
                    cooldown_until: Some(t + BUDGET_COOLDOWN),
                },
            );
        }
        state_sat.grant = Some(make_grant(9999, 2));
        assert_eq!(
            state_sat.serve_chunk(&generation, sha, 0, t, |_, _, _, _| {
                SliceFetch::Bytes(payload.clone())
            }),
            ControlResponse::Busy
        );
        assert_eq!(state_sat.transfers.len(), MAX_SESSION_TRANSFERS);
        assert!(state_sat.transfers.contains_key(&1));
        assert!(state_sat.grant.is_none());

        // After 60s cooldown -> succeeds again.
        t += BUDGET_COOLDOWN + Duration::from_secs(1);
        state_b.grant = Some(make_grant(7, 2));
        assert!(matches!(
            state_b.serve_chunk(&generation, sha, 0, t, |_, _, _, _| {
                SliceFetch::Bytes(payload.clone())
            }),
            ControlResponse::Data { offset: 0, .. }
        ));
    }

    #[tokio::test]
    async fn dropped_mutation_future_still_invalidates_generation() {
        // R2-12 + R3-4: exercise the ACTUAL production `run_invalidating_with_gen`
        // AND verify a warm `SessionState` cached grant is invalidated on cancel!
        let generation = Arc::new(AtomicU64::new(1));
        let handle = tokio::runtime::Handle::current();

        let payload = vec![0x77u8; CHUNK_SIZE * 2 + 50];
        let sha: [u8; 32] = Sha256::digest(&payload).into();
        let key_id = KeyId::from_verifying_key(&SigningKey::from_bytes(&[3u8; 32]).verifying_key());
        let now = Instant::now();
        let mut session = SessionState::new();
        session.grant = Some(Grant {
            id: 42,
            target: Target::LinuxX86_64,
            key_id,
            sha256: sha,
            size: payload.len() as u32,
            expected_next_offset: None,
            generation: 1,
            block: None,
        });
        // Warm the 2 s block cache with chunk 0.
        let mut fetches = 0usize;
        let first = session.serve_chunk(&generation, sha, 0, now, |_, _, _, off| {
            fetches += 1;
            SliceFetch::Bytes(payload[off as usize..].to_vec())
        });
        assert!(matches!(first, ControlResponse::Data { offset: 0, .. }));
        assert_eq!(fetches, 1);

        // 1. Pre-commit Conflict through production `run_invalidating_with_gen`
        //    MUST NOT bump generation or invalidate the warm cache!
        let conflict = run_invalidating_with_gen(&handle, &generation, async {
            Err::<(), UpdateStoreError>(UpdateStoreError::Conflict("stale".into()))
        })
        .await;
        assert!(matches!(conflict, Err(UpdateServiceError::Conflict(_))));
        assert_eq!(generation.load(Ordering::Acquire), 1);

        // 2. Dropping an in-flight production `run_invalidating_with_gen` future
        //    mid-COMMIT MUST immediately bump generation (invalidating the warm
        //    grant cache so chunk 1 re-fetches and returns Gone!) AND bump again
        //    when the spawned inner COMMIT completes!
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let mut fut = Box::pin(run_invalidating_with_gen(
            &handle,
            &generation,
            async move {
                let _ = started_tx.send(());
                let _ = release_rx.await;
                Ok::<(), UpdateStoreError>(())
            },
        ));
        tokio::select! {
            _ = &mut fut => unreachable!(),
            _ = started_rx => {}
        }
        drop(fut);
        let gen_after_drop = generation.load(Ordering::Acquire);
        assert!(
            gen_after_drop >= 2,
            "dropping production run_invalidating future must bump generation immediately"
        );
        // Warm grant cache MUST now be invalidated -> chunk 1 triggers DB re-check -> Gone!
        let after_cancel =
            session.serve_chunk(&generation, sha, CHUNK_SIZE as u32, now, |_, _, _, _| {
                fetches += 1;
                SliceFetch::Gone
            });
        assert_eq!(fetches, 2, "cancelled mutation must evict warm block cache");
        assert_eq!(after_cancel, ControlResponse::Gone);

        // Let the spawned inner task finish its COMMIT -> generation bumps again!
        let _ = release_tx.send(());
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(
            generation.load(Ordering::Acquire) > gen_after_drop,
            "spawned inner task must also bump generation after COMMIT completes"
        );
    }

    #[tokio::test]
    async fn control_service_enforces_enrollment_hold_withdraw_and_invalidation() {
        // R2-9 / Fable R2-4: ALWAYS use a private temporary database so we NEVER
        // migrate the shared empty DB expected by `penatia-store/tests/postgres.rs`!
        let Some(test_db) = ServiceTestDb::create().await else {
            return;
        };

        let mut raw = [0u8; 4];
        getrandom::fill(&mut raw).unwrap();
        let suffix = u32::from_le_bytes(raw);
        let enr = format!("{suffix:032x}");
        let wrong_enr = format!("{:032x}", suffix.wrapping_add(1));

        let (store, _) = Store::connect(&penatia_store::DbConfig {
            owner_url: test_db.owner_url.clone(),
            app_password: "penatia_test_app_pass".into(),
            telemetry_password: "penatia_test_tel_pass".into(),
        })
        .await
        .unwrap();
        let pairing = penatia_store::Pairing {
            enrollment: enr.clone(),
            instance: format!("dev.conol.host@{enr}"),
            name: format!("SvcBox-{suffix}"),
            credential: Some("a".repeat(64)),
            delivery: None,
            release: None,
        };
        store.approve(&pairing).await.unwrap();

        let signing = SigningKey::from_bytes(&[11u8; 32]);
        let keys = ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap();
        let mut payload = vec![0u8; CHUNK_SIZE * 2 + 50];
        payload[0..4].copy_from_slice(b"\x7fELF");
        payload[4] = 2;
        payload[5] = 1;
        payload[6] = 1;
        payload[16..18].copy_from_slice(&3u16.to_le_bytes());
        payload[18..20].copy_from_slice(&62u16.to_le_bytes());
        let sha: [u8; 32] = Sha256::digest(&payload).into();
        let manifest = Manifest::new(
            Version(99, suffix % 1000, 1),
            Target::LinuxX86_64,
            payload.len() as u32,
            sha,
        )
        .unwrap();
        let signed = SignedRelease::sign(&signing, manifest);
        let key_id = KeyId::from_verifying_key(&signing.verifying_key());

        let svc = Arc::new(Updates::new(
            store.clone(),
            tokio::runtime::Handle::current(),
            keys.clone(),
        ));
        let rel = svc
            .publish(
                signed.clone(),
                payload.clone(),
                key_id,
                String::new(),
                Principal::User(1),
            )
            .await
            .unwrap();
        let rel_id: i64 = rel.id.parse().unwrap();
        svc.patch(
            rel_id,
            Stage::Draft,
            Some(Stage::Active),
            None,
            Principal::User(1),
        )
        .await
        .unwrap();

        let check = Check {
            version: Version(0, 2, 0),
            target: Target::LinuxX86_64,
            key_ids: keys.key_ids(),
            mode: Mode::Auto,
            state: UpdateState::Idle,
            subject: None,
            code: None,
        };
        let check_bytes = ControlRequest::Check(check).encode().unwrap().into_bytes();
        let get0 = ControlRequest::Get {
            sha256: sha,
            offset: 0,
        }
        .encode()
        .unwrap()
        .into_bytes();
        let get1 = ControlRequest::Get {
            sha256: sha,
            offset: CHUNK_SIZE as u32,
        }
        .encode()
        .unwrap()
        .into_bytes();
        let get2 = ControlRequest::Get {
            sha256: sha,
            offset: (CHUNK_SIZE * 2) as u32,
        }
        .encode()
        .unwrap()
        .into_bytes();

        // Run blocking control calls on a dedicated thread (just like Listener::serve).
        let svc_c = Arc::clone(&svc);
        let enr_c = enr.clone();
        let wrong_c = wrong_enr.clone();
        let cb1 = check_bytes.clone();
        let g0 = get0.clone();
        let g1 = get1.clone();
        let g2 = get2.clone();
        let signed_c = signed.clone();
        tokio::task::spawn_blocking(move || {
            // 1. Unenrolled host gets `au1 none`.
            let mut wrong_ctl = (svc_c.control_for(wrong_c))();
            let r = ControlResponse::decode(&wrong_ctl(&cb1).unwrap()).unwrap();
            assert_eq!(r, ControlResponse::None);

            // 2. Enrolled host gets Offer, fetches chunk 0 (populating 2s block cache).
            let mut ctl = (svc_c.control_for(enr_c.clone()))();
            let offer = ControlResponse::decode(&ctl(&cb1).unwrap()).unwrap();
            assert_eq!(offer, ControlResponse::Offer(signed_c.clone()));
            let c0 = ControlResponse::decode(&ctl(&g0).unwrap()).unwrap();
            assert!(matches!(c0, ControlResponse::Data { offset: 0, .. }));

            // 3. Separate session without check gets Gone (no cross-session grant).
            let mut ctl2 = (svc_c.control_for(enr_c.clone()))();
            let no_grant = ControlResponse::decode(&ctl2(&g0).unwrap()).unwrap();
            assert_eq!(no_grant, ControlResponse::Gone);

            // 4. Hold policy invalidates cache immediately -> chunk 1 returns Gone!
            svc_c
                .handle
                .block_on(svc_c.policy(
                    enr_c.clone(),
                    Policy::Auto,
                    Policy::Hold,
                    Principal::User(1),
                ))
                .unwrap();
            let after_hold = ControlResponse::decode(&ctl(&g1).unwrap()).unwrap();
            assert_eq!(after_hold, ControlResponse::Gone);

            // 5. Return policy to Auto, re-authorize, fetch chunk 0, then WITHDRAW
            //    release mid-transfer -> cached block invalidated -> chunk 1 returns Gone!
            svc_c
                .handle
                .block_on(svc_c.policy(enr_c, Policy::Hold, Policy::Auto, Principal::User(1)))
                .unwrap();
            let offer2 = ControlResponse::decode(&ctl(&cb1).unwrap()).unwrap();
            assert_eq!(offer2, ControlResponse::Offer(signed_c));
            let c0_again = ControlResponse::decode(&ctl(&g0).unwrap()).unwrap();
            assert!(matches!(c0_again, ControlResponse::Data { offset: 0, .. }));
            svc_c
                .handle
                .block_on(svc_c.patch(
                    rel_id,
                    Stage::Active,
                    Some(Stage::Withdrawn),
                    None,
                    Principal::User(1),
                ))
                .unwrap();
            let after_withdraw = ControlResponse::decode(&ctl(&g1).unwrap()).unwrap();
            assert_eq!(after_withdraw, ControlResponse::Gone);
            // Subsequent get2 also returns Gone (grant cleared!).
            let after_clear = ControlResponse::decode(&ctl(&g2).unwrap()).unwrap();
            assert_eq!(after_clear, ControlResponse::Gone);
        })
        .await
        .unwrap();

        drop(svc);
        drop(store);
        test_db.drop_db().await;
    }
}
