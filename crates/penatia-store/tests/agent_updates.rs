//! PostgreSQL integration tests for `0006_agent_updates.sql` and `Store`
//! agent-update operations.
//!
//! Each test creates an isolated disposable database on `PENATIA_TEST_DATABASE_URL`
//! and drops it on exit.

use std::sync::atomic::{AtomicU64, Ordering};

use ed25519_dalek::SigningKey;
use penatia_core::model::{
    Access, CapabilityId, CapabilitySchema, DeviceId, Fidelity, Lifecycle, Principal, SeriesId,
    ValueType,
};
use penatia_core::registry::{Capability, Device, Endpoint};
use penatia_store::agent_updates::{MAX_ARTIFACT_SLICE, UpdateStoreError};
use penatia_store::{DbConfig, MIGRATIONS, Pairing, Store};
use penatia_wire::release::{
    Check, KeyId, MAX_ARTIFACT_SIZE, Manifest, Mode, Policy, ReasonCode, ReleaseKeys,
    SignedRelease, Stage, Target, UpdateState, Version,
};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as AsyncMutex;
use tokio_postgres::NoTls;

const APP_PASSWORD: &str = "app' password";
const TELEMETRY_PASSWORD: &str = "telemetry-password";

static DB_SEQ: AtomicU64 = AtomicU64::new(1);
static CONNECT_LOCK: AsyncMutex<()> = AsyncMutex::const_new(());

struct TestDb {
    admin_url: String,
    db_name: String,
    owner_url: String,
}

impl TestDb {
    async fn create(tag: &str) -> Option<Self> {
        let base_url = std::env::var("PENATIA_TEST_DATABASE_URL").ok()?;
        let seq = DB_SEQ.fetch_add(1, Ordering::Relaxed);
        let db_name = format!("penatia_au_{tag}_{}_{seq}", std::process::id());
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

    fn config(&self) -> DbConfig {
        DbConfig {
            owner_url: self.owner_url.clone(),
            app_password: APP_PASSWORD.to_owned(),
            telemetry_password: TELEMETRY_PASSWORD.to_owned(),
        }
    }

    async fn connect_store(&self) -> (Store, Vec<&'static str>) {
        let _guard = CONNECT_LOCK.lock().await;
        for attempt in 0..8 {
            match Store::connect(&self.config()).await {
                Ok(ok) => return ok,
                Err(err)
                    if attempt < 7 && format!("{err:?}").contains("tuple concurrently updated") =>
                {
                    tokio::time::sleep(std::time::Duration::from_millis(50 * (attempt + 1))).await;
                }
                Err(err) => panic!("Store::connect failed: {err:?}"),
            }
        }
        unreachable!()
    }

    async fn connect_owner(&self) -> tokio_postgres::Client {
        let (client, conn) = tokio_postgres::connect(&self.owner_url, NoTls)
            .await
            .unwrap();
        tokio::spawn(conn);
        client
    }

    async fn connect_app(&self) -> tokio_postgres::Client {
        let mut cfg: tokio_postgres::Config = self.owner_url.parse().unwrap();
        cfg.user("penatia_app").password(APP_PASSWORD);
        let (client, conn) = cfg.connect(NoTls).await.unwrap();
        tokio::spawn(conn);
        client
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

fn elf_x86_64(payload_len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; payload_len.max(64)];
    buf[0..4].copy_from_slice(b"\x7fELF");
    buf[4] = 2;
    buf[5] = 1;
    buf[6] = 1;
    buf[16..18].copy_from_slice(&3u16.to_le_bytes());
    buf[18..20].copy_from_slice(&62u16.to_le_bytes());
    buf
}

fn make_signed(
    signing: &SigningKey,
    version: Version,
    target: Target,
    bytes: &[u8],
) -> (SignedRelease, KeyId) {
    let digest: [u8; 32] = Sha256::digest(bytes).into();
    let manifest = Manifest::new(version, target, bytes.len() as u32, digest).unwrap();
    let signed = SignedRelease::sign(signing, manifest);
    let key_id = KeyId::from_verifying_key(&signing.verifying_key());
    (signed, key_id)
}

fn host_pairing(enrollment: &str, name: &str) -> Pairing {
    Pairing {
        enrollment: enrollment.to_owned(),
        instance: format!("dev.conol.host@{enrollment}"),
        name: name.to_owned(),
        credential: Some("a".repeat(64)),
        delivery: None,
        release: None,
    }
}

fn host_device(id: i64, enrollment: &str, name: &str) -> Device {
    Device {
        id: DeviceId(id),
        plugin: format!("dev.conol.host@{enrollment}"),
        key: "host".to_owned(),
        name: name.to_owned(),
        vendor: None,
        model: Some("Penatia Agent".to_owned()),
        lifecycle: Lifecycle::Ready,
        endpoints: vec![Endpoint {
            number: 1,
            device_type: None,
            label: "Processor".to_owned(),
            capabilities: vec![Capability {
                series: SeriesId(id * 10),
                schema: CapabilitySchema {
                    id: CapabilityId::extension("x.host.cpu-percent").unwrap(),
                    value_type: ValueType::Float,
                    access: Access::READ,
                    unit: Some("%".to_owned()),
                    min: Some(0.0),
                    max: Some(100.0),
                    fidelity: Fidelity::Reported,
                },
            }],
        }],
    }
}

#[tokio::test]
async fn upgrade_from_0005_preserves_every_existing_row() {
    let Some(db) = TestDb::create("upgrade0005").await else {
        return;
    };
    let owner = db.connect_owner().await;
    {
        let _guard = CONNECT_LOCK.lock().await;
        owner
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS public.penatia_migrations (
                     name text PRIMARY KEY,
                     applied_at timestamptz NOT NULL DEFAULT now())",
            )
            .await
            .unwrap();
        for (name, sql) in &MIGRATIONS[..5] {
            owner.batch_execute(sql).await.unwrap();
            owner
                .execute(
                    "INSERT INTO public.penatia_migrations (name) VALUES ($1)",
                    &[name],
                )
                .await
                .unwrap();
        }
        owner
            .batch_execute(&format!(
                "ALTER ROLE penatia_app PASSWORD '{}';
                 ALTER ROLE penatia_telemetry PASSWORD '{}';",
                APP_PASSWORD.replace('\'', "''"),
                TELEMETRY_PASSWORD.replace('\'', "''")
            ))
            .await
            .unwrap();
    }
    let app = db.connect_app().await;
    let enr = "1".repeat(32);
    app.execute(
        "INSERT INTO app.plugins (id, version, sha256, manifest) VALUES ($1, '0.1.0', $2, '{}')",
        &[&format!("dev.conol.host@{enr}"), &"0".repeat(64)],
    )
    .await
    .unwrap();
    app.execute(
        "INSERT INTO app.pairings (enrollment, instance, name, credential) VALUES ($1, $2, 'Box', $3)",
        &[&enr, &format!("dev.conol.host@{enr}"), &"a".repeat(64)],
    )
    .await
    .unwrap();

    let before_pairings: Vec<String> = app
        .query(
            "SELECT to_jsonb(p)::text FROM app.pairings p ORDER BY enrollment",
            &[],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.get(0))
        .collect();

    let (store, applied) = db.connect_store().await;
    let expected: Vec<&str> = MIGRATIONS[5..].iter().map(|(name, _)| *name).collect();
    assert_eq!(applied, expected);
    let (_, applied_again) = db.connect_store().await;
    assert!(applied_again.is_empty());
    // Direct re-execution of 0006 is idempotent.
    owner.batch_execute(MIGRATIONS[5].1).await.unwrap();
    owner.batch_execute(MIGRATIONS[5].1).await.unwrap();

    let after_pairings: Vec<String> = app
        .query(
            "SELECT to_jsonb(p)::text FROM app.pairings p ORDER BY enrollment",
            &[],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(before_pairings, after_pairings);

    let fleet = store
        .agent_update_fleet(&ReleaseKeys::empty())
        .await
        .unwrap();
    assert_eq!(fleet.len(), 1);
    assert_eq!(fleet[0].enrollment, enr);
    assert_eq!(fleet[0].policy, Policy::Auto);
    assert_eq!(fleet[0].version, None);

    drop(store);
    drop(app);
    drop(owner);
    db.drop_db().await;
}

#[tokio::test]
async fn release_identity_survives_artifact_deletion() {
    let Some(db) = TestDb::create("delete_id").await else {
        return;
    };
    let (store, _) = db.connect_store().await;
    let signing = SigningKey::from_bytes(&[7u8; 32]);
    let bytes = elf_x86_64(256);
    let (signed, key_id) = make_signed(&signing, Version(0, 2, 1), Target::LinuxX86_64, &bytes);

    let rel = store
        .publish_agent_release(&signed, &bytes, key_id, "first", "user:1")
        .await
        .unwrap();
    assert_eq!(rel.state, Stage::Draft);
    assert_eq!(store.list_agent_releases(false).await.unwrap().len(), 1);

    // Promote to canary -> delete refused.
    let rel = store
        .patch_agent_release(rel.id, Stage::Draft, Some(Stage::Canary), None, "user:1")
        .await
        .unwrap();
    assert!(matches!(
        store.delete_agent_release_artifact(rel.id, "user:1").await,
        Err(UpdateStoreError::Conflict(_))
    ));

    // Withdraw -> delete succeeds.
    store
        .patch_agent_release(
            rel.id,
            Stage::Canary,
            Some(Stage::Withdrawn),
            None,
            "user:1",
        )
        .await
        .unwrap();
    store
        .delete_agent_release_artifact(rel.id, "user:1")
        .await
        .unwrap();

    // Hidden from normal list, still present when include_deleted=true, and version cannot be reused.
    assert!(store.list_agent_releases(false).await.unwrap().is_empty());
    assert_eq!(store.list_agent_releases(true).await.unwrap().len(), 1);

    let mut different = elf_x86_64(300);
    different[100] = 0x99;
    let (signed2, key_id2) =
        make_signed(&signing, Version(0, 2, 1), Target::LinuxX86_64, &different);
    assert!(matches!(
        store
            .publish_agent_release(&signed2, &different, key_id2, "reused", "user:1")
            .await,
        Err(UpdateStoreError::Conflict(_))
    ));

    drop(store);
    db.drop_db().await;
}

#[tokio::test]
async fn max_blob_roundtrips_under_app_timeout() {
    let Some(db) = TestDb::create("maxblob").await else {
        return;
    };
    let (store, _) = db.connect_store().await;
    let signing = SigningKey::from_bytes(&[9u8; 32]);
    let keys = ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap();
    let enr = "2".repeat(32);
    store.approve(&host_pairing(&enr, "BigBox")).await.unwrap();

    // 32 MiB non-compressible payload using deterministic xorshift64*.
    let mut bytes = vec![0u8; MAX_ARTIFACT_SIZE as usize];
    let mut state: u64 = 0x1234_5678_9abc_def1;
    for chunk in bytes.as_chunks_mut::<8>().0 {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        *chunk = state.wrapping_mul(0x2545_f491_4f6c_dd1d).to_le_bytes();
    }
    let header = elf_x86_64(64);
    bytes[..64].copy_from_slice(&header);

    let (signed, key_id) = make_signed(&signing, Version(0, 2, 1), Target::LinuxX86_64, &bytes);
    let rel = store
        .publish_agent_release(&signed, &bytes, key_id, "32MiB", "user:1")
        .await
        .unwrap();
    store
        .patch_agent_release(rel.id, Stage::Draft, Some(Stage::Active), None, "user:1")
        .await
        .unwrap();

    // Slice start, middle, and exact tail boundary under penatia_app's 5 s statement timeout.
    let head = store
        .artifact_slice(
            &enr,
            rel.id,
            Target::LinuxX86_64,
            key_id,
            &signed.manifest.sha256,
            0,
            MAX_ARTIFACT_SLICE,
            &keys,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(head.len(), MAX_ARTIFACT_SLICE as usize);
    assert_eq!(head, bytes[..MAX_ARTIFACT_SLICE as usize]);

    // Mismatched target or key_id is refused.
    assert!(
        store
            .artifact_slice(
                &enr,
                rel.id,
                Target::LinuxAarch64,
                key_id,
                &signed.manifest.sha256,
                0,
                690,
                &keys,
            )
            .await
            .unwrap()
            .is_none()
    );

    let mid_off = (MAX_ARTIFACT_SIZE / 2) - 13;
    let mid = store
        .artifact_slice(
            &enr,
            rel.id,
            Target::LinuxX86_64,
            key_id,
            &signed.manifest.sha256,
            mid_off,
            1024,
            &keys,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mid, bytes[mid_off as usize..mid_off as usize + 1024]);

    let tail_off = MAX_ARTIFACT_SIZE - 500;
    let tail = store
        .artifact_slice(
            &enr,
            rel.id,
            Target::LinuxX86_64,
            key_id,
            &signed.manifest.sha256,
            tail_off,
            MAX_ARTIFACT_SLICE,
            &keys,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tail.len(), 500);
    assert_eq!(tail, bytes[tail_off as usize..]);

    // Offset at or past EOF returns None.
    assert!(
        store
            .artifact_slice(
                &enr,
                rel.id,
                Target::LinuxX86_64,
                key_id,
                &signed.manifest.sha256,
                MAX_ARTIFACT_SIZE,
                690,
                &keys,
            )
            .await
            .unwrap()
            .is_none()
    );

    drop(store);
    db.drop_db().await;
}

#[tokio::test]
async fn audit_is_append_only_and_atomic() {
    let Some(db) = TestDb::create("audit").await else {
        return;
    };
    let (store, _) = db.connect_store().await;
    let signing = SigningKey::from_bytes(&[3u8; 32]);
    let bytes = elf_x86_64(128);
    let (signed, key_id) = make_signed(&signing, Version(0, 2, 1), Target::LinuxX86_64, &bytes);
    let rel = store
        .publish_agent_release(&signed, &bytes, key_id, "", "user:1")
        .await
        .unwrap();
    store
        .record_update_rejection("user:2", "denied", None, None, "forbidden")
        .await
        .unwrap();

    let events = store.recent_update_audit(50).await.unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].op, "denied");
    assert_eq!(events[1].op, "publish");
    assert_eq!(events[1].release_id, Some(rel.id));

    let app = db.connect_app().await;
    assert!(
        app.execute("UPDATE app.agent_update_audit SET detail = 'x'", &[])
            .await
            .is_err()
    );
    assert!(
        app.execute("DELETE FROM app.agent_update_audit", &[])
            .await
            .is_err()
    );
    assert!(
        app.execute("TRUNCATE app.agent_update_audit", &[])
            .await
            .is_err()
    );

    drop(app);
    drop(store);
    db.drop_db().await;
}

#[tokio::test]
async fn policy_check_and_retirement_serialize() {
    let Some(db) = TestDb::create("serialize").await else {
        return;
    };
    let (store, _) = db.connect_store().await;
    let signing = SigningKey::from_bytes(&[5u8; 32]);
    let keys = ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap();
    let enr = "3".repeat(32);
    let pairing = host_pairing(&enr, "Worker");
    store.approve(&pairing).await.unwrap();

    let bytes = elf_x86_64(128);
    let (signed, key_id) = make_signed(&signing, Version(0, 2, 1), Target::LinuxX86_64, &bytes);
    let rel = store
        .publish_agent_release(&signed, &bytes, key_id, "", "user:1")
        .await
        .unwrap();
    store
        .patch_agent_release(rel.id, Stage::Draft, Some(Stage::Canary), None, "user:1")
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

    // Concurrent first check and policy write must preserve both.
    let s1 = store.clone();
    let s2 = store.clone();
    let k1 = keys.clone();
    let k2 = keys.clone();
    let e1 = enr.clone();
    let e2 = enr.clone();
    let c1 = check.clone();
    let (r_check, r_policy) = tokio::join!(
        async move { s1.record_agent_check(&e1, &c1, &k1).await },
        async move {
            s2.set_agent_update_policy(&e2, Policy::Auto, Policy::Canary, "user:1", &k2)
                .await
        }
    );
    r_check.unwrap();
    let updated = r_policy.unwrap();
    assert_eq!(updated.policy, Policy::Canary);

    // Subsequent check sees canary offer.
    let decision = store.record_agent_check(&enr, &check, &keys).await.unwrap();
    assert_eq!(decision.policy, Policy::Canary);
    assert_eq!(decision.offer.as_ref().map(|o| o.id), Some(rel.id));

    // Retire pairing -> further check and policy change fail closed, audit preserved.
    store
        .retire(&pairing, &"f".repeat(64), &Principal::User(1))
        .await
        .unwrap();
    assert!(matches!(
        store.record_agent_check(&enr, &check, &keys).await,
        Err(UpdateStoreError::Missing(_))
    ));
    assert!(matches!(
        store
            .set_agent_update_policy(&enr, Policy::Canary, Policy::Hold, "user:1", &keys)
            .await,
        Err(UpdateStoreError::Missing(_))
    ));
    assert!(
        store
            .artifact_slice(
                &enr,
                rel.id,
                Target::LinuxX86_64,
                key_id,
                &signed.manifest.sha256,
                0,
                690,
                &keys,
            )
            .await
            .unwrap()
            .is_none()
    );
    assert!(!store.recent_update_audit(50).await.unwrap().is_empty());

    drop(store);
    db.drop_db().await;
}

#[tokio::test]
async fn concurrent_policy_updates_do_not_exhaust_pool() {
    let Some(db) = TestDb::create("pool4").await else {
        return;
    };
    let (store, _) = db.connect_store().await;
    let keys = ReleaseKeys::empty();

    // Create 4 distinct host enrollments (matching the 4-client app pool size)
    // and update all 4 policies concurrently.
    let mut enrs = Vec::new();
    for i in 0..4u8 {
        let enr = format!("{:032x}", 0x100 + usize::from(i));
        store
            .approve(&host_pairing(&enr, &format!("Host{i}")))
            .await
            .unwrap();
        enrs.push(enr);
    }

    let run_one = |enr: String| {
        let s = store.clone();
        let k = keys.clone();
        async move {
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                s.set_agent_update_policy(&enr, Policy::Auto, Policy::Hold, "user:1", &k),
            )
            .await
            .expect("policy update must not deadlock on 4-client pool")
            .expect("policy update must succeed")
        }
    };
    let (r0, r1, r2, r3) = tokio::join!(
        run_one(enrs[0].clone()),
        run_one(enrs[1].clone()),
        run_one(enrs[2].clone()),
        run_one(enrs[3].clone()),
    );
    for (enr, row) in enrs.iter().zip([r0, r1, r2, r3].iter()) {
        assert_eq!(&row.enrollment, enr);
        assert_eq!(row.policy, Policy::Hold);
    }

    drop(store);
    db.drop_db().await;
}

#[tokio::test]
async fn fleet_includes_unreported_hosts_only() {
    let Some(db) = TestDb::create("fleet").await else {
        return;
    };
    let (store, _) = db.connect_store().await;
    let host1 = "4".repeat(32);
    let host2 = "5".repeat(32);
    let retired_host = "6".repeat(32);
    let sf32 = "7".repeat(32);

    store.approve(&host_pairing(&host1, "Alpha")).await.unwrap();
    store.approve(&host_pairing(&host2, "Beta")).await.unwrap();
    let p_ret = host_pairing(&retired_host, "Gone");
    store.approve(&p_ret).await.unwrap();
    store
        .retire(&p_ret, &"e".repeat(64), &Principal::User(1))
        .await
        .unwrap();
    store
        .approve(&Pairing {
            enrollment: sf32.clone(),
            instance: format!("dev.conol.daikin-remote@{sf32}"),
            name: "AC".to_owned(),
            credential: Some("b".repeat(64)),
            delivery: None,
            release: None,
        })
        .await
        .unwrap();
    store
        .approve(&Pairing {
            enrollment: "legacy".to_owned(),
            instance: "dev.conol.daikin-remote".to_owned(),
            name: "Legacy".to_owned(),
            credential: Some("c".repeat(64)),
            delivery: None,
            release: None,
        })
        .await
        .unwrap();

    // Register device row only for host1, leaving host2 without a device row.
    store
        .upsert_plugin(
            &format!("dev.conol.host@{host1}"),
            "0.1.0",
            &"0".repeat(64),
            "{}",
        )
        .await
        .unwrap();
    store
        .save_device(&host_device(1, &host1, "Alpha"))
        .await
        .unwrap();

    let fleet = store
        .agent_update_fleet(&ReleaseKeys::empty())
        .await
        .unwrap();
    assert_eq!(fleet.len(), 2);
    assert_eq!(fleet[0].enrollment, host1);
    assert_eq!(fleet[0].device_id, Some(1));
    assert_eq!(fleet[1].enrollment, host2);
    assert_eq!(fleet[1].device_id, None);
    assert_eq!(fleet[1].version, None);

    drop(store);
    db.drop_db().await;
}

#[tokio::test]
async fn unchanged_check_does_not_duplicate_audit() {
    let Some(db) = TestDb::create("dedup").await else {
        return;
    };
    let (store, _) = db.connect_store().await;
    let signing = SigningKey::from_bytes(&[8u8; 32]);
    let keys = ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap();
    let enr = "8".repeat(32);
    store.approve(&host_pairing(&enr, "Steady")).await.unwrap();

    let bytes = elf_x86_64(128);
    let (signed, key_id) = make_signed(&signing, Version(0, 2, 1), Target::LinuxX86_64, &bytes);
    let rel = store
        .publish_agent_release(&signed, &bytes, key_id, "", "user:1")
        .await
        .unwrap();
    store
        .patch_agent_release(rel.id, Stage::Draft, Some(Stage::Active), None, "user:1")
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

    store.record_agent_check(&enr, &check, &keys).await.unwrap();
    let count_after_first = store.recent_update_audit(50).await.unwrap().len();
    // Repeated identical check must not append new result or offered rows.
    store.record_agent_check(&enr, &check, &keys).await.unwrap();
    store.record_agent_check(&enr, &check, &keys).await.unwrap();
    assert_eq!(
        store.recent_update_audit(50).await.unwrap().len(),
        count_after_first
    );

    // State change appends one `result` row (not another `offered` row for same release).
    let failed_check = Check {
        state: UpdateState::Failed,
        subject: Some(Version(0, 2, 1)),
        code: Some(ReasonCode::Digest),
        ..check
    };
    store
        .record_agent_check(&enr, &failed_check, &keys)
        .await
        .unwrap();
    let events = store.recent_update_audit(50).await.unwrap();
    assert_eq!(events.len(), count_after_first + 1);
    assert_eq!(events[0].op, "result");

    drop(store);
    db.drop_db().await;
}
