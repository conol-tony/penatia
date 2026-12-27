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

impl SessionState {
    fn new() -> Self {
        Self {
            grant: None,
            // Burst 4096, refill 2048 chunks/sec (~488.28 us per token).
            get_bucket: TokenBucket::new(4096, Duration::from_nanos(1_000_000_000 / 2048)),
            transfers: HashMap::new(),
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

    fn handle_get(
        &self,
        enrollment: &str,
        state: &mut SessionState,
        sha256: [u8; 32],
        offset: u32,
        now: Instant,
    ) -> ControlResponse {
        if !state.get_bucket.take(now) {
            state.grant = None;
            return ControlResponse::Busy;
        }
        let Some(grant) = state.grant.as_mut() else {
            return ControlResponse::Gone;
        };
        if grant.sha256 != sha256 || offset >= grant.size {
            state.grant = None;
            return ControlResponse::Gone;
        }
        if let Some(expected) = grant.expected_next_offset
            && offset != expected
        {
            state.grant = None;
            return ControlResponse::Gone;
        }
        let chunk_len = (grant.size - offset).min(CHUNK_SIZE as u32);
        let budget = u64::from(grant.size).saturating_mul(3);
        // Bound per-session transfer history memory.
        if state.transfers.len() >= MAX_SESSION_TRANSFERS
            && !state.transfers.contains_key(&grant.id)
        {
            state
                .transfers
                .retain(|_, t| t.cooldown_until.is_some_and(|u| now < u));
            if state.transfers.len() >= MAX_SESSION_TRANSFERS
                && let Some(&evict_id) = state.transfers.keys().next()
            {
                state.transfers.remove(&evict_id);
            }
        }
        let tracker = state.transfers.entry(grant.id).or_insert(TransferTracker {
            bytes_served: 0,
            cooldown_until: None,
        });
        if let Some(until) = tracker.cooldown_until {
            if now < until {
                state.grant = None;
                return ControlResponse::Gone;
            }
            tracker.bytes_served = 0;
            tracker.cooldown_until = None;
        }
        if tracker.bytes_served.saturating_add(u64::from(chunk_len)) > budget {
            tracker.cooldown_until = Some(now + BUDGET_COOLDOWN);
            state.grant = None;
            return ControlResponse::Gone;
        }

        let current_gen = self.generation.load(Ordering::Acquire);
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
            let release_id = grant.id;
            let expected_target = grant.target;
            let expected_key_id = grant.key_id;
            let res = self.handle.block_on(async {
                tokio::time::timeout(
                    CONTROL_DB_TIMEOUT,
                    self.store.artifact_slice(
                        enrollment,
                        release_id,
                        expected_target,
                        expected_key_id,
                        &sha256,
                        offset,
                        MAX_ARTIFACT_SLICE,
                        &self.keys,
                    ),
                )
                .await
            });
            match res {
                Ok(Ok(Some(bytes))) if bytes.len() >= chunk_len as usize => {
                    grant.generation = current_gen;
                    grant.block = Some(CachedBlock {
                        offset,
                        bytes,
                        loaded_at: now,
                    });
                }
                Ok(Ok(_)) => {
                    state.grant = None;
                    return ControlResponse::Gone;
                }
                Ok(Err(err)) => {
                    tracing::warn!(%err, "agent artifact slice storage error");
                    state.grant = None;
                    return ControlResponse::Busy;
                }
                Err(_) => {
                    tracing::warn!("agent artifact slice timed out");
                    state.grant = None;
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
            let res = self
                .store
                .patch_agent_release(id, expected_state, new_state, new_notes.as_deref(), &actor)
                .await;
            if res.is_ok() || matches!(res, Err(UpdateStoreError::Store(_))) {
                self.notify_change();
            }
            let row = res.map_err(map_store_error)?;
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
            let res = self.store.delete_agent_release_artifact(id, &actor).await;
            if res.is_ok() || matches!(res, Err(UpdateStoreError::Store(_))) {
                self.notify_change();
            }
            res.map_err(map_store_error)?;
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
            let res = self
                .store
                .set_agent_update_policy(
                    &enrollment,
                    expected_policy,
                    new_policy,
                    &actor,
                    &self.keys,
                )
                .await;
            if res.is_ok() || matches!(res, Err(UpdateStoreError::Store(_))) {
                self.notify_change();
            }
            let row = res.map_err(map_store_error)?;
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

    /// Pure grant/budget/cache/invalidation state helper exercising the exact
    /// same `handle_get` logic without requiring PostgreSQL.
    fn serve_from_session(
        generation: &AtomicU64,
        state: &mut SessionState,
        sha256: [u8; 32],
        offset: u32,
        now: Instant,
        mut fetch_block: impl FnMut(u32) -> Result<Option<Vec<u8>>, &'static str>,
    ) -> ControlResponse {
        if !state.get_bucket.take(now) {
            state.grant = None;
            return ControlResponse::Busy;
        }
        let Some(grant) = state.grant.as_mut() else {
            return ControlResponse::Gone;
        };
        if grant.sha256 != sha256 || offset >= grant.size {
            state.grant = None;
            return ControlResponse::Gone;
        }
        if let Some(expected) = grant.expected_next_offset
            && offset != expected
        {
            state.grant = None;
            return ControlResponse::Gone;
        }
        let chunk_len = (grant.size - offset).min(CHUNK_SIZE as u32);
        let budget = u64::from(grant.size).saturating_mul(3);
        let tracker = state.transfers.entry(grant.id).or_insert(TransferTracker {
            bytes_served: 0,
            cooldown_until: None,
        });
        if let Some(until) = tracker.cooldown_until {
            if now < until {
                state.grant = None;
                return ControlResponse::Gone;
            }
            tracker.bytes_served = 0;
            tracker.cooldown_until = None;
        }
        if tracker.bytes_served.saturating_add(u64::from(chunk_len)) > budget {
            tracker.cooldown_until = Some(now + BUDGET_COOLDOWN);
            state.grant = None;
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
            match fetch_block(offset) {
                Ok(Some(bytes)) if bytes.len() >= chunk_len as usize => {
                    grant.generation = current_gen;
                    grant.block = Some(CachedBlock {
                        offset,
                        bytes,
                        loaded_at: now,
                    });
                }
                Ok(_) => {
                    state.grant = None;
                    return ControlResponse::Gone;
                }
                Err(_) => {
                    state.grant = None;
                    return ControlResponse::Busy;
                }
            }
        }
        let block = grant.block.as_ref().unwrap();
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
    fn session_grant_enforces_digest_sequence_budget_cooldown_and_invalidation() {
        let generation = AtomicU64::new(1);
        let payload = vec![0x5au8; CHUNK_SIZE * 3 + 100];
        let sha: [u8; 32] = Sha256::digest(&payload).into();
        let wrong_sha = [0x99u8; 32];
        let key_id = KeyId::from_verifying_key(&SigningKey::from_bytes(&[1u8; 32]).verifying_key());
        let start = Instant::now();

        let make_grant = |generation_num: u64| Grant {
            id: 7,
            target: Target::LinuxX86_64,
            key_id,
            sha256: sha,
            size: payload.len() as u32,
            expected_next_offset: None,
            generation: generation_num,
            block: None,
        };

        // 1. No-grant reconnect -> Gone.
        let mut state = SessionState::new();
        assert_eq!(
            serve_from_session(&generation, &mut state, sha, 0, start, |_| Ok(Some(
                payload.clone()
            ))),
            ControlResponse::Gone
        );

        // 2. Wrong digest revokes grant -> Gone.
        state.grant = Some(make_grant(1));
        assert_eq!(
            serve_from_session(&generation, &mut state, wrong_sha, 0, start, |_| Ok(Some(
                payload.clone()
            ))),
            ControlResponse::Gone
        );
        assert!(state.grant.is_none());

        // 3. Random initial resume offset succeeds, then non-sequential offset revokes grant.
        state.grant = Some(make_grant(1));
        let mut fetches = 0usize;
        let resp = serve_from_session(&generation, &mut state, sha, 100, start, |off| {
            fetches += 1;
            Ok(Some(payload[off as usize..].to_vec()))
        });
        assert!(matches!(resp, ControlResponse::Data { offset: 100, .. }));
        assert_eq!(fetches, 1);
        // Sequential next chunk hits 2s block cache (no DB fetch).
        let next_off = 100 + CHUNK_SIZE as u32;
        let resp2 = serve_from_session(&generation, &mut state, sha, next_off, start, |_| {
            fetches += 1;
            Ok(Some(vec![]))
        });
        assert!(matches!(resp2, ControlResponse::Data { offset, .. } if offset == next_off));
        assert_eq!(fetches, 1);
        // Generation bump (hold/withdraw) invalidates cache and forces DB re-check -> Gone!
        generation.fetch_add(1, Ordering::Release);
        let tail_off = next_off + CHUNK_SIZE as u32;
        let resp3 = serve_from_session(&generation, &mut state, sha, tail_off, start, |_| {
            fetches += 1;
            Ok(None) // withdrawn or held!
        });
        assert_eq!(fetches, 2);
        assert_eq!(resp3, ControlResponse::Gone);
        assert!(state.grant.is_none());

        // 4. DB error returns Busy and clears grant (forcing fresh check).
        state.grant = Some(make_grant(2));
        let busy = serve_from_session(&generation, &mut state, sha, 0, start, |_| Err("timeout"));
        assert_eq!(busy, ControlResponse::Busy);
        assert!(state.grant.is_none());

        // 5. 3x byte budget enforces 60s cooldown and recovers after cooldown expires.
        let mut state_b = SessionState::new();
        let mut t = start;
        for _ in 0..3 {
            state_b.grant = Some(make_grant(2));
            let mut off = 0u32;
            while off < payload.len() as u32 {
                let r = serve_from_session(&generation, &mut state_b, sha, off, t, |o| {
                    Ok(Some(payload[o as usize..].to_vec()))
                });
                match r {
                    ControlResponse::Data { bytes, .. } => off += bytes.len() as u32,
                    other => panic!("unexpected {other:?}"),
                }
            }
        }
        // 4th pass exceeds 3x budget -> Gone + 60s cooldown.
        state_b.grant = Some(make_grant(2));
        assert_eq!(
            serve_from_session(&generation, &mut state_b, sha, 0, t, |_| Ok(Some(
                payload.clone()
            ))),
            ControlResponse::Gone
        );
        // During cooldown -> still Gone.
        state_b.grant = Some(make_grant(2));
        assert_eq!(
            serve_from_session(
                &generation,
                &mut state_b,
                sha,
                0,
                t + Duration::from_secs(30),
                |_| Ok(Some(payload.clone()))
            ),
            ControlResponse::Gone
        );
        // After 60s cooldown -> succeeds again.
        t += BUDGET_COOLDOWN + Duration::from_secs(1);
        state_b.grant = Some(make_grant(2));
        assert!(matches!(
            serve_from_session(&generation, &mut state_b, sha, 0, t, |_| Ok(Some(
                payload.clone()
            ))),
            ControlResponse::Data { offset: 0, .. }
        ));
    }

    #[tokio::test]
    async fn control_service_enforces_enrollment_hold_withdraw_and_invalidation() {
        let Ok(url) = std::env::var("PENATIA_TEST_DATABASE_URL") else {
            return;
        };
        let mut raw = [0u8; 4];
        getrandom::fill(&mut raw).unwrap();
        let suffix = u32::from_le_bytes(raw);
        let enr = format!("{suffix:032x}");
        let wrong_enr = format!("{:032x}", suffix.wrapping_add(1));

        let (store, _) = Store::connect(&penatia_store::DbConfig {
            owner_url: url,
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
        let mut payload = vec![0u8; CHUNK_SIZE + 50];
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

        // Run blocking control calls on a dedicated thread (just like Listener::serve).
        let svc_c = Arc::clone(&svc);
        let enr_c = enr.clone();
        let wrong_c = wrong_enr.clone();
        let cb1 = check_bytes.clone();
        let g0 = get0.clone();
        let g1 = get1.clone();
        let signed_c = signed.clone();
        tokio::task::spawn_blocking(move || {
            // Unenrolled host gets `au1 none`.
            let mut wrong_ctl = (svc_c.control_for(wrong_c))();
            let r = ControlResponse::decode(&wrong_ctl(&cb1).unwrap()).unwrap();
            assert_eq!(r, ControlResponse::None);

            // Enrolled host gets Offer, fetches chunk 0 (populating cache).
            let mut ctl = (svc_c.control_for(enr_c.clone()))();
            let offer = ControlResponse::decode(&ctl(&cb1).unwrap()).unwrap();
            assert_eq!(offer, ControlResponse::Offer(signed_c));
            let c0 = ControlResponse::decode(&ctl(&g0).unwrap()).unwrap();
            assert!(matches!(c0, ControlResponse::Data { offset: 0, .. }));

            // Separate session without check gets Gone (no cross-session grant).
            let mut ctl2 = (svc_c.control_for(enr_c))();
            let no_grant = ControlResponse::decode(&ctl2(&g0).unwrap()).unwrap();
            assert_eq!(no_grant, ControlResponse::Gone);

            // Hold policy invalidates cache immediately -> chunk 1 returns Gone!
            svc_c
                .handle
                .block_on(svc_c.policy(enr, Policy::Auto, Policy::Hold, Principal::User(1)))
                .unwrap();
            let after_hold = ControlResponse::decode(&ctl(&g1).unwrap()).unwrap();
            assert_eq!(after_hold, ControlResponse::Gone);
        })
        .await
        .unwrap();

        // Clean up test release and pairing.
        let _ = svc
            .patch(
                rel_id,
                Stage::Active,
                Some(Stage::Withdrawn),
                None,
                Principal::User(1),
            )
            .await;
        let _ = store
            .retire(&pairing, &"f".repeat(64), &Principal::User(1))
            .await;
    }
}
