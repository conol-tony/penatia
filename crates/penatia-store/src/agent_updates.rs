//! PostgreSQL persistence for signed `penatia-agent` releases, per-enrollment
//! rollout policy/status, chunked artifact slicing, and append-only audit.

use std::collections::HashMap;

use penatia_core::model::UnixMillis;
use penatia_wire::release::{
    Candidate, Check, KeyId, Manifest, Mode, Policy, ReasonCode, ReleaseKeys, SignedRelease, Stage,
    Target, UpdateState, Version, decode_signature_hex, select, verify_artifact, verify_manifest,
};
use tokio_postgres::error::SqlState;

use crate::{Store, StoreError};

/// Maximum slice returned per `artifact_slice` query (256 × 690-byte chunks).
pub const MAX_ARTIFACT_SLICE: u32 = 176_640;
/// Maximum notes length in Unicode scalar values.
pub const MAX_NOTES_CHARS: usize = 2000;
/// Maximum audit detail length in UTF-8 bytes.
const MAX_AUDIT_DETAIL_BYTES: usize = 512;

#[derive(Debug, thiserror::Error)]
pub enum UpdateStoreError {
    #[error("{0}")]
    Missing(String),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Invalid(String),
    #[error("store: {0}")]
    Store(#[from] StoreError),
}

impl From<tokio_postgres::Error> for UpdateStoreError {
    fn from(err: tokio_postgres::Error) -> Self {
        Self::Store(StoreError::Database(err))
    }
}

impl From<deadpool_postgres::PoolError> for UpdateStoreError {
    fn from(err: deadpool_postgres::PoolError) -> Self {
        Self::Store(StoreError::from(err))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseRow {
    pub id: i64,
    pub version: Version,
    pub target: Target,
    pub size: u32,
    pub sha256: String,
    pub manifest: String,
    pub signature: String,
    pub key_id: KeyId,
    pub state: Stage,
    pub notes: String,
    pub created_at: UnixMillis,
    pub created_by: String,
    pub deleted_at: Option<UnixMillis>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusRow {
    pub enrollment: String,
    pub policy: Policy,
    pub version: Option<Version>,
    pub target: Option<Target>,
    pub key_ids: Vec<KeyId>,
    pub mode: Option<Mode>,
    pub state: Option<UpdateState>,
    pub subject: Option<Version>,
    pub code: Option<ReasonCode>,
    pub offered: Option<i64>,
    pub last_check_at: Option<UnixMillis>,
    pub changed_at: Option<UnixMillis>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FleetRow {
    pub enrollment: String,
    pub instance: String,
    pub device_id: Option<i64>,
    pub name: String,
    pub version: Option<Version>,
    pub target: Option<Target>,
    pub key_ids: Vec<KeyId>,
    pub mode: Option<Mode>,
    pub policy: Policy,
    pub state: Option<UpdateState>,
    pub subject: Option<Version>,
    pub code: Option<ReasonCode>,
    pub offered_version: Option<Version>,
    pub eligible_version: Option<Version>,
    pub last_check_at: Option<UnixMillis>,
    pub changed_at: Option<UnixMillis>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditRow {
    pub seq: i64,
    pub at: UnixMillis,
    pub principal: String,
    pub op: String,
    pub release_id: Option<i64>,
    pub enrollment: Option<String>,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthorizedRelease {
    pub id: i64,
    pub signed: SignedRelease,
    pub key_id: KeyId,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckDecision {
    pub policy: Policy,
    pub offer: Option<AuthorizedRelease>,
}

fn corrupt(msg: impl Into<String>) -> UpdateStoreError {
    UpdateStoreError::Store(StoreError::Corrupt(msg.into()))
}

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn parse_key_ids_csv(raw: Option<&str>) -> Result<Vec<KeyId>, UpdateStoreError> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    if raw.is_empty() || raw == "-" {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for part in raw.split(',') {
        let id: KeyId = part
            .parse()
            .map_err(|_| corrupt(format!("invalid key_id `{part}`")))?;
        out.push(id);
    }
    Ok(out)
}

fn format_key_ids_csv(ids: &[KeyId]) -> Option<String> {
    if ids.is_empty() {
        None
    } else {
        Some(
            ids.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(","),
        )
    }
}

fn decode_release_row(row: &tokio_postgres::Row) -> Result<ReleaseRow, UpdateStoreError> {
    let id: i64 = row.get(0);
    let major: i64 = row.get(1);
    let minor: i64 = row.get(2);
    let patch: i64 = row.get(3);
    let os: &str = row.get(4);
    let arch: &str = row.get(5);
    let size: i32 = row.get(6);
    let sha256: String = row.get(7);
    let manifest: String = row.get(8);
    let signature: String = row.get(9);
    let key_id_str: &str = row.get(10);
    let state_str: &str = row.get(11);
    let notes: String = row.get(12);
    let created_at: i64 = row.get(13);
    let created_by: String = row.get(14);
    let deleted_at: Option<i64> = row.get(15);

    let version = Version::from_i64(major, minor, patch)
        .map_err(|_| corrupt(format!("release {id} version")))?;
    let target = Target::from_os_arch(os, arch)
        .map_err(|_| corrupt(format!("release {id} target {os}-{arch}")))?;
    let size = u32::try_from(size).map_err(|_| corrupt(format!("release {id} size")))?;
    let key_id: KeyId = key_id_str
        .parse()
        .map_err(|_| corrupt(format!("release {id} key_id")))?;
    let state: Stage = state_str
        .parse()
        .map_err(|_| corrupt(format!("release {id} state `{state_str}`")))?;

    Ok(ReleaseRow {
        id,
        version,
        target,
        size,
        sha256,
        manifest,
        signature,
        key_id,
        state,
        notes,
        created_at,
        created_by,
        deleted_at,
    })
}

fn verify_stored_release(row: &ReleaseRow, keys: &ReleaseKeys) -> Option<(SignedRelease, KeyId)> {
    let manifest = Manifest::decode(&row.manifest).ok()?;
    let signature = decode_signature_hex(&row.signature).ok()?;
    if manifest.version != row.version
        || manifest.target != row.target
        || manifest.size != row.size
        || hex::encode(manifest.sha256) != row.sha256
    {
        return None;
    }
    let signed = SignedRelease {
        manifest,
        signature,
    };
    let verified_key = verify_manifest(keys, &signed).ok()?;
    if verified_key != row.key_id {
        return None;
    }
    Some((signed, verified_key))
}

const RELEASE_COLS: &str = "id, major, minor, patch, os, arch, size, sha256, manifest, \
    signature, key_id, state, notes, \
    (extract(epoch FROM created_at) * 1000)::bigint, created_by, \
    (extract(epoch FROM deleted_at) * 1000)::bigint";

const RELEASE_COLS_R: &str = "r.id, r.major, r.minor, r.patch, r.os, r.arch, r.size, r.sha256, \
    r.manifest, r.signature, r.key_id, r.state, r.notes, \
    (extract(epoch FROM r.created_at) * 1000)::bigint, r.created_by, \
    (extract(epoch FROM r.deleted_at) * 1000)::bigint";

impl Store {
    /// Insert an immutable signed release, its exact binary bytes, and a
    /// `publish` audit entry in one transaction.
    pub async fn publish_agent_release(
        &self,
        signed: &SignedRelease,
        bytes: &[u8],
        key_id: KeyId,
        notes: &str,
        actor: &str,
    ) -> Result<ReleaseRow, UpdateStoreError> {
        verify_artifact(&signed.manifest, bytes)
            .map_err(|e| UpdateStoreError::Invalid(e.to_string()))?;
        self.publish_agent_release_verified(signed, bytes, key_id, notes, actor)
            .await
    }

    /// Insert a release whose binary bytes were already verified off-thread
    /// with [`verify_artifact`]. Avoids re-hashing up to 32 MiB synchronously
    /// on the async executor while still checking exact size and header.
    pub async fn publish_agent_release_verified(
        &self,
        signed: &SignedRelease,
        bytes: &[u8],
        key_id: KeyId,
        notes: &str,
        actor: &str,
    ) -> Result<ReleaseRow, UpdateStoreError> {
        if notes.chars().count() > MAX_NOTES_CHARS {
            return Err(UpdateStoreError::Invalid(format!(
                "notes must be at most {MAX_NOTES_CHARS} characters"
            )));
        }
        if bytes.len() != signed.manifest.size as usize {
            return Err(UpdateStoreError::Invalid(
                "artifact size does not match manifest".into(),
            ));
        }
        penatia_wire::release::check_executable_header(signed.manifest.target, bytes)
            .map_err(|e| UpdateStoreError::Invalid(e.to_string()))?;

        let major = i64::from(signed.manifest.version.major());
        let minor = i64::from(signed.manifest.version.minor());
        let patch = i64::from(signed.manifest.version.patch());
        let os = signed.manifest.target.os();
        let arch = signed.manifest.target.arch();
        let size = i32::try_from(signed.manifest.size)
            .map_err(|_| UpdateStoreError::Invalid("size out of range".into()))?;
        let sha256 = hex::encode(signed.manifest.sha256);
        let manifest_text = signed.manifest.encode();
        let signature_hex = hex::encode(signed.signature);
        let key_id_text = key_id.to_string();

        let mut client = self.app.get().await?;
        let tx = client.transaction().await?;
        let sql = format!(
            "INSERT INTO app.agent_releases
                 (major, minor, patch, os, arch, size, sha256, manifest, signature, key_id, notes, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
             RETURNING {RELEASE_COLS}"
        );
        let row = match tx
            .query_one(
                &sql,
                &[
                    &major,
                    &minor,
                    &patch,
                    &os,
                    &arch,
                    &size,
                    &sha256,
                    &manifest_text,
                    &signature_hex,
                    &key_id_text,
                    &notes,
                    &actor,
                ],
            )
            .await
        {
            Ok(row) => row,
            Err(err) if err.code() == Some(&SqlState::UNIQUE_VIOLATION) => {
                return Err(UpdateStoreError::Conflict(format!(
                    "release {} for {} already exists",
                    signed.manifest.version, signed.manifest.target
                )));
            }
            Err(err) => return Err(err.into()),
        };
        let release = decode_release_row(&row)?;
        tx.execute(
            "INSERT INTO app.agent_release_artifacts (release_id, size, bytes)
             VALUES ($1, $2, $3)",
            &[&release.id, &size, &bytes],
        )
        .await?;
        let detail = format!(
            "{} {} key={} sha256={}",
            release.version,
            release.target,
            release.key_id,
            &release.sha256[..16]
        );
        tx.execute(
            "INSERT INTO app.agent_update_audit (principal, op, release_id, detail)
             VALUES ($1, 'publish', $2, $3)",
            &[
                &actor,
                &release.id,
                &truncate_utf8(&detail, MAX_AUDIT_DETAIL_BYTES),
            ],
        )
        .await?;
        tx.commit().await?;
        Ok(release)
    }

    /// List release metadata (never loads binary blobs). Excludes deleted
    /// releases unless `include_deleted` is true.
    pub async fn list_agent_releases(
        &self,
        include_deleted: bool,
    ) -> Result<Vec<ReleaseRow>, UpdateStoreError> {
        let client = self.app.get().await?;
        let where_clause = if include_deleted {
            ""
        } else {
            "WHERE deleted_at IS NULL"
        };
        let sql = format!(
            "SELECT {RELEASE_COLS} FROM app.agent_releases {where_clause}
             ORDER BY major DESC, minor DESC, patch DESC, os ASC, arch ASC, id DESC"
        );
        let rows = client.query(&sql, &[]).await?;
        rows.iter().map(decode_release_row).collect()
    }

    pub async fn get_agent_release(&self, id: i64) -> Result<Option<ReleaseRow>, UpdateStoreError> {
        let client = self.app.get().await?;
        let sql = format!("SELECT {RELEASE_COLS} FROM app.agent_releases WHERE id = $1");
        let row = client.query_opt(&sql, &[&id]).await?;
        row.as_ref().map(decode_release_row).transpose()
    }

    /// Update release stage and/or notes with optimistic state check and
    /// same-transaction audit.
    pub async fn patch_agent_release(
        &self,
        id: i64,
        expected_state: Stage,
        new_state: Option<Stage>,
        new_notes: Option<&str>,
        actor: &str,
    ) -> Result<ReleaseRow, UpdateStoreError> {
        if new_state.is_none() && new_notes.is_none() {
            return Err(UpdateStoreError::Invalid(
                "at least one of state or notes must be provided".into(),
            ));
        }
        if let Some(notes) = new_notes
            && notes.chars().count() > MAX_NOTES_CHARS
        {
            return Err(UpdateStoreError::Invalid(format!(
                "notes must be at most {MAX_NOTES_CHARS} characters"
            )));
        }

        let mut client = self.app.get().await?;
        let tx = client.transaction().await?;
        let lock_sql =
            format!("SELECT {RELEASE_COLS} FROM app.agent_releases WHERE id = $1 FOR UPDATE");
        let Some(row) = tx.query_opt(&lock_sql, &[&id]).await? else {
            return Err(UpdateStoreError::Missing("release not found".into()));
        };
        let current = decode_release_row(&row)?;
        if current.deleted_at.is_some() {
            return Err(UpdateStoreError::Missing("release has been deleted".into()));
        }
        if current.state != expected_state {
            return Err(UpdateStoreError::Conflict(format!(
                "expected release state {}, found {}",
                expected_state, current.state
            )));
        }
        let target_state = match new_state {
            Some(next) if next != current.state => {
                if !current.state.can_transition_to(next) {
                    return Err(UpdateStoreError::Conflict(format!(
                        "cannot transition release from {} to {}",
                        current.state, next
                    )));
                }
                next
            }
            Some(_) => {
                return Err(UpdateStoreError::Invalid(
                    "new state matches current state".into(),
                ));
            }
            None => current.state,
        };
        let target_notes = new_notes.unwrap_or(&current.notes);

        let update_sql = format!(
            "UPDATE app.agent_releases SET state = $2, notes = $3
             WHERE id = $1
             RETURNING {RELEASE_COLS}"
        );
        let updated = decode_release_row(
            &tx.query_one(&update_sql, &[&id, &target_state.as_str(), &target_notes])
                .await?,
        )?;

        if target_state != current.state {
            let detail = format!("{}->{}", current.state, target_state);
            tx.execute(
                "INSERT INTO app.agent_update_audit (principal, op, release_id, detail)
                 VALUES ($1, 'state', $2, $3)",
                &[&actor, &id, &detail],
            )
            .await?;
        }
        if let Some(notes) = new_notes
            && notes != current.notes
        {
            let detail = format!("notes_chars={}", notes.chars().count());
            tx.execute(
                "INSERT INTO app.agent_update_audit (principal, op, release_id, detail)
                 VALUES ($1, 'notes', $2, $3)",
                &[&actor, &id, &detail],
            )
            .await?;
        }

        tx.commit().await?;
        Ok(updated)
    }

    /// Delete the binary artifact of a `draft` or `withdrawn` release while
    /// preserving its metadata row so the `(os, arch, version)` can never be
    /// reused with different bytes.
    pub async fn delete_agent_release_artifact(
        &self,
        id: i64,
        actor: &str,
    ) -> Result<(), UpdateStoreError> {
        let mut client = self.app.get().await?;
        let tx = client.transaction().await?;
        let lock_sql =
            format!("SELECT {RELEASE_COLS} FROM app.agent_releases WHERE id = $1 FOR UPDATE");
        let Some(row) = tx.query_opt(&lock_sql, &[&id]).await? else {
            return Err(UpdateStoreError::Missing("release not found".into()));
        };
        let release = decode_release_row(&row)?;
        if release.deleted_at.is_some() {
            return Err(UpdateStoreError::Missing("release already deleted".into()));
        }
        if !release.state.can_delete_artifact() {
            return Err(UpdateStoreError::Conflict(format!(
                "cannot delete {} release; withdraw it first",
                release.state
            )));
        }
        tx.execute(
            "DELETE FROM app.agent_release_artifacts WHERE release_id = $1",
            &[&id],
        )
        .await?;
        tx.execute(
            "UPDATE app.agent_releases SET deleted_at = now() WHERE id = $1",
            &[&id],
        )
        .await?;
        let detail = format!(
            "{} {} from={}",
            release.version, release.target, release.state
        );
        tx.execute(
            "INSERT INTO app.agent_update_audit (principal, op, release_id, detail)
             VALUES ($1, 'delete', $2, $3)",
            &[&actor, &id, &truncate_utf8(&detail, MAX_AUDIT_DETAIL_BYTES)],
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Active enrolled host computers with their policy, last reported status,
    /// last offered version, and currently eligible version.
    pub async fn agent_update_fleet(
        &self,
        gateway_keys: &ReleaseKeys,
    ) -> Result<Vec<FleetRow>, UpdateStoreError> {
        let client = self.app.get().await?;
        let rows = client
            .query(
                "SELECT p.enrollment, p.instance, d.id, p.name,
                        COALESCE(s.policy, 'auto'),
                        s.version, s.os, s.arch, s.key_ids, s.mode, s.state, s.subject, s.code,
                        r.major, r.minor, r.patch,
                        (extract(epoch FROM s.last_check_at) * 1000)::bigint,
                        (extract(epoch FROM s.changed_at) * 1000)::bigint
                 FROM app.pairings p
                 LEFT JOIN app.agent_update_status s ON s.enrollment = p.enrollment
                 LEFT JOIN app.devices d
                   ON d.plugin_id = p.instance
                  AND d.key = 'host'
                  AND d.lifecycle <> 'removed'
                 LEFT JOIN app.agent_releases r ON r.id = s.offered
                 WHERE p.credential IS NOT NULL
                   AND p.release_token IS NULL
                   AND p.instance = 'dev.conol.host@' || p.enrollment
                 ORDER BY p.name ASC, p.enrollment ASC",
                &[],
            )
            .await?;

        let live_releases = client
            .query(
                &format!(
                    "SELECT {RELEASE_COLS} FROM app.agent_releases r
                     WHERE r.deleted_at IS NULL
                       AND r.state IN ('canary', 'active')
                       AND EXISTS (
                           SELECT 1 FROM app.agent_release_artifacts a
                           WHERE a.release_id = r.id
                       )"
                ),
                &[],
            )
            .await?;
        let mut candidates = Vec::new();
        for rel_row in &live_releases {
            let rel = decode_release_row(rel_row)?;
            if verify_stored_release(&rel, gateway_keys).is_some() {
                candidates.push(Candidate {
                    id: rel.id,
                    version: rel.version,
                    target: rel.target,
                    stage: rel.state,
                    key_id: rel.key_id,
                });
            }
        }
        let gw_ids = gateway_keys.key_ids();

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(decode_fleet_row(&row, &candidates, &gw_ids)?);
        }
        Ok(out)
    }

    /// Update a host enrollment's rollout policy with optimistic expectation
    /// and same-transaction audit. Locks the active host pairing first.
    pub async fn set_agent_update_policy(
        &self,
        enrollment: &str,
        expected_policy: Policy,
        new_policy: Policy,
        actor: &str,
        gateway_keys: &ReleaseKeys,
    ) -> Result<FleetRow, UpdateStoreError> {
        let mut client = self.app.get().await?;
        let tx = client.transaction().await?;

        let pairing = tx
            .query_opt(
                "SELECT enrollment FROM app.pairings
                 WHERE enrollment = $1
                   AND credential IS NOT NULL
                   AND release_token IS NULL
                   AND instance = 'dev.conol.host@' || enrollment
                 FOR UPDATE",
                &[&enrollment],
            )
            .await?;
        if pairing.is_none() {
            return Err(UpdateStoreError::Missing(
                "active host enrollment not found".into(),
            ));
        }
        tx.execute(
            "INSERT INTO app.agent_update_status (enrollment)
             VALUES ($1) ON CONFLICT (enrollment) DO NOTHING",
            &[&enrollment],
        )
        .await?;
        let current_str: String = tx
            .query_one(
                "SELECT policy FROM app.agent_update_status WHERE enrollment = $1 FOR UPDATE",
                &[&enrollment],
            )
            .await?
            .get(0);
        let current_policy: Policy = current_str
            .parse()
            .map_err(|_| corrupt(format!("policy `{current_str}`")))?;
        if current_policy != expected_policy {
            return Err(UpdateStoreError::Conflict(format!(
                "expected policy {expected_policy}, found {current_policy}"
            )));
        }
        if new_policy != current_policy {
            tx.execute(
                "UPDATE app.agent_update_status
                 SET policy = $2, changed_at = now()
                 WHERE enrollment = $1",
                &[&enrollment, &new_policy.as_str()],
            )
            .await?;
            let detail = format!("{current_policy}->{new_policy}");
            tx.execute(
                "INSERT INTO app.agent_update_audit (principal, op, enrollment, detail)
                 VALUES ($1, 'policy', $2, $3)",
                &[&actor, &enrollment, &detail],
            )
            .await?;
        }

        // Read the updated fleet row on the SAME transaction/client so we
        // never check out a second pool connection while holding one.
        let fleet_row = tx
            .query_opt(
                "SELECT p.enrollment, p.instance, d.id, p.name,
                        COALESCE(s.policy, 'auto'),
                        s.version, s.os, s.arch, s.key_ids, s.mode, s.state, s.subject, s.code,
                        r.major, r.minor, r.patch,
                        (extract(epoch FROM s.last_check_at) * 1000)::bigint,
                        (extract(epoch FROM s.changed_at) * 1000)::bigint
                 FROM app.pairings p
                 LEFT JOIN app.agent_update_status s ON s.enrollment = p.enrollment
                 LEFT JOIN app.devices d
                   ON d.plugin_id = p.instance
                  AND d.key = 'host'
                  AND d.lifecycle <> 'removed'
                 LEFT JOIN app.agent_releases r ON r.id = s.offered
                 WHERE p.enrollment = $1
                   AND p.credential IS NOT NULL
                   AND p.release_token IS NULL
                   AND p.instance = 'dev.conol.host@' || p.enrollment",
                &[&enrollment],
            )
            .await?
            .ok_or_else(|| UpdateStoreError::Missing("active host enrollment not found".into()))?;

        let live_releases = tx
            .query(
                &format!(
                    "SELECT {RELEASE_COLS} FROM app.agent_releases r
                     WHERE r.deleted_at IS NULL
                       AND r.state IN ('canary', 'active')
                       AND EXISTS (
                           SELECT 1 FROM app.agent_release_artifacts a
                           WHERE a.release_id = r.id
                       )"
                ),
                &[],
            )
            .await?;
        let mut candidates = Vec::new();
        for rel_row in &live_releases {
            let rel = decode_release_row(rel_row)?;
            if verify_stored_release(&rel, gateway_keys).is_some() {
                candidates.push(Candidate {
                    id: rel.id,
                    version: rel.version,
                    target: rel.target,
                    stage: rel.state,
                    key_id: rel.key_id,
                });
            }
        }
        let gw_ids = gateway_keys.key_ids();
        let decoded = decode_fleet_row(&fleet_row, &candidates, &gw_ids)?;
        tx.commit().await?;
        Ok(decoded)
    }

    /// Record an agent's `au1 check` status snapshot and compute the authorized
    /// release offer (if any) transactionally.
    pub async fn record_agent_check(
        &self,
        enrollment: &str,
        check: &Check,
        gateway_keys: &ReleaseKeys,
    ) -> Result<CheckDecision, UpdateStoreError> {
        check
            .validate()
            .map_err(|e| UpdateStoreError::Invalid(e.to_string()))?;

        let mut client = self.app.get().await?;
        let tx = client.transaction().await?;

        let active = tx
            .query_opt(
                "SELECT 1 FROM app.pairings
                 WHERE enrollment = $1
                   AND credential IS NOT NULL
                   AND release_token IS NULL
                   AND instance = 'dev.conol.host@' || enrollment
                 FOR UPDATE",
                &[&enrollment],
            )
            .await?;
        if active.is_none() {
            return Err(UpdateStoreError::Missing(
                "active host enrollment not found".into(),
            ));
        }

        tx.execute(
            "INSERT INTO app.agent_update_status (enrollment)
             VALUES ($1) ON CONFLICT (enrollment) DO NOTHING",
            &[&enrollment],
        )
        .await?;
        let prev = tx
            .query_one(
                "SELECT policy, version, os, arch, key_ids, mode, state, subject, code, offered
                 FROM app.agent_update_status
                 WHERE enrollment = $1 FOR UPDATE",
                &[&enrollment],
            )
            .await?;
        let policy_str: String = prev.get(0);
        let policy: Policy = policy_str
            .parse()
            .map_err(|_| corrupt(format!("policy `{policy_str}`")))?;
        let prev_version: Option<String> = prev.get(1);
        let prev_os: Option<String> = prev.get(2);
        let prev_arch: Option<String> = prev.get(3);
        let prev_key_ids: Option<String> = prev.get(4);
        let prev_mode: Option<String> = prev.get(5);
        let prev_state: Option<String> = prev.get(6);
        let prev_subject: Option<String> = prev.get(7);
        let prev_code: Option<String> = prev.get(8);
        let prev_offered: Option<i64> = prev.get(9);

        // Compute best eligible release when policy and local state permit offers.
        let offer = if policy == Policy::Hold
            || check.mode == Mode::Off
            || check.state == UpdateState::Probation
            || gateway_keys.is_empty()
            || check.key_ids.is_empty()
        {
            None
        } else {
            let effective_keys: Vec<KeyId> = gateway_keys
                .key_ids()
                .into_iter()
                .filter(|id| check.key_ids.contains(id))
                .collect();
            if effective_keys.is_empty() {
                None
            } else {
                let rel_sql = format!(
                    "SELECT {RELEASE_COLS} FROM app.agent_releases r
                     WHERE r.deleted_at IS NULL
                       AND r.os = $1 AND r.arch = $2
                       AND r.state IN ('canary', 'active')
                       AND EXISTS (
                           SELECT 1 FROM app.agent_release_artifacts a
                           WHERE a.release_id = r.id
                       )"
                );
                let rel_rows = tx
                    .query(&rel_sql, &[&check.target.os(), &check.target.arch()])
                    .await?;
                let mut by_id: HashMap<i64, (ReleaseRow, SignedRelease, KeyId)> = HashMap::new();
                let mut candidates = Vec::new();
                for r in &rel_rows {
                    let row = decode_release_row(r)?;
                    match verify_stored_release(&row, gateway_keys) {
                        Some((signed, key_id)) => {
                            candidates.push(Candidate {
                                id: row.id,
                                version: row.version,
                                target: row.target,
                                stage: row.state,
                                key_id,
                            });
                            by_id.insert(row.id, (row, signed, key_id));
                        }
                        None => {
                            tracing::warn!(
                                release_id = row.id,
                                "stored agent release failed signature or metadata verification; skipped"
                            );
                        }
                    }
                }
                select(
                    &candidates,
                    check.target,
                    check.version,
                    policy,
                    &effective_keys,
                )
                .and_then(|chosen| by_id.remove(&chosen.id))
                .map(|(row, signed, key_id)| AuthorizedRelease {
                    id: row.id,
                    signed,
                    key_id,
                })
            }
        };

        let new_version = check.version.to_string();
        let new_os = check.target.os().to_owned();
        let new_arch = check.target.arch().to_owned();
        let new_key_ids = format_key_ids_csv(&check.key_ids);
        let new_mode = check.mode.as_str().to_owned();
        let new_state = check.state.as_str().to_owned();
        let new_subject = check.subject.map(|v| v.to_string());
        let new_code = check.code.map(|c| c.as_str().to_owned());
        let new_offered = offer.as_ref().map(|o| o.id);

        let snapshot_changed = prev_version.as_deref() != Some(new_version.as_str())
            || prev_os.as_deref() != Some(new_os.as_str())
            || prev_arch.as_deref() != Some(new_arch.as_str())
            || prev_key_ids != new_key_ids
            || prev_mode.as_deref() != Some(new_mode.as_str())
            || prev_state.as_deref() != Some(new_state.as_str())
            || prev_subject != new_subject
            || prev_code != new_code
            || prev_offered != new_offered;

        let result_changed = prev_version.as_deref() != Some(new_version.as_str())
            || prev_state.as_deref() != Some(new_state.as_str())
            || prev_subject != new_subject
            || prev_code != new_code;

        tx.execute(
            "UPDATE app.agent_update_status
             SET version = $2,
                 os = $3,
                 arch = $4,
                 key_ids = $5,
                 mode = $6,
                 state = $7,
                 subject = $8,
                 code = $9,
                 offered = $10,
                 last_check_at = now(),
                 changed_at = CASE WHEN $11 THEN now() ELSE changed_at END
             WHERE enrollment = $1",
            &[
                &enrollment,
                &new_version,
                &new_os,
                &new_arch,
                &new_key_ids,
                &new_mode,
                &new_state,
                &new_subject,
                &new_code,
                &new_offered,
                &snapshot_changed,
            ],
        )
        .await?;

        let agent_actor = format!("agent:{enrollment}");
        if result_changed {
            let detail = format!(
                "v={new_version} state={new_state} subject={} code={}",
                new_subject.as_deref().unwrap_or("-"),
                new_code.as_deref().unwrap_or("-")
            );
            tx.execute(
                "INSERT INTO app.agent_update_audit (principal, op, enrollment, detail)
                 VALUES ($1, 'result', $2, $3)",
                &[
                    &agent_actor,
                    &enrollment,
                    &truncate_utf8(&detail, MAX_AUDIT_DETAIL_BYTES),
                ],
            )
            .await?;
        }
        if let Some(ref offered) = offer
            && prev_offered != Some(offered.id)
        {
            let detail = format!(
                "{} {} policy={policy}",
                offered.signed.manifest.version, offered.signed.manifest.target
            );
            tx.execute(
                "INSERT INTO app.agent_update_audit (principal, op, release_id, enrollment, detail)
                 VALUES ($1, 'offered', $2, $3, $4)",
                &[
                    &agent_actor,
                    &offered.id,
                    &enrollment,
                    &truncate_utf8(&detail, MAX_AUDIT_DETAIL_BYTES),
                ],
            )
            .await?;
        }

        tx.commit().await?;
        Ok(CheckDecision { policy, offer })
    }

    /// Read up to [`MAX_ARTIFACT_SLICE`] bytes starting at `offset` for an
    /// authorized release, verifying active enrollment, policy, stage, target,
    /// signer key id, sha256, and trusted signature before slicing the
    /// `EXTERNAL` bytea blob.
    #[allow(clippy::too_many_arguments)]
    pub async fn artifact_slice(
        &self,
        enrollment: &str,
        release_id: i64,
        expected_target: Target,
        expected_key_id: KeyId,
        expected_sha256: &[u8; 32],
        offset: u32,
        max_len: u32,
        gateway_keys: &ReleaseKeys,
    ) -> Result<Option<Vec<u8>>, UpdateStoreError> {
        let len = max_len.clamp(1, MAX_ARTIFACT_SLICE);
        let sha_hex = hex::encode(expected_sha256);
        let client = self.app.get().await?;

        let meta_sql = format!(
            "SELECT {RELEASE_COLS_R}, COALESCE(s.policy, 'auto')
             FROM app.pairings p
             LEFT JOIN app.agent_update_status s ON s.enrollment = p.enrollment
             JOIN app.agent_releases r ON r.id = $2
             WHERE p.enrollment = $1
               AND p.credential IS NOT NULL
               AND p.release_token IS NULL
               AND p.instance = 'dev.conol.host@' || p.enrollment
               AND r.deleted_at IS NULL
               AND r.sha256 = $3"
        );
        let Some(row) = client
            .query_opt(&meta_sql, &[&enrollment, &release_id, &sha_hex])
            .await?
        else {
            return Ok(None);
        };
        let release = decode_release_row(&row)?;
        if release.target != expected_target || release.key_id != expected_key_id {
            return Ok(None);
        }
        let policy_str: &str = row.get(16);
        let policy: Policy = policy_str
            .parse()
            .map_err(|_| corrupt(format!("policy `{policy_str}`")))?;
        let stage_ok = matches!(
            (policy, release.state),
            (Policy::Auto, Stage::Active) | (Policy::Canary, Stage::Active | Stage::Canary)
        );
        if !stage_ok || offset >= release.size {
            return Ok(None);
        }
        if verify_stored_release(&release, gateway_keys).is_none() {
            tracing::warn!(
                release_id = release.id,
                "refusing artifact slice for release failing verification"
            );
            return Ok(None);
        }
        let remaining = release.size - offset;
        let to_read = remaining.min(len);
        let start_1based = i32::try_from(offset)
            .ok()
            .and_then(|v| v.checked_add(1))
            .ok_or_else(|| UpdateStoreError::Invalid("offset overflow".into()))?;
        let count = i32::try_from(to_read)
            .map_err(|_| UpdateStoreError::Invalid("slice length overflow".into()))?;

        let slice_row = client
            .query_opt(
                "SELECT substring(bytes FROM $2::integer FOR $3::integer)
                 FROM app.agent_release_artifacts
                 WHERE release_id = $1",
                &[&release_id, &start_1based, &count],
            )
            .await?;
        let Some(slice_row) = slice_row else {
            return Ok(None);
        };
        let bytes: Vec<u8> = slice_row.get(0);
        if bytes.len() != to_read as usize {
            return Err(corrupt("artifact slice length mismatch"));
        }
        Ok(Some(bytes))
    }

    /// Most recent update audit events, newest (`seq DESC`) first.
    pub async fn recent_update_audit(&self, limit: u32) -> Result<Vec<AuditRow>, UpdateStoreError> {
        let limit = i64::from(limit.clamp(1, 200));
        let client = self.app.get().await?;
        let rows = client
            .query(
                "SELECT seq, (extract(epoch FROM at) * 1000)::bigint,
                        principal, op, release_id, enrollment, detail
                 FROM app.agent_update_audit
                 ORDER BY seq DESC
                 LIMIT $1",
                &[&limit],
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|row| AuditRow {
                seq: row.get(0),
                at: row.get(1),
                principal: row.get(2),
                op: row.get(3),
                release_id: row.get(4),
                enrollment: row.get(5),
                detail: row.get(6),
            })
            .collect())
    }

    /// Record a sanitized `denied` or `rejected` audit entry.
    pub async fn record_update_rejection(
        &self,
        principal: &str,
        op: &str,
        release_id: Option<i64>,
        enrollment: Option<&str>,
        detail: &str,
    ) -> Result<(), UpdateStoreError> {
        if !matches!(op, "rejected" | "denied") {
            return Err(UpdateStoreError::Invalid(format!(
                "unsupported rejection audit op `{op}`"
            )));
        }
        let client = self.app.get().await?;
        client
            .execute(
                "INSERT INTO app.agent_update_audit (principal, op, release_id, enrollment, detail)
                 VALUES ($1, $2, $3, $4, $5)",
                &[
                    &principal,
                    &op,
                    &release_id,
                    &enrollment,
                    &truncate_utf8(detail, MAX_AUDIT_DETAIL_BYTES),
                ],
            )
            .await?;
        Ok(())
    }
}

fn decode_fleet_row(
    row: &tokio_postgres::Row,
    candidates: &[Candidate],
    gateway_key_ids: &[KeyId],
) -> Result<FleetRow, UpdateStoreError> {
    let enrollment: String = row.get(0);
    let instance: String = row.get(1);
    let device_id: Option<i64> = row.get(2);
    let name: String = row.get(3);
    let policy_str: &str = row.get(4);
    let version_str: Option<String> = row.get(5);
    let os: Option<String> = row.get(6);
    let arch: Option<String> = row.get(7);
    let key_ids_str: Option<String> = row.get(8);
    let mode_str: Option<String> = row.get(9);
    let state_str: Option<String> = row.get(10);
    let subject_str: Option<String> = row.get(11);
    let code_str: Option<String> = row.get(12);
    let off_maj: Option<i64> = row.get(13);
    let off_min: Option<i64> = row.get(14);
    let off_pat: Option<i64> = row.get(15);
    let last_check_at: Option<i64> = row.get(16);
    let changed_at: Option<i64> = row.get(17);

    let policy: Policy = policy_str
        .parse()
        .map_err(|_| corrupt(format!("fleet policy `{policy_str}`")))?;
    let version = version_str
        .as_deref()
        .map(|s| {
            s.parse::<Version>()
                .map_err(|_| corrupt(format!("version `{s}`")))
        })
        .transpose()?;
    let target = match (os.as_deref(), arch.as_deref()) {
        (Some(o), Some(a)) => {
            Some(Target::from_os_arch(o, a).map_err(|_| corrupt(format!("target `{o}-{a}`")))?)
        }
        (None, None) => None,
        _ => return Err(corrupt("half-null os/arch in agent_update_status")),
    };
    let key_ids = parse_key_ids_csv(key_ids_str.as_deref())?;
    let mode = mode_str
        .as_deref()
        .map(|s| {
            s.parse::<Mode>()
                .map_err(|_| corrupt(format!("mode `{s}`")))
        })
        .transpose()?;
    let state = state_str
        .as_deref()
        .map(|s| {
            s.parse::<UpdateState>()
                .map_err(|_| corrupt(format!("state `{s}`")))
        })
        .transpose()?;
    let subject = subject_str
        .as_deref()
        .map(|s| {
            s.parse::<Version>()
                .map_err(|_| corrupt(format!("subject `{s}`")))
        })
        .transpose()?;
    let code = code_str
        .as_deref()
        .map(|s| {
            s.parse::<ReasonCode>()
                .map_err(|_| corrupt(format!("code `{s}`")))
        })
        .transpose()?;
    let offered_version = match (off_maj, off_min, off_pat) {
        (Some(a), Some(b), Some(c)) => {
            Some(Version::from_i64(a, b, c).map_err(|_| corrupt("offered version"))?)
        }
        (None, None, None) => None,
        _ => return Err(corrupt("partial offered version")),
    };

    let eligible_version = match (version, target) {
        (Some(cur), Some(tgt))
            if mode != Some(Mode::Off) && state != Some(UpdateState::Probation) =>
        {
            let effective_keys: Vec<KeyId> = gateway_key_ids
                .iter()
                .copied()
                .filter(|id| key_ids.contains(id))
                .collect();
            select(candidates, tgt, cur, policy, &effective_keys).map(|c| c.version)
        }
        _ => None,
    };

    Ok(FleetRow {
        enrollment,
        instance,
        device_id,
        name,
        version,
        target,
        key_ids,
        mode,
        policy,
        state,
        subject,
        code,
        offered_version,
        eligible_version,
        last_check_at,
        changed_at,
    })
}
