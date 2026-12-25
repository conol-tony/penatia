//! PostgreSQL integration tests for Penatia #3 (P1–P5, A1–A3, A5).
//!
//! Each test creates its own isolated disposable database on the server named by
//! `PENATIA_TEST_DATABASE_URL` and drops it on exit. Skipped unless
//! `PENATIA_TEST_DATABASE_URL` is set (required in CI and acceptance runs).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use penatia_core::locations::verify_support::{
    MODEL_SEED, ModelAction, ModelError, ModelOutcome, ReferenceModel, generate_action,
    name_corpus,
};
use penatia_core::locations::{
    LocationChange, MAX_ROOMS_PER_SITE, MAX_SITES, Placement, RoomId, SiteId, ascii_fold_key,
};
use penatia_core::model::{
    Access, CapabilityId, CapabilitySchema, DeviceId, Fidelity, Lifecycle, Principal, SeriesId,
    ValueType,
};
use penatia_core::registry::{Capability, Device, Endpoint};
use penatia_store::{DbConfig, LocationDenialOp, LocationStoreError, MIGRATIONS, Pairing, Store};
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use tokio::sync::{Barrier, Mutex as AsyncMutex};
use tokio_postgres::NoTls;

// Match tests/postgres.rs so parallel test binaries never fight over cluster-wide
// role passwords (`ALTER ROLE penatia_app PASSWORD ...`).
const APP_PASSWORD: &str = "app' password";
const TELEMETRY_PASSWORD: &str = "telemetry-password";

static DB_SEQ: AtomicU64 = AtomicU64::new(1);
// `0001_roles_and_schemas.sql` and `Store::connect` run cluster-wide `ALTER ROLE`,
// which can collide with `tuple concurrently updated` when multiple test DBs connect at once.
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
        let db_name = format!("penatia_loc_{tag}_{}_{seq}", std::process::id());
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

fn sample_device(id: i64, plugin: &str, name: &str, lifecycle: Lifecycle) -> Device {
    Device {
        id: DeviceId(id),
        plugin: plugin.to_owned(),
        key: format!("dev-{id}"),
        name: name.to_owned(),
        vendor: Some("Vendor".to_owned()),
        model: Some("Model".to_owned()),
        lifecycle,
        endpoints: vec![Endpoint {
            number: 1,
            device_type: Some(0x0301),
            label: "Main".to_owned(),
            capabilities: vec![Capability {
                series: SeriesId(id * 10 + 1),
                schema: CapabilitySchema {
                    id: CapabilityId::matter(0x0402, 0x0000),
                    value_type: ValueType::Float,
                    access: Access::READ,
                    unit: Some("°C".to_owned()),
                    min: None,
                    max: None,
                    fidelity: Fidelity::Reported,
                },
            }],
        }],
    }
}

async fn seed_plugin(store: &Store, plugin: &str) {
    store
        .upsert_plugin(plugin, "0.1.0", &"ab".repeat(32), r#"{"plugin":{}}"#)
        .await
        .unwrap();
}

#[tokio::test]
async fn locations_constraints() {
    let Some(db) = TestDb::create("constraints").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let (store, applied) = db.connect_store().await;
    assert_eq!(applied.len(), MIGRATIONS.len());

    seed_plugin(&store, "p1").await;
    store
        .save_device(&sample_device(1, "p1", "Dev 1", Lifecycle::Ready))
        .await
        .unwrap();
    store
        .save_device(&sample_device(2, "p1", "Dev 2", Lifecycle::Removed))
        .await
        .unwrap();

    // Test constraints directly as `penatia_app` role (A2).
    let app = db.connect_app().await;

    let s1: i64 = app
        .query_one(
            "INSERT INTO app.sites (name) VALUES ('Home') RETURNING id",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    let s2: i64 = app
        .query_one(
            "INSERT INTO app.sites (name) VALUES ('Office') RETURNING id",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    let r1: i64 = app
        .query_one(
            "INSERT INTO app.rooms (site_id, name) VALUES ($1, 'Study') RETURNING id",
            &[&s1],
        )
        .await
        .unwrap()
        .get(0);

    // Orphan room rejected.
    assert!(
        app.execute(
            "INSERT INTO app.rooms (site_id, name) VALUES (99999, 'Orphan')",
            &[]
        )
        .await
        .is_err()
    );
    // Missing parent site on device rejected.
    assert!(
        app.execute("UPDATE app.devices SET site_id = 99999 WHERE id = 1", &[])
            .await
            .is_err()
    );
    // Room without site rejected.
    assert!(
        app.execute(
            "UPDATE app.devices SET site_id = NULL, room_id = $1 WHERE id = 1",
            &[&r1]
        )
        .await
        .is_err()
    );
    // Cross-site (site, room) pair rejected.
    assert!(
        app.execute(
            "UPDATE app.devices SET site_id = $1, room_id = $2 WHERE id = 1",
            &[&s2, &r1]
        )
        .await
        .is_err()
    );
    // Placement on a removed device rejected.
    assert!(
        app.execute("UPDATE app.devices SET site_id = $1 WHERE id = 2", &[&s1])
            .await
            .is_err()
    );

    // Legal states: (s, NULL), (s, r), (NULL, NULL).
    app.execute(
        "UPDATE app.devices SET site_id = $1, room_id = NULL WHERE id = 1",
        &[&s1],
    )
    .await
    .unwrap();
    // Deleting site with site-only device rejected.
    assert!(
        app.execute("DELETE FROM app.sites WHERE id = $1", &[&s1])
            .await
            .is_err()
    );
    // Marking placed device removed without clearing site_id rejected.
    assert!(
        app.execute(
            "UPDATE app.devices SET lifecycle = 'removed' WHERE id = 1",
            &[]
        )
        .await
        .is_err()
    );

    app.execute(
        "UPDATE app.devices SET site_id = $1, room_id = $2 WHERE id = 1",
        &[&s1, &r1],
    )
    .await
    .unwrap();
    // Deleting occupied room rejected; deleting site with rooms/devices rejected.
    assert!(
        app.execute("DELETE FROM app.rooms WHERE id = $1", &[&r1])
            .await
            .is_err()
    );
    assert!(
        app.execute("DELETE FROM app.sites WHERE id = $1", &[&s1])
            .await
            .is_err()
    );

    // Clear device back to (NULL, NULL).
    app.execute(
        "UPDATE app.devices SET site_id = NULL, room_id = NULL WHERE id = 1",
        &[],
    )
    .await
    .unwrap();
    // Site with empty room still cannot be deleted (restrictive FK).
    assert!(
        app.execute("DELETE FROM app.sites WHERE id = $1", &[&s1])
            .await
            .is_err()
    );
    // Delete empty room then empty site succeeds.
    app.execute("DELETE FROM app.rooms WHERE id = $1", &[&r1])
        .await
        .unwrap();
    app.execute("DELETE FROM app.sites WHERE id = $1", &[&s1])
        .await
        .unwrap();

    // Singleton revision row checks.
    assert!(
        app.execute(
            "INSERT INTO app.location_revision (singleton, revision) VALUES (2, 0)",
            &[]
        )
        .await
        .is_err()
    );
    assert!(
        app.execute(
            "UPDATE app.location_revision SET revision = -1 WHERE singleton = 1",
            &[]
        )
        .await
        .is_err()
    );
    assert!(
        app.execute(
            "UPDATE app.location_revision SET revision = 9007199254740992 WHERE singleton = 1",
            &[]
        )
        .await
        .is_err()
    );

    // Audit uniqueness on non-null revisions, multiple NULL denials allowed, append-only triggers.
    app.execute(
        "INSERT INTO app.location_audit (principal, outcome, op, revision, target_kind, target_id, before_snapshot, after_snapshot)
         VALUES ('user:1', 'changed', 'create_site', 1, 'site', $1, NULL, '{\"site\":{\"id\":1,\"name\":\"Office\"},\"room\":null}'::jsonb)",
        &[&s2],
    )
    .await
    .unwrap();
    // Duplicate success revision rejected.
    assert!(
        app.execute(
            "INSERT INTO app.location_audit (principal, outcome, op, revision, target_kind, target_id, before_snapshot, after_snapshot)
             VALUES ('user:1', 'changed', 'create_site', 1, 'site', $1, NULL, '{\"site\":{\"id\":1,\"name\":\"Office\"},\"room\":null}'::jsonb)",
            &[&s2],
        )
        .await
        .is_err()
    );
    // Denied rows must carry reason = 'forbidden' and NULL target/revision/snapshot fields.
    assert!(
        app.execute(
            "INSERT INTO app.location_audit (principal, outcome, op)
             VALUES ('agent:1', 'denied', 'read_audit')",
            &[],
        )
        .await
        .is_err(),
        "denied row with omitted reason must be rejected"
    );
    assert!(
        app.execute(
            "INSERT INTO app.location_audit (principal, outcome, op, revision, target_kind, target_id, before_snapshot, after_snapshot, reason)
             VALUES ('agent:1', 'denied', 'change_locations', NULL, NULL, NULL, NULL, NULL, NULL)",
            &[],
        )
        .await
        .is_err(),
        "denied row with explicit NULL reason must be rejected"
    );
    assert!(
        app.execute(
            "INSERT INTO app.location_audit (principal, outcome, op, reason)
             VALUES ('agent:1', 'denied', 'read_audit', 'other')",
            &[],
        )
        .await
        .is_err(),
        "denied row with non-forbidden reason must be rejected"
    );
    assert!(
        app.execute(
            "INSERT INTO app.location_audit (principal, outcome, op, target_kind, reason)
             VALUES ('agent:1', 'denied', 'change_locations', 'site', 'forbidden')",
            &[],
        )
        .await
        .is_err(),
        "denied row with target_kind must be rejected"
    );
    // Multiple sanitized NULL-revision denial rows succeed.
    for op in ["change_locations", "read_audit"] {
        let row = app
            .query_one(
                "INSERT INTO app.location_audit (principal, outcome, op, revision, target_kind, target_id, before_snapshot, after_snapshot, reason)
                 VALUES ('agent:1', 'denied', $1, NULL, NULL, NULL, NULL, NULL, 'forbidden')
                 RETURNING outcome, op, revision, target_kind, target_id, before_snapshot, after_snapshot, reason",
                &[&op],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, String>(0), "denied");
        assert_eq!(row.get::<_, String>(1), op);
        assert_eq!(row.get::<_, Option<i64>>(2), None);
        assert_eq!(row.get::<_, Option<String>>(3), None);
        assert_eq!(row.get::<_, Option<i64>>(4), None);
        assert_eq!(row.get::<_, Option<serde_json::Value>>(5), None);
        assert_eq!(row.get::<_, Option<serde_json::Value>>(6), None);
        assert_eq!(row.get::<_, Option<String>>(7).as_deref(), Some("forbidden"));
    }
    // Append-only triggers block UPDATE, DELETE and TRUNCATE.
    assert!(
        app.execute("UPDATE app.location_audit SET reason = 'x'", &[])
            .await
            .is_err()
    );
    assert!(
        app.execute("DELETE FROM app.location_audit", &[])
            .await
            .is_err()
    );
    assert!(
        app.execute("TRUNCATE app.location_audit", &[])
            .await
            .is_err()
    );

    drop(app);
    drop(store);
    db.drop_db().await;
}

#[tokio::test]
async fn location_names_limits_sql() {
    let Some(db) = TestDb::create("names_limits").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let (store, _) = db.connect_store().await;
    let app = db.connect_app().await;

    // Seed one parent site for room SQL corpus tests.
    let parent_site: i64 = app
        .query_one(
            "INSERT INTO app.sites (name) VALUES ('__Parent__') RETURNING id",
            &[],
        )
        .await
        .unwrap()
        .get(0);

    // Exercise the EXACT shared P2 corpus directly against SQL as `penatia_app`.
    let corpus = name_corpus();
    for case in &corpus {
        let site_res = app
            .query_one(
                "INSERT INTO app.sites (name) VALUES ($1) RETURNING id, name_key",
                &[&case.raw],
            )
            .await;
        if case.sql_valid_raw {
            let row = site_res.unwrap_or_else(|e| {
                panic!(
                    "SQL rejected valid raw site name {} ({:?}): {e}",
                    case.label, case.raw
                )
            });
            let id: i64 = row.get(0);
            let key: String = row.get(1);
            assert_eq!(key, ascii_fold_key(&case.raw), "case {}", case.label);
            app.execute("DELETE FROM app.sites WHERE id = $1", &[&id])
                .await
                .unwrap();

            let rrow = app
                .query_one(
                    "INSERT INTO app.rooms (site_id, name) VALUES ($1, $2) RETURNING id, name_key",
                    &[&parent_site, &case.raw],
                )
                .await
                .unwrap_or_else(|e| {
                    panic!(
                        "SQL rejected valid raw room name {} ({:?}): {e}",
                        case.label, case.raw
                    )
                });
            let rid: i64 = rrow.get(0);
            let rkey: String = rrow.get(1);
            assert_eq!(rkey, ascii_fold_key(&case.raw), "room case {}", case.label);
            app.execute("DELETE FROM app.rooms WHERE id = $1", &[&rid])
                .await
                .unwrap();
        } else {
            assert!(
                site_res.is_err(),
                "SQL accepted invalid raw site name {} ({:?})",
                case.label,
                case.raw
            );
            assert!(
                app.execute(
                    "INSERT INTO app.rooms (site_id, name) VALUES ($1, $2)",
                    &[&parent_site, &case.raw],
                )
                .await
                .is_err(),
                "SQL accepted invalid raw room name {} ({:?})",
                case.label,
                case.raw
            );
        }
    }

    // Verify ASCII-only folding & C collation directly in SQL:
    // Café (key "café") and CAFÉ (key "cafÉ") are distinct; Αθήνα and αθήνα are distinct;
    // Home/HOME and Café/café collide (ASCII A-Z folded only).
    for distinct in ["Café", "CAFÉ", "Αθήνα", "αθήνα", "Home"] {
        app.execute("INSERT INTO app.sites (name) VALUES ($1)", &[&distinct])
            .await
            .unwrap();
    }
    for dup in ["HOME", "café"] {
        assert!(
            app.execute("INSERT INTO app.sites (name) VALUES ($1)", &[&dup])
                .await
                .is_err(),
            "expected duplicate collision for {dup}"
        );
    }
    app.execute("DELETE FROM app.sites", &[]).await.unwrap();
    drop(app);

    // Exercise API creation limits (32/33 sites, 64/65 rooms, duplicate before limit, free on delete).
    let owner = Principal::User(1);
    let mut rev = 0i64;
    let mut first_site = SiteId(0);
    let mut second_site = SiteId(0);
    for i in 1..=MAX_SITES {
        let m = store
            .apply_location_change(
                &owner,
                rev,
                &LocationChange::CreateSite {
                    name: format!("Site {i}"),
                },
            )
            .await
            .unwrap();
        assert!(m.changed);
        rev = m.revision;
        if i == 1 {
            first_site = SiteId(m.id);
        } else if i == 2 {
            second_site = SiteId(m.id);
        }
    }
    // Duplicate at capacity -> DuplicateName (NOT Limit).
    assert!(matches!(
        store
            .apply_location_change(
                &owner,
                rev,
                &LocationChange::CreateSite {
                    name: "SITE 1".into(),
                },
            )
            .await,
        Err(LocationStoreError::DuplicateName(_))
    ));
    // Distinct 33rd site -> Limit.
    assert!(matches!(
        store
            .apply_location_change(
                &owner,
                rev,
                &LocationChange::CreateSite {
                    name: "Site 33".into(),
                },
            )
            .await,
        Err(LocationStoreError::Limit(_))
    ));
    // Delete frees capacity.
    rev = store
        .apply_location_change(
            &owner,
            rev,
            &LocationChange::DeleteSite {
                site_id: first_site,
            },
        )
        .await
        .unwrap()
        .revision;
    rev = store
        .apply_location_change(
            &owner,
            rev,
            &LocationChange::CreateSite {
                name: "Site 33".into(),
            },
        )
        .await
        .unwrap()
        .revision;

    // 64 rooms in second_site.
    let mut first_room = RoomId(0);
    for i in 1..=MAX_ROOMS_PER_SITE {
        let m = store
            .apply_location_change(
                &owner,
                rev,
                &LocationChange::CreateRoom {
                    site_id: second_site,
                    name: format!("Room {i}"),
                },
            )
            .await
            .unwrap();
        rev = m.revision;
        if i == 1 {
            first_room = RoomId(m.id);
        }
    }
    assert!(matches!(
        store
            .apply_location_change(
                &owner,
                rev,
                &LocationChange::CreateRoom {
                    site_id: second_site,
                    name: "ROOM 1".into(),
                },
            )
            .await,
        Err(LocationStoreError::DuplicateName(_))
    ));
    assert!(matches!(
        store
            .apply_location_change(
                &owner,
                rev,
                &LocationChange::CreateRoom {
                    site_id: second_site,
                    name: "Room 65".into(),
                },
            )
            .await,
        Err(LocationStoreError::Limit(_))
    ));
    rev = store
        .apply_location_change(
            &owner,
            rev,
            &LocationChange::DeleteRoom {
                room_id: first_room,
            },
        )
        .await
        .unwrap()
        .revision;
    let m = store
        .apply_location_change(
            &owner,
            rev,
            &LocationChange::CreateRoom {
                site_id: second_site,
                name: "Room 65".into(),
            },
        )
        .await
        .unwrap();
    assert!(m.changed);

    drop(store);
    db.drop_db().await;
}

#[tokio::test]
async fn location_store_sequences() {
    let Some(db) = TestDb::create("model_seq").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let (store, _) = db.connect_store().await;
    let owner_client = db.connect_owner().await;
    let owner = Principal::User(1);

    // Same deterministic generator and seed as pure `location_model_sequences`.
    let mut rng = StdRng::seed_from_u64(MODEL_SEED);
    let mut model = ReferenceModel::new();
    let mut next_device_id = 1i64;
    let mut seeded_plugins = BTreeSet::new();
    let steps = 1_050usize;
    let mut applied = 0usize;
    let mut retired = 0usize;
    let mut history: Vec<ModelAction> = Vec::with_capacity(steps);

    for step in 0..steps {
        let action = generate_action(&model, &mut next_device_id, &mut |n| rng.random_range(0..n));
        history.push(action.clone());
        let rev_before = model.revision;
        let events_before = model.success_events;
        let tail = || &history[history.len().saturating_sub(8)..];

        match action {
            ModelAction::Location(ref change) => {
                // Capture whether a Place target is never-declared (pending) vs retired/active.
                let pending_device = match change {
                    LocationChange::Place { device_id, .. } => {
                        !model.devices.contains_key(device_id)
                            && !model.removed.contains(device_id)
                    }
                    _ => false,
                };
                let model_res = model.apply_location(rev_before, change);
                let db_res = store
                    .apply_location_change(&owner, rev_before, change)
                    .await;
                match (&model_res, &db_res) {
                    (Ok(ModelOutcome { changed, id }), Ok(db_m)) => {
                        assert_eq!(
                            *changed,
                            db_m.changed,
                            "seed={MODEL_SEED:#x} step={step} changed mismatch; tail={:?}",
                            tail()
                        );
                        assert_eq!(
                            *id,
                            db_m.id,
                            "seed={MODEL_SEED:#x} step={step} id mismatch; tail={:?}",
                            tail()
                        );
                        assert_eq!(
                            model.revision,
                            db_m.revision,
                            "seed={MODEL_SEED:#x} step={step} rev mismatch; tail={:?}",
                            tail()
                        );
                        if *changed {
                            applied += 1;
                            assert_eq!(model.revision, rev_before + 1);
                            assert_eq!(model.success_events, events_before + 1);
                        } else {
                            assert_eq!(model.revision, rev_before);
                            assert_eq!(model.success_events, events_before);
                        }
                    }
                    (Err(model_err), Err(db_err)) => {
                        assert_store_error_matches(
                            *model_err,
                            pending_device,
                            db_err,
                            step,
                            tail(),
                        );
                        assert_eq!(model.revision, rev_before);
                        assert_eq!(model.success_events, events_before);
                    }
                    _ => panic!(
                        "seed={MODEL_SEED:#x} step={step} divergence: model={model_res:?} db={db_res:?} tail={:?}",
                        tail()
                    ),
                }
            }
            ModelAction::StaleLocation {
                expected_revision,
                ref change,
            } => {
                assert_eq!(
                    model.apply_location(expected_revision, change),
                    Err(ModelError::StaleRevision),
                    "seed={MODEL_SEED:#x} step={step}"
                );
                let db_res = store
                    .apply_location_change(&owner, expected_revision, change)
                    .await;
                assert!(
                    matches!(db_res, Err(LocationStoreError::StaleRevision)),
                    "seed={MODEL_SEED:#x} step={step} expected StaleRevision, got {db_res:?} tail={:?}",
                    tail()
                );
            }
            ModelAction::Declare {
                device_id,
                ref name,
            } => {
                let plugin = format!("plug-{}", device_id.0);
                if seeded_plugins.insert(plugin.clone()) {
                    seed_plugin(&store, &plugin).await;
                }
                model.declare(device_id);
                let dev = sample_device(device_id.0, &plugin, name, Lifecycle::Ready);
                store.save_device(&dev).await.unwrap();
            }
            ModelAction::Retire { device_id } => {
                if model.retire(device_id) {
                    let plugin = format!("plug-{}", device_id.0);
                    let pairing = Pairing {
                        enrollment: format!("{:032x}", device_id.0),
                        instance: plugin,
                        name: format!("Device {}", device_id.0),
                        credential: Some("2".repeat(64)),
                        delivery: None,
                        release: None,
                    };
                    let release = "3".repeat(64);
                    store.retire(&pairing, &release, &owner).await.unwrap();
                    retired += 1;
                }
            }
        }

        // After EVERY durable step: compare admin snapshot, revision, and success event count.
        let snap = store.locations_snapshot().await.unwrap();
        assert_eq!(
            snap.revision,
            model.revision,
            "seed={MODEL_SEED:#x} step={step} revision; tail={:?}",
            tail()
        );
        assert_eq!(
            snap.catalog,
            model.to_catalog(),
            "seed={MODEL_SEED:#x} step={step} catalog; tail={:?}",
            tail()
        );
        let success_count: i64 = owner_client
            .query_one(
                "SELECT count(*) FROM app.location_audit WHERE outcome = 'changed'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(
            usize::try_from(success_count).unwrap(),
            model.success_events,
            "seed={MODEL_SEED:#x} step={step} success_events; tail={:?}",
            tail()
        );
    }

    assert!(applied >= 150, "too few applied steps: {applied}");
    assert!(retired >= 1, "expected at least one retire step");
    eprintln!(
        "location_store_sequences: seed={MODEL_SEED:#x}, steps={steps}, applied={applied}, retired={retired}, final_rev={}, sites={}, rooms={}, active_devices={}",
        model.revision,
        model.sites.len(),
        model.rooms.len(),
        model.devices.len()
    );

    drop(owner_client);
    drop(store);
    db.drop_db().await;
}

fn assert_store_error_matches(
    model_err: ModelError,
    pending_device: bool,
    db_err: &LocationStoreError,
    step: usize,
    tail: &[ModelAction],
) {
    let ok = match (model_err, db_err) {
        (ModelError::StaleRevision, LocationStoreError::StaleRevision) => true,
        (ModelError::InvalidName, LocationStoreError::InvalidName) => true,
        (ModelError::DuplicateName, LocationStoreError::DuplicateName(_)) => true,
        (ModelError::Limit, LocationStoreError::Limit(_)) => true,
        (ModelError::RoomNotInSite, LocationStoreError::RoomNotInSite) => true,
        (
            ModelError::NotEmpty {
                device_count: md,
                room_count: mr,
            },
            LocationStoreError::NotEmpty {
                device_count: dd,
                room_count: dr,
            },
        ) => md == *dd && mr == *dr,
        // Durable-only distinction: a Place targeting a never-declared device returns
        // RegistrationPending, whereas a retired device or missing site/room returns NotFound.
        (ModelError::NotFound, LocationStoreError::RegistrationPending) => pending_device,
        (ModelError::NotFound, LocationStoreError::NotFound(_)) => !pending_device,
        _ => false,
    };
    assert!(
        ok,
        "seed={MODEL_SEED:#x} step={step} error mismatch: model={model_err:?} (pending_device={pending_device}) db={db_err:?} tail={tail:?}"
    );
}

#[tokio::test]
async fn locations_upgrade_restore() {
    let Some(db) = TestDb::create("upgrade").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };

    // 1. Apply ONLY 0001..0004 onto a fresh DB and populate every existing table.
    {
        let _guard = CONNECT_LOCK.lock().await;
        let mut owner = db.connect_owner().await;
        owner
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS public.penatia_migrations (
                     name text PRIMARY KEY,
                     applied_at timestamptz NOT NULL DEFAULT now())",
            )
            .await
            .unwrap();
        for (name, sql) in &MIGRATIONS[..4] {
            let tx = owner.transaction().await.unwrap();
            tx.batch_execute(sql).await.unwrap();
            tx.execute(
                "INSERT INTO public.penatia_migrations (name) VALUES ($1)",
                &[name],
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
        owner
            .batch_execute(&format!(
                "ALTER ROLE penatia_app PASSWORD '{}';
                 ALTER ROLE penatia_telemetry PASSWORD '{}';",
                APP_PASSWORD.replace('\'', "''"),
                TELEMETRY_PASSWORD.replace('\'', "''"),
            ))
            .await
            .unwrap();
    }

    // Populate pre-0005 rows directly through penatia_app and penatia_telemetry.
    let app = db.connect_app().await;
    app.batch_execute(
        "INSERT INTO app.plugins (id, version, sha256, manifest, state) VALUES
            ('plug-legacy', '0.1.0', repeat('a', 64), '{\"plugin\":{}}'::jsonb, 'running'),
            ('plug-host', '0.1.0', repeat('b', 64), '{\"plugin\":{}}'::jsonb, 'running'),
            ('plug-removed', '0.1.0', repeat('c', 64), '{\"plugin\":{}}'::jsonb, 'installed');
         INSERT INTO app.pairings (enrollment, instance, name, credential, delivery, release_token) VALUES
            (repeat('1', 32), 'plug-host', 'Host Mac', repeat('2', 64), 'offer', NULL),
            (repeat('4', 32), 'plug-removed', 'Old Box', NULL, NULL, repeat('5', 64));
         INSERT INTO app.devices (id, plugin_id, key, name, vendor, model, lifecycle)
            OVERRIDING SYSTEM VALUE VALUES
            (4, 'plug-legacy', 'remote', 'Daikin remote', 'Daikin', 'SF32', 'ready'),
            (5, 'plug-host', 'host', 'MacBook', 'Apple', 'M4', 'unavailable'),
            (6, 'plug-removed', 'old', 'Removed unit', NULL, NULL, 'removed');
         SELECT setval(pg_get_serial_sequence('app.devices', 'id'), 6);
         INSERT INTO app.endpoints (device_id, number, device_type, label) VALUES
            (4, 1, 769, 'AC'), (5, 1, NULL, 'CPU');
         INSERT INTO app.capabilities (id, device_id, endpoint, cluster, attribute, extension, value_type, readable, writable, fidelity)
            OVERRIDING SYSTEM VALUE VALUES
            (10, 4, 1, 513, 17, NULL, 'float', true, true, 'assumed'),
            (11, 5, 1, NULL, NULL, 'x.host.cpu', 'float', true, false, 'reported');
         SELECT setval(pg_get_serial_sequence('app.capabilities', 'id'), 11);
         INSERT INTO app.principals (id, kind, name, token_sha256)
            OVERRIDING SYSTEM VALUE VALUES
            (1, 'user', 'owner', decode(repeat('11', 32), 'hex'));
         SELECT setval(pg_get_serial_sequence('app.principals', 'id'), 1);
         INSERT INTO app.grants (principal_id, scope, privilege) VALUES (1, 'all', 'admin');
         INSERT INTO app.audit (principal, kind, device_id, endpoint, capability, detail)
            VALUES ('user:1', 'action_succeeded', 4, 1, '0x0201/0x0011', 'set 24.5');
         INSERT INTO app.plugin_kv (plugin_id, key, value) VALUES ('plug-legacy', 'k', E'\\\\x0102');",
    )
    .await
    .unwrap();

    // Seed telemetry row before 0005.
    {
        let mut tcfg: tokio_postgres::Config = db.owner_url.parse().unwrap();
        tcfg.user("penatia_telemetry").password(TELEMETRY_PASSWORD);
        let (tclient, tconn) = tcfg.connect(NoTls).await.unwrap();
        tokio::spawn(tconn);
        tclient
            .batch_execute(
                "SELECT telemetry.ensure_partition((now() AT TIME ZONE 'UTC')::date);
                 INSERT INTO telemetry.telemetry (ts, device_id, metric_id, value)
                 VALUES (now(), 4, 10, 24.5), (now(), 5, 11, 42.0);",
            )
            .await
            .unwrap();
    }

    // Snapshot every pre-0005 table for the A1 migration diff gate.
    async fn snapshot_legacy_tables(client: &tokio_postgres::Client) -> Vec<(String, Vec<String>)> {
        let queries = [
            (
                "plugins",
                "SELECT id || '|' || version || '|' || state FROM app.plugins ORDER BY id",
            ),
            (
                "pairings",
                "SELECT enrollment || '|' || instance || '|' || name || '|' || coalesce(credential,'') || '|' || coalesce(release_token,'') FROM app.pairings ORDER BY enrollment",
            ),
            (
                "devices",
                "SELECT id::text || '|' || plugin_id || '|' || key || '|' || name || '|' || lifecycle FROM app.devices ORDER BY id",
            ),
            (
                "endpoints",
                "SELECT device_id::text || '|' || number::text || '|' || label FROM app.endpoints ORDER BY device_id, number",
            ),
            (
                "capabilities",
                "SELECT id::text || '|' || device_id::text || '|' || endpoint::text || '|' || coalesce(extension, cluster::text || '/' || attribute::text) FROM app.capabilities ORDER BY id",
            ),
            (
                "principals",
                "SELECT id::text || '|' || kind || '|' || name FROM app.principals ORDER BY id",
            ),
            (
                "grants",
                "SELECT principal_id::text || '|' || scope || '|' || privilege FROM app.grants ORDER BY id",
            ),
            (
                "audit",
                "SELECT seq::text || '|' || principal || '|' || kind || '|' || coalesce(device_id::text,'') || '|' || detail FROM app.audit ORDER BY seq",
            ),
            (
                "plugin_kv",
                "SELECT plugin_id || '|' || key || '|' || encode(value, 'hex') FROM app.plugin_kv ORDER BY plugin_id, key",
            ),
            (
                "telemetry",
                "SELECT device_id::text || '|' || metric_id::text || '|' || value::text FROM telemetry.telemetry ORDER BY device_id, metric_id",
            ),
        ];
        let mut out = Vec::new();
        for (name, sql) in queries {
            let rows: Vec<String> = client
                .query(sql, &[])
                .await
                .unwrap()
                .into_iter()
                .map(|r| r.get(0))
                .collect();
            out.push((name.to_owned(), rows));
        }
        out
    }

    let before_upgrade = snapshot_legacy_tables(&app).await;

    // 2. Apply 0005 through Store::connect, then run a second Store::connect AND direct SQL re-run.
    let (store, applied) = db.connect_store().await;
    assert_eq!(applied, vec!["0005_locations.sql"]);
    let (store_again, applied_again) = db.connect_store().await;
    assert!(applied_again.is_empty());
    drop(store_again);
    // Direct re-execution of 0005_locations.sql is idempotent.
    let owner_client = db.connect_owner().await;
    owner_client.batch_execute(MIGRATIONS[4].1).await.unwrap();

    // 3. Diff every pre-existing table BEFORE vs AFTER 0005 (A1 gate).
    let after_upgrade = snapshot_legacy_tables(&app).await;
    assert_eq!(before_upgrade, after_upgrade, "A1 migration diff failed");

    // All existing devices start unassigned; revision=0; no synthetic sites/rooms/audit.
    let snap = store.locations_snapshot().await.unwrap();
    assert_eq!(snap.revision, 0);
    assert!(snap.catalog.sites.is_empty());
    assert!(snap.catalog.rooms.is_empty());
    assert_eq!(
        snap.catalog.placements.get(&DeviceId(4)),
        Some(&Placement::Unassigned)
    );
    assert_eq!(
        snap.catalog.placements.get(&DeviceId(5)),
        Some(&Placement::Unassigned)
    );
    assert!(!snap.catalog.placements.contains_key(&DeviceId(6))); // removed excluded
    assert!(store.location_audit(50).await.unwrap().is_empty());

    // 4. Place devices, redeclare (`save_device`) -> placement preserved!
    let owner = Principal::User(1);
    let s = store
        .apply_location_change(
            &owner,
            0,
            &LocationChange::CreateSite {
                name: "Home".into(),
            },
        )
        .await
        .unwrap();
    let r = store
        .apply_location_change(
            &owner,
            s.revision,
            &LocationChange::CreateRoom {
                site_id: SiteId(s.id),
                name: "Study".into(),
            },
        )
        .await
        .unwrap();
    let p4 = store
        .apply_location_change(
            &owner,
            r.revision,
            &LocationChange::Place {
                device_id: DeviceId(4),
                site_id: Some(SiteId(s.id)),
                room_id: Some(RoomId(r.id)),
            },
        )
        .await
        .unwrap();
    let p5 = store
        .apply_location_change(
            &owner,
            p4.revision,
            &LocationChange::Place {
                device_id: DeviceId(5),
                site_id: Some(SiteId(s.id)),
                room_id: None,
            },
        )
        .await
        .unwrap();

    // Redeclare device 4 with updated name -> placement survives!
    let mut redeclared = sample_device(4, "plug-legacy", "Daikin Renamed", Lifecycle::Ready);
    redeclared.key = "remote".to_owned();
    store.save_device(&redeclared).await.unwrap();
    let snap = store.locations_snapshot().await.unwrap();
    assert_eq!(
        snap.catalog.placements.get(&DeviceId(4)),
        Some(&Placement::Room(SiteId(s.id), RoomId(r.id)))
    );

    // 5. Delete highest-ID site/room, reconnect (restart), recreate -> IDs never recycle!
    let s_hi = store
        .apply_location_change(
            &owner,
            p5.revision,
            &LocationChange::CreateSite {
                name: "Temp".into(),
            },
        )
        .await
        .unwrap();
    let r_hi = store
        .apply_location_change(
            &owner,
            s_hi.revision,
            &LocationChange::CreateRoom {
                site_id: SiteId(s_hi.id),
                name: "TempRoom".into(),
            },
        )
        .await
        .unwrap();
    let d_r = store
        .apply_location_change(
            &owner,
            r_hi.revision,
            &LocationChange::DeleteRoom {
                room_id: RoomId(r_hi.id),
            },
        )
        .await
        .unwrap();
    let d_s = store
        .apply_location_change(
            &owner,
            d_r.revision,
            &LocationChange::DeleteSite {
                site_id: SiteId(s_hi.id),
            },
        )
        .await
        .unwrap();
    // Simulate restart by reconnecting a brand-new Store.
    drop(store);
    let (store, applied_restart) = db.connect_store().await;
    assert!(applied_restart.is_empty());
    let s_next = store
        .apply_location_change(
            &owner,
            d_s.revision,
            &LocationChange::CreateSite {
                name: "Temp".into(),
            },
        )
        .await
        .unwrap();
    assert!(
        s_next.id > s_hi.id,
        "site ID must not recycle after restart"
    );
    let r_next = store
        .apply_location_change(
            &owner,
            s_next.revision,
            &LocationChange::CreateRoom {
                site_id: SiteId(s_next.id),
                name: "TempRoom".into(),
            },
        )
        .await
        .unwrap();
    assert!(
        r_next.id > r_hi.id,
        "room ID must not recycle after restart"
    );

    // 6. Retirement clears placement, writes `place` event with reason="retired",
    //    late declaration leaves it removed+unassigned, and new device starts unassigned.
    let pairing = Pairing {
        enrollment: "1".repeat(32),
        instance: "plug-host".into(),
        name: "Host Mac".into(),
        credential: Some("2".repeat(64)),
        delivery: None,
        release: None,
    };
    let rev_before_retire = r_next.revision;
    store
        .retire(&pairing, &"9".repeat(64), &Principal::User(77))
        .await
        .unwrap();
    let snap = store.locations_snapshot().await.unwrap();
    assert_eq!(snap.revision, rev_before_retire + 1);
    assert!(!snap.catalog.placements.contains_key(&DeviceId(5)));
    let events = store.location_audit(5).await.unwrap();
    assert_eq!(events[0].op, "place");
    assert_eq!(events[0].principal, "user:77");
    assert_eq!(events[0].reason.as_deref(), Some("retired"));
    assert_eq!(events[0].revision, Some(rev_before_retire + 1));
    assert_eq!(
        events[0].before.as_ref().unwrap().site.as_ref().unwrap().id,
        s.id
    );
    assert!(events[0].after.as_ref().unwrap().site.is_none());
    assert!(events[0].after.as_ref().unwrap().room.is_none());

    // Late declaration on retired plugin stays removed and unassigned.
    let mut late = sample_device(5, "plug-host", "MacBook", Lifecycle::Ready);
    late.key = "host".to_owned();
    store.save_device(&late).await.unwrap();
    let row = owner_client
        .query_one(
            "SELECT lifecycle, site_id, room_id FROM app.devices WHERE id = 5",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, &str>(0), "removed");
    assert_eq!(row.get::<_, Option<i64>>(1), None);
    assert_eq!(row.get::<_, Option<i64>>(2), None);

    // New device with same name starts unassigned.
    seed_plugin(&store, "plug-host-new").await;
    store
        .save_device(&sample_device(
            9,
            "plug-host-new",
            "MacBook",
            Lifecycle::Ready,
        ))
        .await
        .unwrap();
    let snap = store.locations_snapshot().await.unwrap();
    assert_eq!(
        snap.catalog.placements.get(&DeviceId(9)),
        Some(&Placement::Unassigned)
    );

    // Retiring an UNASSIGNED device adds ZERO revision bump and ZERO audit events.
    let rev_before_unassigned_retire = snap.revision;
    let audit_before = store.location_audit(100).await.unwrap().len();
    let p_new = Pairing {
        enrollment: "8".repeat(32),
        instance: "plug-host-new".into(),
        name: "MacBook".into(),
        credential: Some("7".repeat(64)),
        delivery: None,
        release: None,
    };
    store
        .retire(&p_new, &"6".repeat(64), &Principal::User(1))
        .await
        .unwrap();
    assert_eq!(
        store.locations_snapshot().await.unwrap().revision,
        rev_before_unassigned_retire
    );
    assert_eq!(store.location_audit(100).await.unwrap().len(), audit_before);

    drop(owner_client);
    drop(app);
    drop(store);
    db.drop_db().await;
}

#[tokio::test]
async fn locations_races() {
    let Some(db) = TestDb::create("races").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let (store, _) = db.connect_store().await;
    let owner_client = db.connect_owner().await;
    let owner = Principal::User(1);

    seed_plugin(&store, "p1").await;
    seed_plugin(&store, "p2").await;
    store
        .save_device(&sample_device(1, "p1", "Dev 1", Lifecycle::Ready))
        .await
        .unwrap();
    store
        .save_device(&sample_device(2, "p2", "Dev 2", Lifecycle::Ready))
        .await
        .unwrap();

    let s1 = store
        .apply_location_change(
            &owner,
            0,
            &LocationChange::CreateSite {
                name: "Home".into(),
            },
        )
        .await
        .unwrap();
    let s2 = store
        .apply_location_change(
            &owner,
            s1.revision,
            &LocationChange::CreateSite {
                name: "Office".into(),
            },
        )
        .await
        .unwrap();
    let r1 = store
        .apply_location_change(
            &owner,
            s2.revision,
            &LocationChange::CreateRoom {
                site_id: SiteId(s1.id),
                name: "Study".into(),
            },
        )
        .await
        .unwrap();

    // 1. Race move vs move from same revision -> exactly 1 succeeds, 1 StaleRevision.
    {
        let rev = r1.revision;
        let barrier = Arc::new(Barrier::new(2));
        let (st1, st2) = (store.clone(), store.clone());
        let (b1, b2) = (barrier.clone(), barrier.clone());
        let (o1, o2) = (owner.clone(), owner.clone());
        let t1 = tokio::spawn(async move {
            b1.wait().await;
            st1.apply_location_change(
                &o1,
                rev,
                &LocationChange::Place {
                    device_id: DeviceId(1),
                    site_id: Some(SiteId(s1.id)),
                    room_id: Some(RoomId(r1.id)),
                },
            )
            .await
        });
        let t2 = tokio::spawn(async move {
            b2.wait().await;
            st2.apply_location_change(
                &o2,
                rev,
                &LocationChange::Place {
                    device_id: DeviceId(1),
                    site_id: Some(SiteId(s2.id)),
                    room_id: None,
                },
            )
            .await
        });
        let (a, b) = tokio::join!(t1, t2);
        let (a, b) = (a.unwrap(), b.unwrap());
        let ok_count = usize::from(a.is_ok()) + usize::from(b.is_ok());
        let stale_count = usize::from(matches!(a, Err(LocationStoreError::StaleRevision)))
            + usize::from(matches!(b, Err(LocationStoreError::StaleRevision)));
        assert_eq!(
            (ok_count, stale_count),
            (1, 1),
            "move/move race: {a:?} {b:?}"
        );
    }

    // 2. Race placement vs target room deletion.
    {
        let r_del = store
            .apply_location_change(
                &owner,
                store.locations_snapshot().await.unwrap().revision,
                &LocationChange::CreateRoom {
                    site_id: SiteId(s2.id),
                    name: "Lab".into(),
                },
            )
            .await
            .unwrap();
        let rev = r_del.revision;
        let barrier = Arc::new(Barrier::new(2));
        let (st1, st2) = (store.clone(), store.clone());
        let (b1, b2) = (barrier.clone(), barrier.clone());
        let (o1, o2) = (owner.clone(), owner.clone());
        let t1 = tokio::spawn(async move {
            b1.wait().await;
            st1.apply_location_change(
                &o1,
                rev,
                &LocationChange::Place {
                    device_id: DeviceId(2),
                    site_id: Some(SiteId(s2.id)),
                    room_id: Some(RoomId(r_del.id)),
                },
            )
            .await
        });
        let t2 = tokio::spawn(async move {
            b2.wait().await;
            st2.apply_location_change(
                &o2,
                rev,
                &LocationChange::DeleteRoom {
                    room_id: RoomId(r_del.id),
                },
            )
            .await
        });
        let (a, b) = tokio::join!(t1, t2);
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(
            usize::from(a.is_ok()) + usize::from(b.is_ok()),
            1,
            "place/delete race: {a:?} {b:?}"
        );
        assert_eq!(
            usize::from(matches!(a, Err(LocationStoreError::StaleRevision)))
                + usize::from(matches!(b, Err(LocationStoreError::StaleRevision))),
            1
        );
    }

    // 3. Race placement vs redeclaration (`save_device`): no deadlock, placement survives!
    {
        let rev = store.locations_snapshot().await.unwrap().revision;
        let barrier = Arc::new(Barrier::new(2));
        let (st1, st2) = (store.clone(), store.clone());
        let (b1, b2) = (barrier.clone(), barrier.clone());
        let o1 = owner.clone();
        let t1 = tokio::spawn(async move {
            b1.wait().await;
            st1.apply_location_change(
                &o1,
                rev,
                &LocationChange::Place {
                    device_id: DeviceId(1),
                    site_id: Some(SiteId(s1.id)),
                    room_id: Some(RoomId(r1.id)),
                },
            )
            .await
        });
        let t2 = tokio::spawn(async move {
            b2.wait().await;
            let dev = sample_device(1, "p1", "Dev 1 Redeclared", Lifecycle::Ready);
            st2.save_device(&dev).await
        });
        let (a, b) = tokio::join!(t1, t2);
        a.unwrap().unwrap();
        b.unwrap().unwrap();
        let snap = store.locations_snapshot().await.unwrap();
        assert_eq!(
            snap.catalog.placements.get(&DeviceId(1)),
            Some(&Placement::Room(SiteId(s1.id), RoomId(r1.id)))
        );
    }

    // 4. Race placement vs retirement: valid sequential outcome, no deadlock, exact audit!
    {
        let rev = store.locations_snapshot().await.unwrap().revision;
        let barrier = Arc::new(Barrier::new(2));
        let (st1, st2) = (store.clone(), store.clone());
        let (b1, b2) = (barrier.clone(), barrier.clone());
        let (o1, o2) = (owner.clone(), owner.clone());
        let t1 = tokio::spawn(async move {
            b1.wait().await;
            st1.apply_location_change(
                &o1,
                rev,
                &LocationChange::Place {
                    device_id: DeviceId(2),
                    site_id: Some(SiteId(s1.id)),
                    room_id: None,
                },
            )
            .await
        });
        let t2 = tokio::spawn(async move {
            b2.wait().await;
            let pairing = Pairing {
                enrollment: "a".repeat(32),
                instance: "p2".into(),
                name: "Dev 2".into(),
                credential: Some("b".repeat(64)),
                delivery: None,
                release: None,
            };
            st2.retire(&pairing, &"c".repeat(64), &o2).await
        });
        let (place_res, retire_res) = tokio::join!(t1, t2);
        let place_res = place_res.unwrap();
        retire_res.unwrap().unwrap();
        // Either place won before retire (then retire detached it -> 2 bumps) or retire won first
        // (then place saw NotFound or StaleRevision).
        let snap = store.locations_snapshot().await.unwrap();
        assert!(!snap.catalog.placements.contains_key(&DeviceId(2)));
        assert!(
            place_res.is_ok()
                || matches!(
                    place_res,
                    Err(LocationStoreError::NotFound(_) | LocationStoreError::StaleRevision)
                ),
            "unexpected place/retire outcome: {place_res:?}"
        );
    }

    // 5. Competing creates for the final site slot (32nd), then retry loser -> Limit!
    {
        let mut rev = store.locations_snapshot().await.unwrap().revision;
        let existing_sites = store
            .locations_snapshot()
            .await
            .unwrap()
            .catalog
            .sites
            .len();
        for i in existing_sites..(MAX_SITES - 1) {
            rev = store
                .apply_location_change(
                    &owner,
                    rev,
                    &LocationChange::CreateSite {
                        name: format!("FillSite {i}"),
                    },
                )
                .await
                .unwrap()
                .revision;
        }
        assert_eq!(
            store
                .locations_snapshot()
                .await
                .unwrap()
                .catalog
                .sites
                .len(),
            MAX_SITES - 1
        );
        let barrier = Arc::new(Barrier::new(2));
        let (st1, st2) = (store.clone(), store.clone());
        let (b1, b2) = (barrier.clone(), barrier.clone());
        let (o1, o2) = (owner.clone(), owner.clone());
        let t1 = tokio::spawn(async move {
            b1.wait().await;
            st1.apply_location_change(
                &o1,
                rev,
                &LocationChange::CreateSite {
                    name: "Final Winner A".into(),
                },
            )
            .await
        });
        let t2 = tokio::spawn(async move {
            b2.wait().await;
            st2.apply_location_change(
                &o2,
                rev,
                &LocationChange::CreateSite {
                    name: "Final Winner B".into(),
                },
            )
            .await
        });
        let (a, b) = tokio::join!(t1, t2);
        let (a, b) = (a.unwrap(), b.unwrap());
        let (winner_rev, loser_name) = match (a, b) {
            (Ok(m), Err(LocationStoreError::StaleRevision)) => (m.revision, "Final Winner B"),
            (Err(LocationStoreError::StaleRevision), Ok(m)) => (m.revision, "Final Winner A"),
            other => panic!("unexpected final-slot race result: {other:?}"),
        };
        assert_eq!(
            store
                .locations_snapshot()
                .await
                .unwrap()
                .catalog
                .sites
                .len(),
            MAX_SITES
        );
        // Retry loser at new revision -> MUST fail with Limit (409).
        let retry = store
            .apply_location_change(
                &owner,
                winner_rev,
                &LocationChange::CreateSite {
                    name: loser_name.into(),
                },
            )
            .await;
        assert!(
            matches!(retry, Err(LocationStoreError::Limit(_))),
            "expected Limit on retry, got {retry:?}"
        );
    }

    // 6. Forced audit failure rolls back BOTH location mutations AND retirement atomically.
    {
        let snap_before = store.locations_snapshot().await.unwrap();
        let audit_before: i64 = owner_client
            .query_one("SELECT count(*) FROM app.location_audit", &[])
            .await
            .unwrap()
            .get(0);

        owner_client
            .batch_execute(
                "CREATE FUNCTION app.fail_location_audit_for_test() RETURNS trigger
                 LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected audit fault'; END $$;
                 CREATE TRIGGER inject_audit_fault
                 BEFORE INSERT ON app.location_audit
                 FOR EACH ROW EXECUTE FUNCTION app.fail_location_audit_for_test();",
            )
            .await
            .unwrap();

        // Mutation fails Unavailable and leaves state + revision unchanged.
        let mut_err = store
            .apply_location_change(
                &owner,
                snap_before.revision,
                &LocationChange::RenameSite {
                    site_id: SiteId(s1.id),
                    name: "Should Rollback".into(),
                },
            )
            .await;
        assert!(matches!(mut_err, Err(LocationStoreError::Unavailable(_))));
        assert_eq!(store.locations_snapshot().await.unwrap(), snap_before);

        // Retirement of placed device 1 fails AND rolls back pairing + device removal!
        let pairing = Pairing {
            enrollment: "f".repeat(32),
            instance: "p1".into(),
            name: "Dev 1".into(),
            credential: Some("e".repeat(64)),
            delivery: None,
            release: None,
        };
        let retire_err = store.retire(&pairing, &"d".repeat(64), &owner).await;
        assert!(retire_err.is_err());
        assert_eq!(store.locations_snapshot().await.unwrap(), snap_before);
        assert!(
            store
                .pairings()
                .await
                .unwrap()
                .iter()
                .all(|p| p.instance != "p1"),
            "revocation tombstone must roll back when audit fails"
        );

        // Denial log failure also returns Unavailable without touching state or revision.
        let denial_err = store
            .log_location_denial(&Principal::Agent(9), LocationDenialOp::ChangeLocations)
            .await;
        assert!(matches!(
            denial_err,
            Err(LocationStoreError::Unavailable(_))
        ));
        assert_eq!(store.locations_snapshot().await.unwrap(), snap_before);

        owner_client
            .batch_execute(
                "DROP TRIGGER inject_audit_fault ON app.location_audit;
                 DROP FUNCTION app.fail_location_audit_for_test();",
            )
            .await
            .unwrap();

        let audit_after: i64 = owner_client
            .query_one("SELECT count(*) FROM app.location_audit", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(audit_before, audit_after);
    }

    // Verify final P5 invariant: committed revision == committed success audit events!
    let final_snap = store.locations_snapshot().await.unwrap();
    let success_events: i64 = owner_client
        .query_one(
            "SELECT count(*) FROM app.location_audit WHERE outcome = 'changed'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(final_snap.revision, success_events);

    drop(owner_client);
    drop(store);
    db.drop_db().await;
}
