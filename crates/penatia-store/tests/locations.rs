//! PostgreSQL integration tests for Penatia #3 (P1–P5, A1–A3, A5).
//!
//! Each test creates its own isolated disposable database on the server named by
//! `PENATIA_TEST_DATABASE_URL` and drops it on exit. Skipped unless
//! `PENATIA_TEST_DATABASE_URL` is set (required in CI and acceptance runs).

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use penatia_core::locations::verify_support::{
    MODEL_SEED, ModelAction, ModelError, ModelOutcome, ReferenceModel, generate_action, name_corpus,
};
use penatia_core::locations::{
    LocationChange, MAX_ROOMS_PER_SITE, MAX_SITES, PlaceEntry, Placement, RoomId, SiteId,
    ascii_fold_key,
};
use penatia_core::model::{
    Access, CapabilityId, CapabilitySchema, DeviceId, Fidelity, Lifecycle, Principal, SeriesId,
    UnixMillis, ValueType,
};
use penatia_core::registry::{Capability, Device, Endpoint};
use penatia_store::{
    DbConfig, LocationAuditEvent, LocationAuditQuery, LocationAuditRef, LocationAuditSnapshot,
    LocationAuditTarget, LocationDenialOp, LocationStoreError, MIGRATIONS, Pairing,
    PlaceBucketsQuery, PlaceFilter, PlacePointsQuery, PlacementCaller, PlacementClock,
    PlacementSpanKind, PlacementsQuery, PlacementsTarget, PointReadingReason, RatioSpec, Store,
    TelemetrySeriesKind,
};
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use tokio::sync::Mutex as AsyncMutex;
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
                 RETURNING outcome, op, revision, target_kind, target_id, before_snapshot::text, after_snapshot::text, reason",
                &[&op],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, String>(0), "denied");
        assert_eq!(row.get::<_, String>(1), op);
        assert_eq!(row.get::<_, Option<i64>>(2), None);
        assert_eq!(row.get::<_, Option<String>>(3), None);
        assert_eq!(row.get::<_, Option<i64>>(4), None);
        assert_eq!(row.get::<_, Option<String>>(5), None);
        assert_eq!(row.get::<_, Option<String>>(6), None);
        assert_eq!(
            row.get::<_, Option<String>>(7).as_deref(),
            Some("forbidden")
        );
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
                        !model.devices.contains_key(device_id) && !model.removed.contains(device_id)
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
         INSERT INTO app.capabilities (id, device_id, endpoint, cluster, attribute, extension, value_type, readable, writable, unit, min_value, max_value, fidelity)
            OVERRIDING SYSTEM VALUE VALUES
            (10, 4, 1, 513, 17, NULL, 'float', true, true, '°C', 18.0, 32.0, 'assumed'),
            (11, 5, 1, NULL, NULL, 'x.host.cpu', 'float', true, false, '%', 0.0, 100.0, 'reported');
         SELECT setval(pg_get_serial_sequence('app.capabilities', 'id'), 11);
         INSERT INTO app.principals (id, kind, name, token_sha256)
            OVERRIDING SYSTEM VALUE VALUES
            (1, 'user', 'owner', decode(repeat('11', 32), 'hex'));
         SELECT setval(pg_get_serial_sequence('app.principals', 'id'), 1);
         INSERT INTO app.grants (principal_id, scope, device_id, privilege, expires_at) VALUES
            (1, 'all', NULL, 'admin', NULL),
            (1, 'device', 4, 'view', '2030-01-01 00:00:00+00');
         INSERT INTO app.audit (principal, kind, device_id, endpoint, capability, detail)
            VALUES ('user:1', 'action_succeeded', 4, 1, '0x0201/0x0011', 'set 24.5');
         INSERT INTO app.plugin_kv (plugin_id, key, value) VALUES ('plug-legacy', 'k', E'\\\\x0102');",
    )
    .await
    .unwrap();

    // Seed telemetry rows with explicit timestamps before 0005.
    {
        let mut tcfg: tokio_postgres::Config = db.owner_url.parse().unwrap();
        tcfg.user("penatia_telemetry").password(TELEMETRY_PASSWORD);
        let (tclient, tconn) = tcfg.connect(NoTls).await.unwrap();
        tokio::spawn(tconn);
        tclient
            .batch_execute(
                "SELECT telemetry.ensure_partition((now() AT TIME ZONE 'UTC')::date);
                 INSERT INTO telemetry.telemetry (ts, device_id, metric_id, value)
                 VALUES (date_trunc('second', now()) - interval '20 seconds', 4, 10, 24.5),
                        (date_trunc('second', now()) - interval '10 seconds', 5, 11, 42.0);",
            )
            .await
            .unwrap();
    }

    // Snapshot EVERY complete row of every pre-0005 table as structured JSON values,
    // excluding ONLY the two added device columns (`site_id`, `room_id`) for A1.
    async fn snapshot_legacy_tables(
        client: &tokio_postgres::Client,
    ) -> Vec<(String, Vec<serde_json::Value>)> {
        let queries = [
            (
                "plugins",
                "SELECT to_jsonb(t)::text FROM app.plugins t ORDER BY id",
            ),
            (
                "pairings",
                "SELECT to_jsonb(t)::text FROM app.pairings t ORDER BY enrollment",
            ),
            (
                "devices",
                "SELECT (to_jsonb(t) - 'site_id' - 'room_id')::text FROM app.devices t ORDER BY id",
            ),
            (
                "endpoints",
                "SELECT to_jsonb(t)::text FROM app.endpoints t ORDER BY device_id, number",
            ),
            (
                "capabilities",
                "SELECT to_jsonb(t)::text FROM app.capabilities t ORDER BY id",
            ),
            (
                "principals",
                "SELECT to_jsonb(t)::text FROM app.principals t ORDER BY id",
            ),
            (
                "grants",
                "SELECT to_jsonb(t)::text FROM app.grants t ORDER BY id",
            ),
            (
                "audit",
                "SELECT to_jsonb(t)::text FROM app.audit t ORDER BY seq",
            ),
            (
                "plugin_kv",
                "SELECT to_jsonb(t)::text FROM app.plugin_kv t ORDER BY plugin_id, key",
            ),
            (
                "telemetry",
                "SELECT to_jsonb(t)::text FROM telemetry.telemetry t ORDER BY ts, device_id, metric_id",
            ),
        ];
        let mut out = Vec::new();
        for (name, sql) in queries {
            let rows: Vec<serde_json::Value> = client
                .query(sql, &[])
                .await
                .unwrap()
                .into_iter()
                .map(|r| {
                    let text: String = r.get(0);
                    serde_json::from_str(&text).expect("valid row jsonb")
                })
                .collect();
            assert!(!rows.is_empty(), "legacy table {name} must be populated");
            out.push((name.to_owned(), rows));
        }
        out
    }

    let before_upgrade = snapshot_legacy_tables(&app).await;

    // 2. Apply remaining migrations (0005+) through Store::connect, then run a second Store::connect AND direct SQL re-run.
    let (store, applied) = db.connect_store().await;
    let expected: Vec<&str> = MIGRATIONS[4..].iter().map(|(name, _)| *name).collect();
    assert_eq!(applied, expected);
    let (store_again, applied_again) = db.connect_store().await;
    assert!(applied_again.is_empty());
    drop(store_again);
    // Direct re-execution of 0005_locations.sql is idempotent.
    let owner_client = db.connect_owner().await;
    owner_client.batch_execute(MIGRATIONS[4].1).await.unwrap();

    // 3. Diff every complete pre-existing row BEFORE vs AFTER 0005 (A1 gate).
    let after_upgrade = snapshot_legacy_tables(&app).await;
    assert_eq!(
        before_upgrade, after_upgrade,
        "A1 full-row migration diff failed"
    );
    // Assert both new device columns (`site_id`, `room_id`) are NULL on every pre-existing row.
    let device_loc_rows = app
        .query(
            "SELECT id, site_id, room_id FROM app.devices ORDER BY id",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(device_loc_rows.len(), 3);
    for row in &device_loc_rows {
        let id: i64 = row.get(0);
        assert_eq!(
            row.get::<_, Option<i64>>(1),
            None,
            "device {id} site_id must be NULL after 0005"
        );
        assert_eq!(
            row.get::<_, Option<i64>>(2),
            None,
            "device {id} room_id must be NULL after 0005"
        );
    }
    let total_rows: usize = after_upgrade.iter().map(|(_, r)| r.len()).sum();
    eprintln!(
        "A1 full-row upgrade diff: {} legacy tables, {} complete rows identical; all 3 pre-existing devices have site_id=NULL room_id=NULL",
        after_upgrade.len(),
        total_rows
    );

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

async fn wait_for_blocked_app_backends(
    owner_client: &tokio_postgres::Client,
    db_name: &str,
    exclude_pids: &[i32],
    expected_count: usize,
) -> Vec<i32> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let rows = owner_client
            .query(
                "SELECT pid FROM pg_stat_activity
                 WHERE datname = $1
                   AND usename = 'penatia_app'
                   AND wait_event_type = 'Lock'
                   AND NOT (pid = ANY($2))
                 ORDER BY pid",
                &[&db_name, &exclude_pids],
            )
            .await
            .unwrap();
        let pids: Vec<i32> = rows.into_iter().map(|r| r.get(0)).collect();
        if pids.len() >= expected_count {
            return pids;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {expected_count} blocked penatia_app backends (saw {pids:?})"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

async fn audit_suffix(store: &Store, after_seq: i64) -> Vec<LocationAuditEvent> {
    let mut events: Vec<LocationAuditEvent> = store
        .location_audit(100)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.seq > after_seq)
        .collect();
    events.sort_by_key(|e| e.seq);
    events
}

async fn latest_audit_seq(store: &Store) -> i64 {
    store
        .location_audit(1)
        .await
        .unwrap()
        .first()
        .map_or(0, |e| e.seq)
}

fn snap_empty() -> LocationAuditSnapshot {
    LocationAuditSnapshot {
        site: None,
        room: None,
    }
}

fn snap_site(id: i64, name: &str) -> LocationAuditSnapshot {
    LocationAuditSnapshot {
        site: Some(LocationAuditRef {
            id,
            name: name.to_owned(),
        }),
        room: None,
    }
}

fn snap_room(
    site_id: i64,
    site_name: &str,
    room_id: i64,
    room_name: &str,
) -> LocationAuditSnapshot {
    LocationAuditSnapshot {
        site: Some(LocationAuditRef {
            id: site_id,
            name: site_name.to_owned(),
        }),
        room: Some(LocationAuditRef {
            id: room_id,
            name: room_name.to_owned(),
        }),
    }
}

#[allow(clippy::too_many_arguments)]
fn assert_audit_event(
    ev: &LocationAuditEvent,
    principal: &str,
    op: &str,
    revision: i64,
    target_kind: &str,
    target_id: i64,
    before: Option<LocationAuditSnapshot>,
    after: Option<LocationAuditSnapshot>,
    reason: Option<&str>,
) {
    assert_eq!(ev.principal, principal);
    assert_eq!(ev.outcome, "changed");
    assert_eq!(ev.op, op);
    assert_eq!(ev.revision, Some(revision));
    assert_eq!(
        ev.target,
        Some(LocationAuditTarget {
            kind: target_kind.to_owned(),
            id: target_id,
        })
    );
    assert_eq!(ev.before, before);
    assert_eq!(ev.after, after);
    assert_eq!(ev.reason.as_deref(), reason);
}

#[tokio::test]
async fn locations_races() {
    let Some(db) = TestDb::create("races").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let (store, _) = db.connect_store().await;
    let owner_client = db.connect_owner().await;
    let mut gatekeeper = db.connect_app().await;
    let gk_pid: i32 = gatekeeper
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    let owner = Principal::User(1);

    for p in ["p1", "p2", "p3", "p4", "p_multi"] {
        seed_plugin(&store, p).await;
    }
    store
        .save_device(&sample_device(1, "p1", "Dev 1", Lifecycle::Ready))
        .await
        .unwrap();
    store
        .save_device(&sample_device(2, "p2", "Dev 2", Lifecycle::Ready))
        .await
        .unwrap();
    store
        .save_device(&sample_device(3, "p3", "Dev 3", Lifecycle::Ready))
        .await
        .unwrap();
    store
        .save_device(&sample_device(4, "p4", "Dev 4", Lifecycle::Ready))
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

    // 1. Race move vs move from known Unassigned pre-state:
    //    hold location_revision FOR UPDATE, observe BOTH contending PG backends blocked,
    //    release, and assert exact winner state + 1-row ordered audit suffix.
    {
        let rev = r1.revision;
        let seq_before = latest_audit_seq(&store).await;
        let tx = gatekeeper.transaction().await.unwrap();
        tx.query_one(
            "SELECT revision FROM app.location_revision WHERE singleton = 1 FOR UPDATE",
            &[],
        )
        .await
        .unwrap();

        let (st1, st2) = (store.clone(), store.clone());
        let (o1, o2) = (owner.clone(), owner.clone());
        let t1 = tokio::spawn(async move {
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

        let blocked = wait_for_blocked_app_backends(&owner_client, &db.db_name, &[gk_pid], 2).await;
        assert_eq!(blocked.len(), 2);
        tx.rollback().await.unwrap();

        let (a, b) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(t1, t2) })
            .await
            .expect("move/move race timed out");
        let (a, b) = (a.unwrap(), b.unwrap());
        let snap = store.locations_snapshot().await.unwrap();
        let suffix = audit_suffix(&store, seq_before).await;
        assert_eq!(snap.revision, rev + 1);
        assert_eq!(suffix.len(), 1);
        match (a, b) {
            (Ok(m), Err(LocationStoreError::StaleRevision)) => {
                assert!(m.changed && m.id == 1 && m.revision == rev + 1);
                assert_eq!(
                    snap.catalog.placements.get(&DeviceId(1)),
                    Some(&Placement::Room(SiteId(s1.id), RoomId(r1.id)))
                );
                assert_audit_event(
                    &suffix[0],
                    "user:1",
                    "place",
                    rev + 1,
                    "device",
                    1,
                    Some(snap_empty()),
                    Some(snap_room(s1.id, "Home", r1.id, "Study")),
                    None,
                );
            }
            (Err(LocationStoreError::StaleRevision), Ok(m)) => {
                assert!(m.changed && m.id == 1 && m.revision == rev + 1);
                assert_eq!(
                    snap.catalog.placements.get(&DeviceId(1)),
                    Some(&Placement::Site(SiteId(s2.id)))
                );
                assert_audit_event(
                    &suffix[0],
                    "user:1",
                    "place",
                    rev + 1,
                    "device",
                    1,
                    Some(snap_empty()),
                    Some(snap_site(s2.id, "Office")),
                    None,
                );
            }
            other => panic!("move/move race unexpected outcome: {other:?}"),
        }
    }

    // 2. Race placement vs target room deletion with observed two-backend lock contention.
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
        let seq_before = latest_audit_seq(&store).await;
        let tx = gatekeeper.transaction().await.unwrap();
        tx.query_one(
            "SELECT revision FROM app.location_revision WHERE singleton = 1 FOR UPDATE",
            &[],
        )
        .await
        .unwrap();

        let (st1, st2) = (store.clone(), store.clone());
        let (o1, o2) = (owner.clone(), owner.clone());
        let t1 = tokio::spawn(async move {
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
            st2.apply_location_change(
                &o2,
                rev,
                &LocationChange::DeleteRoom {
                    room_id: RoomId(r_del.id),
                },
            )
            .await
        });

        let blocked = wait_for_blocked_app_backends(&owner_client, &db.db_name, &[gk_pid], 2).await;
        assert_eq!(blocked.len(), 2);
        tx.rollback().await.unwrap();

        let (a, b) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(t1, t2) })
            .await
            .expect("place/delete race timed out");
        let (a, b) = (a.unwrap(), b.unwrap());
        let snap = store.locations_snapshot().await.unwrap();
        let suffix = audit_suffix(&store, seq_before).await;
        assert_eq!(snap.revision, rev + 1);
        assert_eq!(suffix.len(), 1);
        match (a, b) {
            (Ok(m), Err(LocationStoreError::StaleRevision)) => {
                assert!(m.changed && m.id == 2 && m.revision == rev + 1);
                assert!(snap.catalog.rooms.contains_key(&RoomId(r_del.id)));
                assert_eq!(
                    snap.catalog.placements.get(&DeviceId(2)),
                    Some(&Placement::Room(SiteId(s2.id), RoomId(r_del.id)))
                );
                assert_audit_event(
                    &suffix[0],
                    "user:1",
                    "place",
                    rev + 1,
                    "device",
                    2,
                    Some(snap_empty()),
                    Some(snap_room(s2.id, "Office", r_del.id, "Lab")),
                    None,
                );
                // Reset device 2 to Unassigned for subsequent retirement race.
                store
                    .apply_location_change(
                        &owner,
                        snap.revision,
                        &LocationChange::Place {
                            device_id: DeviceId(2),
                            site_id: None,
                            room_id: None,
                        },
                    )
                    .await
                    .unwrap();
            }
            (Err(LocationStoreError::StaleRevision), Ok(m)) => {
                assert!(m.changed && m.id == r_del.id && m.revision == rev + 1);
                assert!(!snap.catalog.rooms.contains_key(&RoomId(r_del.id)));
                assert_eq!(
                    snap.catalog.placements.get(&DeviceId(2)),
                    Some(&Placement::Unassigned)
                );
                assert_audit_event(
                    &suffix[0],
                    "user:1",
                    "delete_room",
                    rev + 1,
                    "room",
                    r_del.id,
                    Some(snap_room(s2.id, "Office", r_del.id, "Lab")),
                    None,
                    None,
                );
            }
            other => panic!("place/delete race unexpected outcome: {other:?}"),
        }
    }

    // 3. Forced real move against `save_device`:
    //    Reset device 1 to Unassigned first so placing it into (Home, Study) is ALWAYS a real
    //    change (`changed == true`). Hold row lock on device 1, observe BOTH contending PG
    //    backends blocked on device 1, release, verify BOTH updates persisted + exact audit!
    {
        let rev0 = store.locations_snapshot().await.unwrap().revision;
        let cleared = store
            .apply_location_change(
                &owner,
                rev0,
                &LocationChange::Place {
                    device_id: DeviceId(1),
                    site_id: None,
                    room_id: None,
                },
            )
            .await
            .unwrap();
        let rev = cleared.revision;
        let seq_before = latest_audit_seq(&store).await;

        let tx = gatekeeper.transaction().await.unwrap();
        tx.query_one("SELECT id FROM app.devices WHERE id = 1 FOR UPDATE", &[])
            .await
            .unwrap();

        let (st1, st2) = (store.clone(), store.clone());
        let o1 = owner.clone();
        let t1 = tokio::spawn(async move {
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
            let dev = sample_device(1, "p1", "Dev 1 Redeclared", Lifecycle::Ready);
            st2.save_device(&dev).await
        });

        let blocked = wait_for_blocked_app_backends(&owner_client, &db.db_name, &[gk_pid], 2).await;
        assert_eq!(blocked.len(), 2);
        tx.rollback().await.unwrap();

        let (a, b) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(t1, t2) })
            .await
            .expect("move/save_device race timed out");
        let moved = a.unwrap().unwrap();
        b.unwrap().unwrap();
        assert!(moved.changed && moved.id == 1 && moved.revision == rev + 1);

        let snap = store.locations_snapshot().await.unwrap();
        assert_eq!(snap.revision, rev + 1);
        assert_eq!(
            snap.catalog.placements.get(&DeviceId(1)),
            Some(&Placement::Room(SiteId(s1.id), RoomId(r1.id)))
        );
        let persisted_name: String = owner_client
            .query_one("SELECT name FROM app.devices WHERE id = 1", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(persisted_name, "Dev 1 Redeclared");

        let suffix = audit_suffix(&store, seq_before).await;
        assert_eq!(suffix.len(), 1);
        assert_audit_event(
            &suffix[0],
            "user:1",
            "place",
            rev + 1,
            "device",
            1,
            Some(snap_empty()),
            Some(snap_room(s1.id, "Home", r1.id, "Study")),
            None,
        );
    }

    // 4a. Retirement race — unassigned start, place-first:
    //     Hold device 2 row lock -> spawn place (acquires location_revision, blocks on device 2)
    //     -> spawn retire (acquires plugin lock, blocks on location_revision held by place) ->
    //     observe BOTH backends blocked -> release -> +2 revision (place then retired detach).
    {
        let rev = store.locations_snapshot().await.unwrap().revision;
        assert_eq!(
            store
                .locations_snapshot()
                .await
                .unwrap()
                .catalog
                .placements
                .get(&DeviceId(2)),
            Some(&Placement::Unassigned)
        );
        let seq_before = latest_audit_seq(&store).await;

        let tx = gatekeeper.transaction().await.unwrap();
        tx.query_one("SELECT id FROM app.devices WHERE id = 2 FOR UPDATE", &[])
            .await
            .unwrap();

        let (st1, st2) = (store.clone(), store.clone());
        let (o1, o2) = (owner.clone(), owner.clone());
        let t_place = tokio::spawn(async move {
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
        let first = wait_for_blocked_app_backends(&owner_client, &db.db_name, &[gk_pid], 1).await;
        assert_eq!(first.len(), 1);

        let t_retire = tokio::spawn(async move {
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
        let both = wait_for_blocked_app_backends(&owner_client, &db.db_name, &[gk_pid], 2).await;
        assert_eq!(both.len(), 2);
        tx.rollback().await.unwrap();

        let (place_res, retire_res) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(t_place, t_retire)
        })
        .await
        .expect("retire race 4a timed out");
        let placed = place_res.unwrap().unwrap();
        retire_res.unwrap().unwrap();
        assert!(placed.changed && placed.id == 2 && placed.revision == rev + 1);

        let snap = store.locations_snapshot().await.unwrap();
        assert_eq!(snap.revision, rev + 2);
        assert!(!snap.catalog.placements.contains_key(&DeviceId(2)));
        let suffix = audit_suffix(&store, seq_before).await;
        assert_eq!(suffix.len(), 2);
        assert_audit_event(
            &suffix[0],
            "user:1",
            "place",
            rev + 1,
            "device",
            2,
            Some(snap_empty()),
            Some(snap_site(s1.id, "Home")),
            None,
        );
        assert_audit_event(
            &suffix[1],
            "user:1",
            "place",
            rev + 2,
            "device",
            2,
            Some(snap_site(s1.id, "Home")),
            Some(snap_empty()),
            Some("retired"),
        );
    }

    // 4b. Retirement race — unassigned start, retire-first:
    //     Hold device 3 row lock -> spawn retire (acquires plugin + location_revision, blocks on
    //     device 3) -> spawn place (blocks on location_revision) -> observe BOTH blocked ->
    //     release -> +0 revision, 0 audit events, place fails NotFound.
    {
        let rev = store.locations_snapshot().await.unwrap().revision;
        assert_eq!(
            store
                .locations_snapshot()
                .await
                .unwrap()
                .catalog
                .placements
                .get(&DeviceId(3)),
            Some(&Placement::Unassigned)
        );
        let seq_before = latest_audit_seq(&store).await;

        let tx = gatekeeper.transaction().await.unwrap();
        tx.query_one("SELECT id FROM app.devices WHERE id = 3 FOR UPDATE", &[])
            .await
            .unwrap();

        let (st1, st2) = (store.clone(), store.clone());
        let (o1, o2) = (owner.clone(), owner.clone());
        let t_retire = tokio::spawn(async move {
            let pairing = Pairing {
                enrollment: "2".repeat(32),
                instance: "p3".into(),
                name: "Dev 3".into(),
                credential: Some("3".repeat(64)),
                delivery: None,
                release: None,
            };
            st1.retire(&pairing, &"4".repeat(64), &o1).await
        });
        let first = wait_for_blocked_app_backends(&owner_client, &db.db_name, &[gk_pid], 1).await;
        assert_eq!(first.len(), 1);

        let t_place = tokio::spawn(async move {
            st2.apply_location_change(
                &o2,
                rev,
                &LocationChange::Place {
                    device_id: DeviceId(3),
                    site_id: Some(SiteId(s1.id)),
                    room_id: None,
                },
            )
            .await
        });
        let both = wait_for_blocked_app_backends(&owner_client, &db.db_name, &[gk_pid], 2).await;
        assert_eq!(both.len(), 2);
        tx.rollback().await.unwrap();

        let (retire_res, place_res) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(t_retire, t_place)
        })
        .await
        .expect("retire race 4b timed out");
        retire_res.unwrap().unwrap();
        assert!(
            matches!(place_res.unwrap(), Err(LocationStoreError::NotFound(_))),
            "retire-first on unassigned device must make place fail NotFound"
        );
        let snap = store.locations_snapshot().await.unwrap();
        assert_eq!(snap.revision, rev);
        assert!(!snap.catalog.placements.contains_key(&DeviceId(3)));
        assert!(audit_suffix(&store, seq_before).await.is_empty());
    }

    // 4c. Retirement race — initially placed, retire-first:
    //     Place device 4 in (Home, Study) -> hold device 4 row lock -> spawn retire (acquires
    //     plugin + location_revision, blocks on device 4) -> spawn place (blocks on
    //     location_revision) -> observe BOTH blocked -> release -> +1 detach + StaleRevision loser.
    {
        let rev0 = store.locations_snapshot().await.unwrap().revision;
        let placed = store
            .apply_location_change(
                &owner,
                rev0,
                &LocationChange::Place {
                    device_id: DeviceId(4),
                    site_id: Some(SiteId(s1.id)),
                    room_id: Some(RoomId(r1.id)),
                },
            )
            .await
            .unwrap();
        let rev = placed.revision;
        let seq_before = latest_audit_seq(&store).await;

        let tx = gatekeeper.transaction().await.unwrap();
        tx.query_one("SELECT id FROM app.devices WHERE id = 4 FOR UPDATE", &[])
            .await
            .unwrap();

        let (st1, st2) = (store.clone(), store.clone());
        let (o1, o2) = (owner.clone(), owner.clone());
        let t_retire = tokio::spawn(async move {
            let pairing = Pairing {
                enrollment: "5".repeat(32),
                instance: "p4".into(),
                name: "Dev 4".into(),
                credential: Some("6".repeat(64)),
                delivery: None,
                release: None,
            };
            st1.retire(&pairing, &"7".repeat(64), &o1).await
        });
        let first = wait_for_blocked_app_backends(&owner_client, &db.db_name, &[gk_pid], 1).await;
        assert_eq!(first.len(), 1);

        let t_place = tokio::spawn(async move {
            st2.apply_location_change(
                &o2,
                rev,
                &LocationChange::Place {
                    device_id: DeviceId(4),
                    site_id: Some(SiteId(s2.id)),
                    room_id: None,
                },
            )
            .await
        });
        let both = wait_for_blocked_app_backends(&owner_client, &db.db_name, &[gk_pid], 2).await;
        assert_eq!(both.len(), 2);
        tx.rollback().await.unwrap();

        let (retire_res, place_res) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(t_retire, t_place)
        })
        .await
        .expect("retire race 4c timed out");
        retire_res.unwrap().unwrap();
        assert!(
            matches!(place_res.unwrap(), Err(LocationStoreError::StaleRevision)),
            "retire-first on initially placed device must make place fail StaleRevision"
        );
        let snap = store.locations_snapshot().await.unwrap();
        assert_eq!(snap.revision, rev + 1);
        assert!(!snap.catalog.placements.contains_key(&DeviceId(4)));
        let suffix = audit_suffix(&store, seq_before).await;
        assert_eq!(suffix.len(), 1);
        assert_audit_event(
            &suffix[0],
            "user:1",
            "place",
            rev + 1,
            "device",
            4,
            Some(snap_room(s1.id, "Home", r1.id, "Study")),
            Some(snap_empty()),
            Some("retired"),
        );
    }

    // 4d. Multi-device retirement (one plugin with 3 devices: room, site-only, unassigned):
    //     Assert revision +2, exactly 2 `retired` events in ascending device ID order,
    //     0 events for the unassigned device, and all 3 rows removed with NULL placement.
    {
        store
            .save_device(&sample_device(
                21,
                "p_multi",
                "Multi Room",
                Lifecycle::Ready,
            ))
            .await
            .unwrap();
        store
            .save_device(&sample_device(
                22,
                "p_multi",
                "Multi Site",
                Lifecycle::Ready,
            ))
            .await
            .unwrap();
        store
            .save_device(&sample_device(
                23,
                "p_multi",
                "Multi Free",
                Lifecycle::Ready,
            ))
            .await
            .unwrap();
        let mut rev = store.locations_snapshot().await.unwrap().revision;
        rev = store
            .apply_location_change(
                &owner,
                rev,
                &LocationChange::Place {
                    device_id: DeviceId(21),
                    site_id: Some(SiteId(s1.id)),
                    room_id: Some(RoomId(r1.id)),
                },
            )
            .await
            .unwrap()
            .revision;
        rev = store
            .apply_location_change(
                &owner,
                rev,
                &LocationChange::Place {
                    device_id: DeviceId(22),
                    site_id: Some(SiteId(s2.id)),
                    room_id: None,
                },
            )
            .await
            .unwrap()
            .revision;

        let seq_before = latest_audit_seq(&store).await;
        let pairing = Pairing {
            enrollment: "9".repeat(32),
            instance: "p_multi".into(),
            name: "Multi Plugin".into(),
            credential: Some("8".repeat(64)),
            delivery: None,
            release: None,
        };
        store
            .retire(&pairing, &"0".repeat(64), &Principal::User(88))
            .await
            .unwrap();

        let snap = store.locations_snapshot().await.unwrap();
        assert_eq!(snap.revision, rev + 2);
        for id in [21, 22, 23] {
            assert!(!snap.catalog.placements.contains_key(&DeviceId(id)));
            let row = owner_client
                .query_one(
                    "SELECT lifecycle, site_id, room_id FROM app.devices WHERE id = $1",
                    &[&id],
                )
                .await
                .unwrap();
            assert_eq!(row.get::<_, &str>(0), "removed");
            assert_eq!(row.get::<_, Option<i64>>(1), None);
            assert_eq!(row.get::<_, Option<i64>>(2), None);
        }
        let suffix = audit_suffix(&store, seq_before).await;
        assert_eq!(suffix.len(), 2);
        assert_audit_event(
            &suffix[0],
            "user:88",
            "place",
            rev + 1,
            "device",
            21,
            Some(snap_room(s1.id, "Home", r1.id, "Study")),
            Some(snap_empty()),
            Some("retired"),
        );
        assert_audit_event(
            &suffix[1],
            "user:88",
            "place",
            rev + 2,
            "device",
            22,
            Some(snap_site(s2.id, "Office")),
            Some(snap_empty()),
            Some("retired"),
        );
    }

    // 5. Competing creates for the final site slot (32nd) with observed lock contention,
    //    exact winner state + 1-row audit suffix, then retry loser -> Limit with zero changes!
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

        let seq_before = latest_audit_seq(&store).await;
        let tx = gatekeeper.transaction().await.unwrap();
        tx.query_one(
            "SELECT revision FROM app.location_revision WHERE singleton = 1 FOR UPDATE",
            &[],
        )
        .await
        .unwrap();

        let (st1, st2) = (store.clone(), store.clone());
        let (o1, o2) = (owner.clone(), owner.clone());
        let t1 = tokio::spawn(async move {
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
            st2.apply_location_change(
                &o2,
                rev,
                &LocationChange::CreateSite {
                    name: "Final Winner B".into(),
                },
            )
            .await
        });

        let blocked = wait_for_blocked_app_backends(&owner_client, &db.db_name, &[gk_pid], 2).await;
        assert_eq!(blocked.len(), 2);
        tx.rollback().await.unwrap();

        let (a, b) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(t1, t2) })
            .await
            .expect("final-slot race timed out");
        let (a, b) = (a.unwrap(), b.unwrap());
        let (winner_id, winner_name, winner_rev, loser_name) = match (a, b) {
            (Ok(m), Err(LocationStoreError::StaleRevision)) => {
                assert!(m.changed && m.revision == rev + 1);
                (m.id, "Final Winner A", m.revision, "Final Winner B")
            }
            (Err(LocationStoreError::StaleRevision), Ok(m)) => {
                assert!(m.changed && m.revision == rev + 1);
                (m.id, "Final Winner B", m.revision, "Final Winner A")
            }
            other => panic!("unexpected final-slot race result: {other:?}"),
        };
        let snap_after_win = store.locations_snapshot().await.unwrap();
        assert_eq!(snap_after_win.revision, rev + 1);
        assert_eq!(snap_after_win.catalog.sites.len(), MAX_SITES);
        assert_eq!(
            snap_after_win.catalog.sites[&SiteId(winner_id)]
                .name
                .as_str(),
            winner_name
        );
        assert!(
            snap_after_win
                .catalog
                .sites
                .values()
                .all(|s| s.name.as_str() != loser_name)
        );
        let suffix = audit_suffix(&store, seq_before).await;
        assert_eq!(suffix.len(), 1);
        assert_audit_event(
            &suffix[0],
            "user:1",
            "create_site",
            rev + 1,
            "site",
            winner_id,
            None,
            Some(snap_site(winner_id, winner_name)),
            None,
        );

        // Retry loser at new revision -> MUST fail with Limit (409) with ZERO state/audit change.
        let seq_before_retry = latest_audit_seq(&store).await;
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
        assert_eq!(store.locations_snapshot().await.unwrap(), snap_after_win);
        assert!(audit_suffix(&store, seq_before_retry).await.is_empty());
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

// ============================================================================
// Penatia #21: Placement history, migration 0008, place_many, C1/C2/C3/C5
// ============================================================================

/// Fixed fixture clock T = 2026-12-28T01:12:00Z (Mon 28 Dec 2026, 09:12 SGT).
const FIXTURE_T: UnixMillis = 1_798_420_320_000;
const FIXTURE_KNOWN_SINCE: UnixMillis = 1_798_254_000_000; // 2026-12-26T03:00:00Z (11:00 SGT)
const HOUR_MS: i64 = 3_600_000;
const MIN_MS: i64 = 60_000;

const BASE_SQL: &str = include_str!("fixtures/places/base.sql");
const OVERLAY_OFFLINE_NAS_SQL: &str = include_str!("fixtures/places/overlay_offline_nas.sql");
const OVERLAY_READER_HIDDEN_SQL: &str = include_str!("fixtures/places/overlay_reader_hidden.sql");
const OVERLAY_SAME_NAME_SQL: &str = include_str!("fixtures/places/overlay_same_name.sql");
const PRE0008_NO_AUDIT_SQL: &str = include_str!("fixtures/places/pre0008_no_audit.sql");
const PRE0008_MISMATCH_OPEN_STUDIO_SQL: &str =
    include_str!("fixtures/places/pre0008_mismatch_open_vs_studio.sql");
const PRE0008_MISMATCH_OPEN_UNASSIGNED_SQL: &str =
    include_str!("fixtures/places/pre0008_mismatch_open_vs_unassigned.sql");
const PRE0008_MISMATCH_CLOSED_UNEXPLAINED_SQL: &str =
    include_str!("fixtures/places/pre0008_mismatch_closed_then_unexplained.sql");
const PRE0008_MISMATCH_DECREASING_SQL: &str =
    include_str!("fixtures/places/pre0008_mismatch_decreasing_times.sql");
const PRE0008_MISMATCH_REMOVED_WITH_RETIRED_SQL: &str =
    include_str!("fixtures/places/pre0008_mismatch_removed_with_retired_audit.sql");

fn admin_all() -> PlacementCaller {
    PlacementCaller::Admin {
        visible_active_devices: None,
    }
}

fn migration_sql(name: &str) -> &'static str {
    MIGRATIONS
        .iter()
        .find(|(n, _)| *n == name)
        .unwrap_or_else(|| panic!("migration `{name}` not found in MIGRATIONS"))
        .1
}

fn migrations_through(last_name: &str) -> &'static [(&'static str, &'static str)] {
    let idx = MIGRATIONS
        .iter()
        .position(|(n, _)| *n == last_name)
        .unwrap_or_else(|| panic!("migration `{last_name}` not found in MIGRATIONS"));
    &MIGRATIONS[..=idx]
}

fn migrations_after(last_name: &str) -> Vec<&'static str> {
    let idx = MIGRATIONS
        .iter()
        .position(|(n, _)| *n == last_name)
        .unwrap_or_else(|| panic!("migration `{last_name}` not found in MIGRATIONS"));
    let suffix: Vec<&'static str> = MIGRATIONS[idx + 1..].iter().map(|(n, _)| *n).collect();
    assert!(
        suffix.contains(&"0008_placement_history.sql"),
        "expected 0008_placement_history.sql in migrations after {last_name}, got {suffix:?}"
    );
    suffix
}

async fn apply_migrations_through_0006(
    db: &TestDb,
    with_migration_table: bool,
    m0005_ts: Option<&str>,
) {
    let owner = db.connect_owner().await;
    let _guard = CONNECT_LOCK.lock().await;
    if with_migration_table {
        owner
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS public.penatia_migrations (
                     name text PRIMARY KEY,
                     applied_at timestamptz NOT NULL DEFAULT now())",
            )
            .await
            .unwrap();
    }
    for (name, sql) in migrations_through("0006_agent_updates.sql") {
        owner.batch_execute(sql).await.unwrap();
        if with_migration_table {
            if *name == "0005_locations.sql"
                && let Some(ts) = m0005_ts
            {
                owner
                    .execute(
                        "INSERT INTO public.penatia_migrations (name, applied_at)
                         VALUES ($1, ($2::text)::timestamptz)",
                        &[name, &ts],
                    )
                    .await
                    .unwrap();
            } else {
                owner
                    .execute(
                        "INSERT INTO public.penatia_migrations (name) VALUES ($1)",
                        &[name],
                    )
                    .await
                    .unwrap();
            }
        }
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

#[tokio::test]
async fn placement_backfill_and_same_timestamp_drops_zero_length() {
    let Some(db) = TestDb::create("m0008_backfill").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    apply_migrations_through_0006(&db, true, Some("2026-12-26T03:00:00Z")).await;
    let owner = db.connect_owner().await;

    // Seed pre-0008 devices and audit history including:
    // - device 1: move Study -> Studio -> move back Study -> unassign -> move Studio (open)
    // - device 2: two audit rows with the EXACT same timestamp (zero-length Study dropped, Studio kept, both audit rows kept)
    // - device 3: placed in Study then retired (reason = 'retired')
    owner
        .batch_execute(
            "BEGIN;
             SET LOCAL ROLE penatia_app;
             INSERT INTO app.plugins (id, version, sha256, manifest)
             VALUES ('p1', '0.1.0', repeat('a', 64), '{}');
             INSERT INTO app.sites (id, name) OVERRIDING SYSTEM VALUE VALUES (1, 'Home');
             INSERT INTO app.rooms (id, site_id, name) OVERRIDING SYSTEM VALUE
             VALUES (1, 1, 'Study'), (2, 1, 'Studio');
             INSERT INTO app.devices (id, plugin_id, key, name, lifecycle, created_at, site_id, room_id)
             OVERRIDING SYSTEM VALUE VALUES
                 (1, 'p1', 'd1', 'Dev 1', 'ready', timestamptz '2026-12-20T00:00:00Z', 1, 2),
                 (2, 'p1', 'd2', 'Dev 2', 'ready', timestamptz '2026-12-20T00:00:00Z', 1, 2),
                 (3, 'p1', 'd3', 'Dev 3', 'removed', timestamptz '2026-12-20T00:00:00Z', NULL, NULL);
             INSERT INTO app.location_audit
                 (at, principal, outcome, op, revision, target_kind, target_id, before_snapshot, after_snapshot, reason)
             VALUES
                 (timestamptz '2026-12-26T04:00:00Z', 'user:1', 'changed', 'place', 1, 'device', 1,
                  '{\"site\":null,\"room\":null}'::jsonb,
                  '{\"site\":{\"id\":1,\"name\":\"Home\"},\"room\":{\"id\":1,\"name\":\"Study\"}}'::jsonb, NULL),
                 (timestamptz '2026-12-26T05:00:00Z', 'user:1', 'changed', 'place', 2, 'device', 1,
                  '{\"site\":{\"id\":1,\"name\":\"Home\"},\"room\":{\"id\":1,\"name\":\"Study\"}}'::jsonb,
                  '{\"site\":{\"id\":1,\"name\":\"Home\"},\"room\":{\"id\":2,\"name\":\"Studio\"}}'::jsonb, NULL),
                 (timestamptz '2026-12-26T06:00:00Z', 'user:1', 'changed', 'place', 3, 'device', 1,
                  '{\"site\":{\"id\":1,\"name\":\"Home\"},\"room\":{\"id\":2,\"name\":\"Studio\"}}'::jsonb,
                  '{\"site\":{\"id\":1,\"name\":\"Home\"},\"room\":{\"id\":1,\"name\":\"Study\"}}'::jsonb, NULL),
                 (timestamptz '2026-12-26T07:00:00Z', 'user:1', 'changed', 'place', 4, 'device', 1,
                  '{\"site\":{\"id\":1,\"name\":\"Home\"},\"room\":{\"id\":1,\"name\":\"Study\"}}'::jsonb,
                  '{\"site\":null,\"room\":null}'::jsonb, NULL),
                 (timestamptz '2026-12-26T08:00:00Z', 'user:1', 'changed', 'place', 5, 'device', 1,
                  '{\"site\":null,\"room\":null}'::jsonb,
                  '{\"site\":{\"id\":1,\"name\":\"Home\"},\"room\":{\"id\":2,\"name\":\"Studio\"}}'::jsonb, NULL),
                 -- Device 2: same timestamp for Study then Studio
                 (timestamptz '2026-12-26T04:30:00Z', 'user:1', 'changed', 'place', 6, 'device', 2,
                  '{\"site\":null,\"room\":null}'::jsonb,
                  '{\"site\":{\"id\":1,\"name\":\"Home\"},\"room\":{\"id\":1,\"name\":\"Study\"}}'::jsonb, NULL),
                 (timestamptz '2026-12-26T04:30:00Z', 'user:1', 'changed', 'place', 7, 'device', 2,
                  '{\"site\":{\"id\":1,\"name\":\"Home\"},\"room\":{\"id\":1,\"name\":\"Study\"}}'::jsonb,
                  '{\"site\":{\"id\":1,\"name\":\"Home\"},\"room\":{\"id\":2,\"name\":\"Studio\"}}'::jsonb, NULL),
                 -- Device 3: placed then retired
                 (timestamptz '2026-12-26T04:00:00Z', 'user:1', 'changed', 'place', 8, 'device', 3,
                  '{\"site\":null,\"room\":null}'::jsonb,
                  '{\"site\":{\"id\":1,\"name\":\"Home\"},\"room\":{\"id\":1,\"name\":\"Study\"}}'::jsonb, NULL),
                 (timestamptz '2026-12-26T06:00:00Z', 'user:1', 'changed', 'place', 9, 'device', 3,
                  '{\"site\":{\"id\":1,\"name\":\"Home\"},\"room\":{\"id\":1,\"name\":\"Study\"}}'::jsonb,
                  '{\"site\":null,\"room\":null}'::jsonb, 'retired');
             UPDATE app.location_revision SET revision = 9 WHERE singleton = 1;
             RESET ROLE;
             COMMIT;",
        )
        .await
        .unwrap();

    // Apply 0008 via Store::connect (migrate())
    let (store, applied) = db.connect_store().await;
    assert_eq!(applied, migrations_after("0006_agent_updates.sql"));
    assert!(
        store
            .check_placement_consistency()
            .await
            .unwrap()
            .is_empty()
    );

    let app = db.connect_app().await;
    let t_0400: UnixMillis = 1_798_257_600_000; // 2026-12-26T04:00:00Z
    let t_0430: UnixMillis = 1_798_259_400_000; // 2026-12-26T04:30:00Z
    let t_0500: UnixMillis = 1_798_261_200_000; // 2026-12-26T05:00:00Z
    let t_0600: UnixMillis = 1_798_264_800_000; // 2026-12-26T06:00:00Z
    let t_0700: UnixMillis = 1_798_268_400_000; // 2026-12-26T07:00:00Z
    let t_0800: UnixMillis = 1_798_272_000_000; // 2026-12-26T08:00:00Z

    // Device 1: 4 intervals with exact from_at/to_at bounds (Study, Studio, Study, Studio open)
    type PlacementTuple = (
        i64,
        Option<i64>,
        i64,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        String,
    );
    let d1: Vec<PlacementTuple> = app
        .query(
            "SELECT site_id, room_id,
                    (extract(epoch FROM from_at) * 1000)::bigint,
                    (extract(epoch FROM to_at) * 1000)::bigint,
                    from_revision, to_revision, provenance
             FROM app.device_placements WHERE device_id = 1 ORDER BY from_at",
            &[],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|r| {
            (
                r.get(0),
                r.get(1),
                r.get(2),
                r.get(3),
                r.get(4),
                r.get(5),
                r.get(6),
            )
        })
        .collect();
    assert_eq!(
        d1,
        vec![
            (
                1,
                Some(1),
                t_0400,
                Some(t_0500),
                Some(1),
                Some(2),
                "audit".into()
            ),
            (
                1,
                Some(2),
                t_0500,
                Some(t_0600),
                Some(2),
                Some(3),
                "audit".into()
            ),
            (
                1,
                Some(1),
                t_0600,
                Some(t_0700),
                Some(3),
                Some(4),
                "audit".into()
            ),
            (1, Some(2), t_0800, None, Some(5), None, "audit".into()),
        ]
    );

    // Device 2: zero-length Study dropped, only Studio open at exact 04:30:00Z kept; BOTH audit rows remain.
    let d2: Vec<PlacementTuple> = app
        .query(
            "SELECT site_id, room_id,
                    (extract(epoch FROM from_at) * 1000)::bigint,
                    (extract(epoch FROM to_at) * 1000)::bigint,
                    from_revision, to_revision, provenance
             FROM app.device_placements WHERE device_id = 2 ORDER BY from_at",
            &[],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|r| {
            (
                r.get(0),
                r.get(1),
                r.get(2),
                r.get(3),
                r.get(4),
                r.get(5),
                r.get(6),
            )
        })
        .collect();
    assert_eq!(
        d2,
        vec![(1, Some(2), t_0430, None, Some(7), None, "audit".into())]
    );
    let d2_audit_count: i64 = app
        .query_one(
            "SELECT count(*) FROM app.location_audit WHERE target_id = 2",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(d2_audit_count, 2);

    // Device 3: 1 exact closed Study interval [04:00Z, 06:00Z), removal row with exact removed_at = 06:00Z.
    let d3: Vec<PlacementTuple> = app
        .query(
            "SELECT site_id, room_id,
                    (extract(epoch FROM from_at) * 1000)::bigint,
                    (extract(epoch FROM to_at) * 1000)::bigint,
                    from_revision, to_revision, provenance
             FROM app.device_placements WHERE device_id = 3 ORDER BY from_at",
            &[],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|r| {
            (
                r.get(0),
                r.get(1),
                r.get(2),
                r.get(3),
                r.get(4),
                r.get(5),
                r.get(6),
            )
        })
        .collect();
    assert_eq!(
        d3,
        vec![(
            1,
            Some(1),
            t_0400,
            Some(t_0600),
            Some(8),
            Some(9),
            "audit".into()
        )]
    );
    let d3_rem: (Option<i64>, String) = {
        let r = app
            .query_one(
                "SELECT (extract(epoch FROM removed_at) * 1000)::bigint, provenance
                 FROM app.device_removals WHERE device_id = 3",
                &[],
            )
            .await
            .unwrap();
        (r.get(0), r.get(1))
    };
    assert_eq!(d3_rem, (Some(t_0600), "audit".into()));

    drop(app);
    drop(owner);
    drop(store);
    db.drop_db().await;
}

#[tokio::test]
async fn upgrade_from_0006_migration_record_vs_direct_psql_and_idempotency() {
    // Path 1: migrate() from 0006 -> migration_record
    let Some(db1) = TestDb::create("m0008_migrec").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    apply_migrations_through_0006(&db1, true, Some("2026-12-26T03:00:00Z")).await;
    let (store1, applied1) = db1.connect_store().await;
    assert_eq!(applied1, migrations_after("0006_agent_updates.sql"));
    let app1 = db1.connect_app().await;
    let row1 = app1
        .query_one(
            "SELECT (extract(epoch FROM known_since) * 1000)::bigint,
                    (extract(epoch FROM cutover_at) * 1000)::bigint,
                    known_since_source
             FROM app.placement_history_start WHERE id = true",
            &[],
        )
        .await
        .unwrap();
    let ks1: i64 = row1.get(0);
    let cut1: i64 = row1.get(1);
    let src1: String = row1.get(2);
    assert_eq!(ks1, FIXTURE_KNOWN_SINCE);
    assert_eq!(src1, "migration_record");
    assert!(cut1 >= ks1);

    // Re-run via migrate() and direct SQL -> changes nothing, including trigger OID & tgenabled.
    let (_, applied_again) = db1.connect_store().await;
    assert!(applied_again.is_empty());
    let owner1 = db1.connect_owner().await;
    let trig_before_1: (i64, String) = {
        let r = owner1
            .query_one(
                "SELECT oid::bigint, tgenabled::text
                 FROM pg_trigger
                 WHERE tgname = 'trg_devices_record_late_removal'
                   AND tgrelid = 'app.devices'::regclass",
                &[],
            )
            .await
            .unwrap();
        (r.get(0), r.get(1))
    };
    assert_eq!(trig_before_1.1, "O");
    owner1
        .batch_execute(migration_sql("0008_placement_history.sql"))
        .await
        .unwrap();
    let trig_after_1: (i64, String) = {
        let r = owner1
            .query_one(
                "SELECT oid::bigint, tgenabled::text
                 FROM pg_trigger
                 WHERE tgname = 'trg_devices_record_late_removal'
                   AND tgrelid = 'app.devices'::regclass",
                &[],
            )
            .await
            .unwrap();
        (r.get(0), r.get(1))
    };
    assert_eq!(
        trig_after_1, trig_before_1,
        "reapplying 0008 must not recreate trg_devices_record_late_removal"
    );
    let row1_after = app1
        .query_one(
            "SELECT (extract(epoch FROM known_since) * 1000)::bigint,
                    (extract(epoch FROM cutover_at) * 1000)::bigint,
                    known_since_source
             FROM app.placement_history_start WHERE id = true",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row1_after.get::<_, i64>(0), ks1);
    assert_eq!(row1_after.get::<_, i64>(1), cut1);
    assert_eq!(row1_after.get::<_, String>(2), src1);
    drop(app1);
    drop(owner1);
    drop(store1);
    db1.drop_db().await;

    // Path 2: direct psql apply without public.penatia_migrations -> cutover fallback
    let Some(db2) = TestDb::create("m0008_psql").await else {
        return;
    };
    apply_migrations_through_0006(&db2, false, None).await;
    let owner2 = db2.connect_owner().await;
    owner2
        .batch_execute(migration_sql("0008_placement_history.sql"))
        .await
        .unwrap();
    let app2 = db2.connect_app().await;
    let row2 = app2
        .query_one(
            "SELECT (extract(epoch FROM known_since) * 1000)::bigint,
                    (extract(epoch FROM cutover_at) * 1000)::bigint,
                    known_since_source
             FROM app.placement_history_start WHERE id = true",
            &[],
        )
        .await
        .unwrap();
    let ks2: i64 = row2.get(0);
    let cut2: i64 = row2.get(1);
    let src2: String = row2.get(2);
    assert_eq!(ks2, cut2);
    assert_eq!(src2, "cutover");

    // Second direct apply changes nothing, including trigger OID & tgenabled.
    let trig_before_2: (i64, String) = {
        let r = owner2
            .query_one(
                "SELECT oid::bigint, tgenabled::text
                 FROM pg_trigger
                 WHERE tgname = 'trg_devices_record_late_removal'
                   AND tgrelid = 'app.devices'::regclass",
                &[],
            )
            .await
            .unwrap();
        (r.get(0), r.get(1))
    };
    assert_eq!(trig_before_2.1, "O");
    tokio::time::sleep(Duration::from_millis(20)).await;
    owner2
        .batch_execute(migration_sql("0008_placement_history.sql"))
        .await
        .unwrap();
    let trig_after_2: (i64, String) = {
        let r = owner2
            .query_one(
                "SELECT oid::bigint, tgenabled::text
                 FROM pg_trigger
                 WHERE tgname = 'trg_devices_record_late_removal'
                   AND tgrelid = 'app.devices'::regclass",
                &[],
            )
            .await
            .unwrap();
        (r.get(0), r.get(1))
    };
    assert_eq!(
        trig_after_2, trig_before_2,
        "direct reapply of 0008 must leave trg_devices_record_late_removal untouched"
    );
    let row2_after = app2
        .query_one(
            "SELECT (extract(epoch FROM known_since) * 1000)::bigint,
                    (extract(epoch FROM cutover_at) * 1000)::bigint,
                    known_since_source
             FROM app.placement_history_start WHERE id = true",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row2_after.get::<_, i64>(0), ks2);
    assert_eq!(row2_after.get::<_, i64>(1), cut2);
    assert_eq!(row2_after.get::<_, String>(2), "cutover");
    drop(app2);
    drop(owner2);
    db2.drop_db().await;
}

#[tokio::test]
async fn no_audit_and_retirement_lifecycle_boundaries() {
    let Some(db) = TestDb::create("m0008_noaudit").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    apply_migrations_through_0006(&db, true, Some("2026-12-26T03:00:00Z")).await;
    let owner = db.connect_owner().await;
    owner.batch_execute(PRE0008_NO_AUDIT_SQL).await.unwrap();

    // Apply 0008 via migrate()
    let (store, applied) = db.connect_store().await;
    assert_eq!(applied, migrations_after("0006_agent_updates.sql"));
    assert!(
        store
            .check_placement_consistency()
            .await
            .unwrap()
            .is_empty()
    );

    let app = db.connect_app().await;
    let cutover_ms: i64 = app
        .query_one(
            "SELECT (extract(epoch FROM date_trunc('milliseconds', cutover_at)) * 1000)::bigint
             FROM app.placement_history_start WHERE id = true",
            &[],
        )
        .await
        .unwrap()
        .get(0);

    // 1. Device 5: placed in Studio without audit -> observed_at_cutover, null from_revision,
    //    since_at_least: true, and time before cutover is unknown.
    let res5 = store
        .placement_spans(&PlacementsQuery {
            target: PlacementsTarget::Device(DeviceId(5)),
            from: Some(FIXTURE_KNOWN_SINCE - 24 * HOUR_MS),
            to: Some(cutover_ms + HOUR_MS),
            now: cutover_ms + HOUR_MS,
            caller: admin_all(),
        })
        .await
        .unwrap();
    assert_eq!(res5.spans.len(), 2);
    assert_eq!(res5.spans[0].kind, PlacementSpanKind::Unknown);
    assert_eq!(res5.spans[0].to, Some(cutover_ms));
    assert_eq!(res5.spans[1].kind, PlacementSpanKind::Placed);
    assert_eq!(res5.spans[1].site_id, Some(SiteId(1)));
    assert_eq!(res5.spans[1].room_id, Some(RoomId(2)));
    assert_eq!(res5.spans[1].from, cutover_ms);
    assert_eq!(res5.spans[1].to, None);
    assert!(res5.spans[1].since_at_least);
    assert_eq!(res5.spans[1].from_revision, Some(None));

    // 2. Device 2: legacy removal -> bounded unknown tail ending at cutover, never unassigned.
    let res2 = store
        .placement_spans(&PlacementsQuery {
            target: PlacementsTarget::Device(DeviceId(2)),
            from: Some(FIXTURE_KNOWN_SINCE - 24 * HOUR_MS),
            to: Some(cutover_ms + HOUR_MS),
            now: cutover_ms + HOUR_MS,
            caller: admin_all(),
        })
        .await
        .unwrap();
    assert_eq!(res2.spans.len(), 1);
    assert!(res2.spans[0].retired);
    assert_eq!(res2.spans[0].kind, PlacementSpanKind::Unknown);
    assert_eq!(res2.spans[0].to, Some(cutover_ms));

    // 3. Device 6: registered AFTER cutover -> no earlier unknown time.
    let reg6_ms = cutover_ms + 5 * MIN_MS;
    app.execute(
        "INSERT INTO app.devices (id, plugin_id, key, name, lifecycle, created_at)
         OVERRIDING SYSTEM VALUE
         VALUES (6, 'host', 'dev-6', 'Post Cutover', 'ready',
                 timestamptz 'epoch' + ($1::bigint * interval '1 millisecond'))",
        &[&reg6_ms],
    )
    .await
    .unwrap();
    let res6 = store
        .placement_spans(&PlacementsQuery {
            target: PlacementsTarget::Device(DeviceId(6)),
            from: Some(FIXTURE_KNOWN_SINCE - 24 * HOUR_MS),
            to: Some(cutover_ms + HOUR_MS),
            now: cutover_ms + HOUR_MS,
            caller: admin_all(),
        })
        .await
        .unwrap();
    assert_eq!(res6.spans.len(), 1);
    assert_eq!(res6.spans[0].kind, PlacementSpanKind::Unassigned);
    assert_eq!(res6.spans[0].from, reg6_ms);
    assert_eq!(res6.spans[0].to, None);

    // 4. Device 3: unassigned device retired after 0008 -> recorded removal, timeline ends there.
    let retire3_ms = cutover_ms + 10 * MIN_MS;
    let p3 = Pairing {
        enrollment: "3".repeat(32),
        instance: "host-3".into(),
        name: "Active Unassigned".into(),
        credential: Some("a".repeat(64)),
        delivery: None,
        release: None,
    };
    store.approve(&p3).await.unwrap();
    store
        .retire_at(
            &p3,
            &"f".repeat(64),
            &Principal::User(1),
            PlacementClock::Fixed(retire3_ms),
        )
        .await
        .unwrap();
    assert!(
        store
            .check_placement_consistency()
            .await
            .unwrap()
            .is_empty()
    );

    let res3 = store
        .placement_spans(&PlacementsQuery {
            target: PlacementsTarget::Device(DeviceId(3)),
            from: Some(FIXTURE_KNOWN_SINCE),
            to: Some(cutover_ms + HOUR_MS),
            now: cutover_ms + HOUR_MS,
            caller: admin_all(),
        })
        .await
        .unwrap();
    assert_eq!(res3.spans.len(), 1);
    assert!(res3.spans[0].retired);
    assert_eq!(res3.spans[0].kind, PlacementSpanKind::Unassigned);
    assert_eq!(res3.spans[0].from, FIXTURE_KNOWN_SINCE);
    assert_eq!(res3.spans[0].to, Some(retire3_ms));

    drop(app);
    drop(owner);
    drop(store);
    db.drop_db().await;
}

#[tokio::test]
async fn audit_mismatch_reconciliation_all_four_cases() {
    let cases = [
        (
            "open_vs_studio",
            PRE0008_MISMATCH_OPEN_STUDIO_SQL,
            0usize,
            true,
        ),
        (
            "open_vs_unassigned",
            PRE0008_MISMATCH_OPEN_UNASSIGNED_SQL,
            0usize,
            false,
        ),
        (
            "closed_unexplained",
            PRE0008_MISMATCH_CLOSED_UNEXPLAINED_SQL,
            1usize,
            true,
        ),
        (
            "decreasing_times",
            PRE0008_MISMATCH_DECREASING_SQL,
            1usize,
            true,
        ),
    ];

    for (tag, sql, expected_closed_visits, expect_open_studio) in cases {
        let Some(db) = TestDb::create(&format!("mism_{tag}")).await else {
            eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
            return;
        };
        apply_migrations_through_0006(&db, true, Some("2026-12-26T03:00:00Z")).await;
        let owner = db.connect_owner().await;
        owner.batch_execute(sql).await.unwrap();

        // Seed a sample during the gap (2026-12-26T05:45:00Z) and one at 2026-12-26T04:30:00Z.
        owner
            .batch_execute(
                "SET ROLE penatia_telemetry;
                 SELECT telemetry.ensure_partition(DATE '2026-12-26');
                 INSERT INTO telemetry.telemetry (ts, device_id, metric_id, value) VALUES
                     (timestamptz '2026-12-26T04:30:00Z', 5, 51, 11.0),
                     (timestamptz '2026-12-26T05:45:00Z', 5, 51, 99.0);
                 RESET ROLE;",
            )
            .await
            .unwrap();

        let (store, applied) = db.connect_store().await;
        assert_eq!(
            applied,
            migrations_after("0006_agent_updates.sql"),
            "case {tag}"
        );
        assert!(
            store
                .check_placement_consistency()
                .await
                .unwrap()
                .is_empty(),
            "case {tag} consistency failed"
        );

        // Re-apply 0008 directly: full 4-table dump (including placement IDs and full
        // microsecond timestamps) AND trigger identity/state must be identical.
        let app = db.connect_app().await;
        async fn dump_tables(
            c: &tokio_postgres::Client,
        ) -> (Vec<String>, Vec<String>, Vec<String>, String) {
            let pl: Vec<String> = c
                .query(
                    "SELECT id || '|' || device_id || '|' || site_id || '|' || COALESCE(room_id::text, '') || '|'
                            || to_char(from_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS.US') || '|'
                            || COALESCE(to_char(to_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS.US'), '') || '|'
                            || COALESCE(from_revision::text, '') || '|'
                            || COALESCE(to_revision::text, '') || '|' || provenance
                     FROM app.device_placements ORDER BY id",
                    &[],
                )
                .await
                .unwrap()
                .into_iter()
                .map(|r| r.get(0))
                .collect();
            let unk: Vec<String> = c
                .query(
                    "SELECT device_id || '|'
                            || to_char(from_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS.US') || '|'
                            || to_char(to_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS.US')
                     FROM app.placement_unknown ORDER BY device_id, from_at",
                    &[],
                )
                .await
                .unwrap()
                .into_iter()
                .map(|r| r.get(0))
                .collect();
            let rem: Vec<String> = c
                .query(
                    "SELECT device_id || '|'
                            || COALESCE(to_char(removed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS.US'), '') || '|'
                            || provenance
                     FROM app.device_removals ORDER BY device_id",
                    &[],
                )
                .await
                .unwrap()
                .into_iter()
                .map(|r| r.get(0))
                .collect();
            let hist: String = c
                .query_one(
                    "SELECT to_char(known_since AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS.US') || '|'
                            || to_char(cutover_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS.US') || '|'
                            || known_since_source
                     FROM app.placement_history_start WHERE id = true",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            (pl, unk, rem, hist)
        }
        let dump_before = dump_tables(&app).await;
        let trig_before: (i64, String) = {
            let r = owner
                .query_one(
                    "SELECT oid::bigint, tgenabled::text
                     FROM pg_trigger
                     WHERE tgname = 'trg_devices_record_late_removal'
                       AND tgrelid = 'app.devices'::regclass",
                    &[],
                )
                .await
                .unwrap();
            (r.get(0), r.get(1))
        };
        owner
            .batch_execute(migration_sql("0008_placement_history.sql"))
            .await
            .unwrap();
        let dump_after = dump_tables(&app).await;
        let trig_after: (i64, String) = {
            let r = owner
                .query_one(
                    "SELECT oid::bigint, tgenabled::text
                     FROM pg_trigger
                     WHERE tgname = 'trg_devices_record_late_removal'
                       AND tgrelid = 'app.devices'::regclass",
                    &[],
                )
                .await
                .unwrap();
            (r.get(0), r.get(1))
        };
        assert_eq!(
            dump_before, dump_after,
            "case {tag} re-apply changed placement history tables"
        );
        assert_eq!(
            trig_before, trig_after,
            "case {tag} re-apply recreated late-removal trigger"
        );

        let cutover_ms: UnixMillis = app
            .query_one(
                "SELECT (extract(epoch FROM date_trunc('milliseconds', cutover_at)) * 1000)::bigint
                 FROM app.placement_history_start WHERE id = true",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        let t_0400: UnixMillis = 1_798_257_600_000; // 2026-12-26T04:00:00Z
        let t_0430: UnixMillis = 1_798_259_400_000; // 2026-12-26T04:30:00Z
        let t_0500: UnixMillis = 1_798_261_200_000; // 2026-12-26T05:00:00Z

        // Assert exact retained closed visit bounds and exact placement_unknown bounds.
        let closed_rows: Vec<(i64, Option<i64>, i64, i64, String)> = app
            .query(
                "SELECT site_id, room_id,
                        (extract(epoch FROM from_at) * 1000)::bigint,
                        (extract(epoch FROM to_at) * 1000)::bigint,
                        provenance
                 FROM app.device_placements
                 WHERE device_id = 5 AND to_at IS NOT NULL
                 ORDER BY from_at",
                &[],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4)))
            .collect();
        assert_eq!(closed_rows.len(), expected_closed_visits, "case {tag}");
        if expected_closed_visits == 1 {
            assert_eq!(
                closed_rows[0],
                (1, Some(1), t_0400, t_0500, "audit".into()),
                "case {tag} retained visit bounds"
            );
        }

        let expected_unk_from = if expected_closed_visits == 1 {
            t_0500
        } else {
            FIXTURE_KNOWN_SINCE
        };
        let unk_rows: Vec<(i64, i64)> = app
            .query(
                "SELECT (extract(epoch FROM from_at) * 1000)::bigint,
                        (extract(epoch FROM to_at) * 1000)::bigint
                 FROM app.placement_unknown WHERE device_id = 5 ORDER BY from_at",
                &[],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        assert_eq!(
            unk_rows,
            vec![(expected_unk_from, cutover_ms)],
            "case {tag} placement_unknown bounds"
        );

        let open_rows = app
            .query(
                "SELECT site_id, room_id,
                        (extract(epoch FROM from_at) * 1000)::bigint,
                        provenance, from_revision
                 FROM app.device_placements WHERE device_id = 5 AND to_at IS NULL",
                &[],
            )
            .await
            .unwrap();
        if expect_open_studio {
            assert_eq!(open_rows.len(), 1, "case {tag}");
            assert_eq!(open_rows[0].get::<_, i64>(0), 1);
            assert_eq!(open_rows[0].get::<_, Option<i64>>(1), Some(2));
            assert_eq!(open_rows[0].get::<_, i64>(2), cutover_ms);
            assert_eq!(open_rows[0].get::<_, String>(3), "observed_at_cutover");
            assert_eq!(open_rows[0].get::<_, Option<i64>>(4), None);
        } else {
            assert!(open_rows.is_empty(), "case {tag}");
        }

        // The sample at 2026-12-26T05:45:00Z (1798263900000) is inside the unknown gap in all 4 cases!
        // It must NEVER be admitted to Study, Studio, or Unassigned in C2 buckets or point mode,
        // and device 5 MUST be present in its current place with exact unknown[] bounds!
        let gap_ts: UnixMillis = 1_798_263_900_000;
        let current_place = if expect_open_studio {
            PlaceFilter::Room(SiteId(1), RoomId(2))
        } else {
            PlaceFilter::Unassigned
        };
        let cpu = CapabilityId::extension("x.host.cpu-percent").unwrap();
        for pf in [
            PlaceFilter::Room(SiteId(1), RoomId(1)),
            PlaceFilter::Room(SiteId(1), RoomId(2)),
            PlaceFilter::Unassigned,
        ] {
            let b = store
                .place_buckets(&PlaceBucketsQuery {
                    place: pf,
                    capabilities: vec![cpu.clone()],
                    ratios: vec![],
                    from: gap_ts - 5 * MIN_MS,
                    to: gap_ts + 5 * MIN_MS,
                    buckets: 1,
                    after_device: None,
                    caller: admin_all(),
                    allowed_active_caps: None,
                })
                .await
                .unwrap();
            if pf == current_place {
                let d5 = b
                    .devices
                    .iter()
                    .find(|d| d.device == DeviceId(5))
                    .unwrap_or_else(|| panic!("case {tag}: device 5 missing from {pf:?}"));
                assert_eq!(d5.unknown.len(), 1, "case {tag}");
                assert_eq!(d5.unknown[0].from, gap_ts - 5 * MIN_MS);
                assert_eq!(d5.unknown[0].to, gap_ts + 5 * MIN_MS);
                assert!(
                    d5.series.is_empty(),
                    "case {tag} place {pf:?} admitted sample from unknown gap!"
                );
            } else {
                for dev in &b.devices {
                    for s in &dev.series {
                        assert_eq!(
                            s.samples, 0,
                            "case {tag} place {pf:?} admitted sample from unknown gap!"
                        );
                    }
                }
            }
            let pts = store
                .place_points(&PlacePointsQuery {
                    place: pf,
                    capabilities: vec![cpu.clone()],
                    ratios: vec![],
                    at: vec![gap_ts],
                    max_age_ms: 900_000,
                    after_device: None,
                    caller: admin_all(),
                    allowed_active_caps: None,
                })
                .await
                .unwrap();
            if pf == current_place {
                let d5 = pts.moments[0]
                    .devices
                    .iter()
                    .find(|d| d.device == DeviceId(5))
                    .unwrap_or_else(|| panic!("case {tag}: device 5 missing in point mode {pf:?}"));
                assert_eq!(d5.inside, None, "case {tag} place {pf:?} should be unknown");
                assert_eq!(d5.readings[0].reason, PointReadingReason::Unknown);
                assert_eq!(d5.readings[0].value, None);
            } else {
                for dev in &pts.moments[0].devices {
                    assert_eq!(dev.inside, None);
                    assert_eq!(dev.readings[0].reason, PointReadingReason::Unknown);
                    assert_eq!(dev.readings[0].value, None);
                }
            }
        }

        // For open_vs_studio and open_vs_unassigned, 04:30Z is ALSO inside [03:00Z, cutover)
        // unknown time, so the seeded 04:30Z sample (value 11.0) must NEVER be counted!
        if expected_closed_visits == 0 {
            let b0430 = store
                .place_buckets(&PlaceBucketsQuery {
                    place: current_place,
                    capabilities: vec![cpu.clone()],
                    ratios: vec![],
                    from: t_0400,
                    to: t_0500,
                    buckets: 1,
                    after_device: None,
                    caller: admin_all(),
                    allowed_active_caps: None,
                })
                .await
                .unwrap();
            let d5 = b0430
                .devices
                .iter()
                .find(|d| d.device == DeviceId(5))
                .expect("device 5 must be present in current place");
            assert_eq!(d5.unknown.len(), 1);
            assert_eq!(d5.unknown[0].from, t_0400);
            assert_eq!(d5.unknown[0].to, t_0500);
            assert!(
                d5.series.is_empty(),
                "case {tag} admitted 04:30Z sample from unknown time!"
            );

            let p0430 = store
                .place_points(&PlacePointsQuery {
                    place: current_place,
                    capabilities: vec![cpu.clone()],
                    ratios: vec![],
                    at: vec![t_0430],
                    max_age_ms: 900_000,
                    after_device: None,
                    caller: admin_all(),
                    allowed_active_caps: None,
                })
                .await
                .unwrap();
            let d5_p = p0430.moments[0]
                .devices
                .iter()
                .find(|d| d.device == DeviceId(5))
                .expect("device 5 must be present at 04:30Z");
            assert_eq!(d5_p.inside, None);
            assert_eq!(d5_p.readings[0].reason, PointReadingReason::Unknown);
            assert_eq!(d5_p.readings[0].value, None);
        } else {
            // For closed_unexplained and decreasing_times, the 04:30Z sample (value 11.0)
            // IS inside the retained [04:00Z, 05:00Z) Study visit and MUST be admitted!
            let b0430 = store
                .place_buckets(&PlaceBucketsQuery {
                    place: PlaceFilter::Room(SiteId(1), RoomId(1)),
                    capabilities: vec![cpu.clone()],
                    ratios: vec![],
                    from: t_0400,
                    to: t_0500,
                    buckets: 1,
                    after_device: None,
                    caller: admin_all(),
                    allowed_active_caps: None,
                })
                .await
                .unwrap();
            let d5 = b0430
                .devices
                .iter()
                .find(|d| d.device == DeviceId(5))
                .expect("device 5 must be present in Study for retained visit");
            assert_eq!(d5.series.len(), 1);
            assert_eq!(d5.series[0].samples, 1);
            assert!((d5.series[0].points[0].avg - 11.0).abs() < 1e-9);
        }

        // Verify C1 timeline on device 5 matches exact retained visit + unknown gap + observed tail.
        let c1_5 = store
            .placement_spans(&PlacementsQuery {
                target: PlacementsTarget::Device(DeviceId(5)),
                from: Some(FIXTURE_KNOWN_SINCE),
                to: Some(cutover_ms + HOUR_MS),
                now: cutover_ms + HOUR_MS,
                caller: admin_all(),
            })
            .await
            .unwrap();
        assert!(
            c1_5.spans.iter().any(|s| {
                s.kind == PlacementSpanKind::Unknown
                    && s.from == expected_unk_from
                    && s.to == Some(cutover_ms)
            }),
            "case {tag}: C1 missing expected unknown span"
        );
        if expected_closed_visits == 1 {
            assert!(
                c1_5.spans.iter().any(|s| {
                    s.kind == PlacementSpanKind::Placed
                        && s.room_id == Some(RoomId(1))
                        && s.from == t_0400
                        && s.to == Some(t_0500)
                }),
                "case {tag}: C1 missing retained Study visit"
            );
        }
        if expect_open_studio {
            assert!(
                c1_5.spans.iter().any(|s| {
                    s.kind == PlacementSpanKind::Placed
                        && s.room_id == Some(RoomId(2))
                        && s.from == cutover_ms
                        && s.to.is_none()
                        && s.since_at_least
                }),
                "case {tag}: C1 missing observed_at_cutover Studio span"
            );
        }

        drop(app);
        drop(owner);
        drop(store);
        db.drop_db().await;
    }
}

#[tokio::test]
async fn effective_instant_monotonicity_lock_wait_and_bulk_validation() {
    let Some(db) = TestDb::create("m0008_instants").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let (store, _) = db.connect_store().await;
    seed_plugin(&store, "p1").await;
    for id in 1..=3 {
        store
            .save_device(&sample_device(
                id,
                "p1",
                &format!("Dev {id}"),
                Lifecycle::Ready,
            ))
            .await
            .unwrap();
    }
    // Pin device registration timestamps cleanly before FIXTURE_T so wall-clock tests
    // running after Dec 2026 never postdate FIXTURE_T.
    {
        let app = db.connect_app().await;
        app.execute(
            "UPDATE app.devices SET created_at = timestamptz '2026-12-20T00:00:00Z' WHERE id IN (1, 2, 3)",
            &[],
        )
        .await
        .unwrap();
    }
    let owner = Principal::User(1);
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
    let r1 = store
        .apply_location_change(
            &owner,
            s1.revision,
            &LocationChange::CreateRoom {
                site_id: SiteId(s1.id),
                name: "Study".into(),
            },
        )
        .await
        .unwrap();
    let r2 = store
        .apply_location_change(
            &owner,
            r1.revision,
            &LocationChange::CreateRoom {
                site_id: SiteId(s1.id),
                name: "Studio".into(),
            },
        )
        .await
        .unwrap();

    // 1. Two moves of device 1 in the same millisecond get strictly increasing instants: T, T+1.
    let m1 = store
        .place_many_at(
            &owner,
            r2.revision,
            &[PlaceEntry {
                device_id: DeviceId(1),
                site_id: Some(SiteId(s1.id)),
                room_id: Some(RoomId(r1.id)),
            }],
            PlacementClock::Fixed(FIXTURE_T),
        )
        .await
        .unwrap();
    assert_eq!(m1.effective_at, Some(FIXTURE_T));

    let m2 = store
        .place_many_at(
            &owner,
            m1.revision,
            &[PlaceEntry {
                device_id: DeviceId(1),
                site_id: Some(SiteId(s1.id)),
                room_id: Some(RoomId(r2.id)),
            }],
            PlacementClock::Fixed(FIXTURE_T),
        )
        .await
        .unwrap();
    assert_eq!(m2.effective_at, Some(FIXTURE_T + 1));

    // 2. Contended bulk move of devices with different latest boundaries (dev 1 at T+1,
    //    dev 2 at T+50, dev 3 at T+20) gets ONE instant = T+51 (> all of them).
    let m_d2 = store
        .place_many_at(
            &owner,
            m2.revision,
            &[PlaceEntry {
                device_id: DeviceId(2),
                site_id: Some(SiteId(s1.id)),
                room_id: Some(RoomId(r1.id)),
            }],
            PlacementClock::Fixed(FIXTURE_T + 50),
        )
        .await
        .unwrap();
    let m_d3 = store
        .place_many_at(
            &owner,
            m_d2.revision,
            &[PlaceEntry {
                device_id: DeviceId(3),
                site_id: Some(SiteId(s1.id)),
                room_id: Some(RoomId(r1.id)),
            }],
            PlacementClock::Fixed(FIXTURE_T + 20),
        )
        .await
        .unwrap();
    let bulk = store
        .place_many_at(
            &owner,
            m_d3.revision,
            &[
                PlaceEntry {
                    device_id: DeviceId(3),
                    site_id: Some(SiteId(s1.id)),
                    room_id: Some(RoomId(r2.id)),
                },
                PlaceEntry {
                    device_id: DeviceId(1),
                    site_id: Some(SiteId(s1.id)),
                    room_id: Some(RoomId(r1.id)),
                },
                PlaceEntry {
                    device_id: DeviceId(2),
                    site_id: Some(SiteId(s1.id)),
                    room_id: Some(RoomId(r2.id)),
                },
            ],
            PlacementClock::Fixed(FIXTURE_T + 10), // behind all boundaries!
        )
        .await
        .unwrap();
    assert_eq!(bulk.effective_at, Some(FIXTURE_T + 51));
    assert_eq!(bulk.revision, m_d3.revision + 3);
    assert_eq!(
        bulk.moved.iter().map(|m| m.device_id).collect::<Vec<_>>(),
        vec![DeviceId(1), DeviceId(2), DeviceId(3)]
    );
    let recent = store.location_audit(3).await.unwrap();
    assert!(recent.iter().all(|e| e.at == FIXTURE_T + 51));

    // 3. Astra #10 & Fable R2-4: A multi-device `place_many` batch whose devices already
    //    have different prior boundaries waits on `location_revision FOR UPDATE` (established
    //    deterministically via `wait_for_blocked_app_backends` BEFORE the blocker commits!).
    //    Once the blocker commits at `blocker_at`, the waiting batch MUST get ONE effective
    //    instant `eff >= blocker_at` across ALL of its audit rows AND ALL closed (`to_at`) and
    //    opened (`from_at`) placement interval boundaries!
    store
        .save_device(&sample_device(4, "p1", "Dev 4", Lifecycle::Ready))
        .await
        .unwrap();
    store
        .save_device(&sample_device(5, "p1", "Dev 5", Lifecycle::Ready))
        .await
        .unwrap();
    store
        .save_device(&sample_device(6, "p1", "Dev 6", Lifecycle::Ready))
        .await
        .unwrap();
    let s1_id = SiteId(s1.id);
    let r1_id = RoomId(r1.id);
    let r2_id = RoomId(r2.id);
    // Give devices 5 and 6 distinct prior placements at different instants so the waiting
    // batch closes both prior intervals and opens two new intervals at ONE shared instant.
    let pre_rev = store.locations_snapshot().await.unwrap().revision;
    let pre5 = store
        .place_many_at(
            &owner,
            pre_rev,
            &[PlaceEntry {
                device_id: DeviceId(5),
                site_id: Some(s1_id),
                room_id: Some(r1_id),
            }],
            PlacementClock::Fixed(FIXTURE_T + 100),
        )
        .await
        .unwrap();
    let pre6 = store
        .place_many_at(
            &owner,
            pre5.revision,
            &[PlaceEntry {
                device_id: DeviceId(6),
                site_id: Some(s1_id),
                room_id: Some(r2_id),
            }],
            PlacementClock::Fixed(FIXTURE_T + 200),
        )
        .await
        .unwrap();
    let _ = pre6;

    let owner_sql_wait = db.connect_owner().await;
    let mut blocker = db.connect_app().await;
    let blocker_pid: i32 = blocker
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    let tx = blocker.transaction().await.unwrap();
    let rev_before_blocker: i64 = tx
        .query_one(
            "SELECT revision FROM app.location_revision WHERE singleton = 1 FOR UPDATE",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    let blocker_rev = rev_before_blocker + 1;

    let store_clone = store.clone();
    let owner_clone = owner.clone();
    // Waiter expects `blocker_rev`, so it can only succeed AFTER blocker commits `blocker_rev`.
    // Moves devices 5 and 6 (different prior boundaries) in ONE atomic `place_many` batch.
    let waiter = tokio::spawn(async move {
        store_clone
            .place_many(
                &owner_clone,
                blocker_rev,
                &[
                    PlaceEntry {
                        device_id: DeviceId(6),
                        site_id: Some(s1_id),
                        room_id: Some(r1_id),
                    },
                    PlaceEntry {
                        device_id: DeviceId(5),
                        site_id: Some(s1_id),
                        room_id: Some(r2_id),
                    },
                ],
            )
            .await
    });
    // Prove the waiter backend is genuinely blocked on the lock BEFORE blocker commits.
    let blocked_pids =
        wait_for_blocked_app_backends(&owner_sql_wait, &db.db_name, &[blocker_pid], 1).await;
    assert_eq!(blocked_pids.len(), 1);
    // Now blocker samples wall-clock `clock_timestamp()` and commits a real placement of device 4.
    let blocker_at: i64 = tx
        .query_one(
            "SELECT (extract(epoch FROM date_trunc('milliseconds', clock_timestamp())) * 1000)::bigint",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    tx.execute(
        "UPDATE app.devices SET site_id = $1, room_id = NULL WHERE id = 4",
        &[&s1.id],
    )
    .await
    .unwrap();
    tx.execute(
        "INSERT INTO app.device_placements
             (device_id, site_id, room_id, from_at, to_at, from_revision, to_revision, provenance)
         VALUES (4, $1, NULL, timestamptz 'epoch' + ($2::bigint * interval '1 millisecond'),
                 NULL, $3, NULL, 'live')",
        &[&s1.id, &blocker_at, &blocker_rev],
    )
    .await
    .unwrap();
    tx.execute(
        "UPDATE app.location_revision SET revision = $1 WHERE singleton = 1",
        &[&blocker_rev],
    )
    .await
    .unwrap();
    tx.execute(
        "INSERT INTO app.location_audit
             (at, principal, outcome, op, revision, target_kind, target_id, before_snapshot, after_snapshot)
         VALUES (timestamptz 'epoch' + ($1::bigint * interval '1 millisecond'),
                 'user:1', 'changed', 'place', $2, 'device', 4,
                 '{\"site\":null,\"room\":null}'::jsonb,
                 jsonb_build_object('site', jsonb_build_object('id', $3::bigint, 'name', 'Home'), 'room', null))",
        &[&blocker_at, &blocker_rev, &s1.id],
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let waited = waiter.await.unwrap().unwrap();
    assert!(waited.changed);
    assert_eq!(waited.revision, blocker_rev + 2);
    let waiter_eff = waited.effective_at.expect("waiting batch effective_at");
    assert!(
        waiter_eff >= blocker_at,
        "waiter effective instant {waiter_eff} preceded blocker's committed instant {blocker_at}"
    );
    // All audit rows for the waiting batch share `waiter_eff >= blocker_at`.
    let audit_latest = store.location_audit(3).await.unwrap();
    assert_eq!(audit_latest[0].revision, Some(blocker_rev + 2));
    assert_eq!(audit_latest[1].revision, Some(blocker_rev + 1));
    assert_eq!(audit_latest[2].revision, Some(blocker_rev));
    assert_eq!(audit_latest[2].at, blocker_at);
    assert_eq!(audit_latest[0].at, waiter_eff);
    assert_eq!(audit_latest[1].at, waiter_eff);
    // All closed (`to_at`) and opened (`from_at`) placement boundaries for BOTH devices 5 & 6
    // equal the exact same `waiter_eff`!
    type WaiterBoundRow = (i64, i64, Option<i64>, Option<i64>, Option<i64>);
    let waiter_bounds: Vec<WaiterBoundRow> = owner_sql_wait
        .query(
            "SELECT device_id,
                    (extract(epoch FROM from_at) * 1000)::bigint,
                    (extract(epoch FROM to_at) * 1000)::bigint,
                    from_revision,
                    to_revision
             FROM app.device_placements
             WHERE device_id IN (5, 6)
             ORDER BY device_id, from_at",
            &[],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4)))
        .collect();
    assert_eq!(waiter_bounds.len(), 4);
    // Device 5: prior closed at waiter_eff (to_rev = blocker_rev+1), new opened at waiter_eff (from_rev = blocker_rev+1)
    assert_eq!(waiter_bounds[0].0, 5);
    assert_eq!(waiter_bounds[0].2, Some(waiter_eff));
    assert_eq!(waiter_bounds[0].4, Some(blocker_rev + 1));
    assert_eq!(waiter_bounds[1].0, 5);
    assert_eq!(waiter_bounds[1].1, waiter_eff);
    assert_eq!(waiter_bounds[1].2, None);
    assert_eq!(waiter_bounds[1].3, Some(blocker_rev + 1));
    // Device 6: prior closed at waiter_eff (to_rev = blocker_rev+2), new opened at waiter_eff (from_rev = blocker_rev+2)
    assert_eq!(waiter_bounds[2].0, 6);
    assert_eq!(waiter_bounds[2].2, Some(waiter_eff));
    assert_eq!(waiter_bounds[2].4, Some(blocker_rev + 2));
    assert_eq!(waiter_bounds[3].0, 6);
    assert_eq!(waiter_bounds[3].1, waiter_eff);
    assert_eq!(waiter_bounds[3].2, None);
    assert_eq!(waiter_bounds[3].3, Some(blocker_rev + 2));

    // 3b. Astra #10: Truly concurrent bulk moves at the same expected revision: exactly one
    //     commits, the other returns StaleRevision, and committed placements, intervals,
    //     audit rows, and consistency invariants match ONLY the winning batch!
    let race_rev = store.locations_snapshot().await.unwrap().revision;
    let s_a = store.clone();
    let s_b = store.clone();
    let o_a = owner.clone();
    let o_b = owner.clone();
    let entries_a = [
        PlaceEntry {
            device_id: DeviceId(4),
            site_id: Some(s1_id),
            room_id: Some(r1_id),
        },
        PlaceEntry {
            device_id: DeviceId(5),
            site_id: Some(s1_id),
            room_id: Some(r1_id),
        },
    ];
    let entries_b = [
        PlaceEntry {
            device_id: DeviceId(5),
            site_id: Some(s1_id),
            room_id: Some(r2_id),
        },
        PlaceEntry {
            device_id: DeviceId(4),
            site_id: Some(s1_id),
            room_id: Some(r2_id),
        },
    ];
    let (res_a, res_b) = tokio::join!(
        s_a.place_many(&o_a, race_rev, &entries_a),
        s_b.place_many(&o_b, race_rev, &entries_b),
    );
    let (won_a, win_mut) = match (res_a, res_b) {
        (Ok(ok), Err(LocationStoreError::StaleRevision)) => (true, ok),
        (Err(LocationStoreError::StaleRevision), Ok(ok)) => (false, ok),
        other => panic!("expected one Ok and one StaleRevision, got {other:?}"),
    };
    assert!(win_mut.changed);
    let winning_room = if won_a { r1_id } else { r2_id };
    let expected_moved_devs = if won_a {
        // Both dev 4 (direct) and dev 5 (r2) moved to r1!
        vec![DeviceId(4), DeviceId(5)]
    } else {
        // Dev 5 was already in r2, so only dev 4 moved to r2!
        vec![DeviceId(4)]
    };
    assert_eq!(
        win_mut
            .moved
            .iter()
            .map(|m| m.device_id)
            .collect::<Vec<_>>(),
        expected_moved_devs
    );
    assert_eq!(
        win_mut.revision,
        race_rev + expected_moved_devs.len() as i64
    );
    let post_race_snap = store.locations_snapshot().await.unwrap();
    assert_eq!(post_race_snap.revision, win_mut.revision);
    assert_eq!(
        post_race_snap.catalog.placements.get(&DeviceId(4)),
        Some(&Placement::Room(s1_id, winning_room))
    );
    assert_eq!(
        post_race_snap.catalog.placements.get(&DeviceId(5)),
        Some(&Placement::Room(s1_id, winning_room))
    );
    // Open placement intervals in app.device_placements match ONLY the winning room.
    let open_rooms: Vec<(i64, Option<i64>)> = owner_sql_wait
        .query(
            "SELECT device_id, room_id FROM app.device_placements
             WHERE device_id IN (4, 5) AND to_at IS NULL ORDER BY device_id",
            &[],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    assert_eq!(
        open_rooms,
        vec![(4, Some(winning_room.0)), (5, Some(winning_room.0))]
    );
    // Audit rows written by the race match ONLY the winning room and winning revision(s).
    let race_audit = store
        .location_audit(u32::try_from(expected_moved_devs.len()).unwrap())
        .await
        .unwrap();
    for ev in &race_audit {
        assert_eq!(ev.op, "place");
        assert_eq!(
            ev.after
                .as_ref()
                .and_then(|s| s.room.as_ref())
                .map(|r| r.id),
            Some(winning_room.0)
        );
    }
    assert!(
        store
            .check_placement_consistency()
            .await
            .unwrap()
            .is_empty()
    );
    drop(owner_sql_wait);

    // Place device 1 back at Home direct for section 4's noop check.
    let cur_rev = store.locations_snapshot().await.unwrap().revision;
    store
        .apply_location_change(
            &owner,
            cur_rev,
            &LocationChange::Place {
                device_id: DeviceId(1),
                site_id: Some(s1_id),
                room_id: None,
            },
        )
        .await
        .unwrap();

    // 4. place_many validation: 1 invalid entry changes nothing; stale revision -> no change;
    //    65 entries -> refused; all unchanged -> changed: false.
    let snap_before = store.locations_snapshot().await.unwrap();
    let err_invalid = store
        .place_many(
            &owner,
            snap_before.revision,
            &[
                PlaceEntry {
                    device_id: DeviceId(1),
                    site_id: None,
                    room_id: None,
                },
                PlaceEntry {
                    device_id: DeviceId(2),
                    site_id: None,
                    room_id: Some(RoomId(r1.id)), // invalid: room without site
                },
            ],
        )
        .await;
    assert!(matches!(
        err_invalid,
        Err(LocationStoreError::RoomNotInSite)
    ));
    assert_eq!(store.locations_snapshot().await.unwrap(), snap_before);

    let err_stale = store
        .place_many(
            &owner,
            snap_before.revision - 1,
            &[PlaceEntry {
                device_id: DeviceId(1),
                site_id: None,
                room_id: None,
            }],
        )
        .await;
    assert!(matches!(err_stale, Err(LocationStoreError::StaleRevision)));

    let too_many: Vec<PlaceEntry> = (1..=65)
        .map(|id| PlaceEntry {
            device_id: DeviceId(id),
            site_id: None,
            room_id: None,
        })
        .collect();
    let err_65 = store
        .place_many(&owner, snap_before.revision, &too_many)
        .await;
    assert!(matches!(err_65, Err(LocationStoreError::InvalidBatch(_))));

    let noop = store
        .place_many(
            &owner,
            snap_before.revision,
            &[PlaceEntry {
                device_id: DeviceId(1),
                site_id: Some(SiteId(s1.id)),
                room_id: None,
            }],
        )
        .await
        .unwrap();
    assert!(!noop.changed);
    assert_eq!(noop.revision, snap_before.revision);
    assert!(noop.moved.is_empty());
    assert_eq!(noop.unchanged, vec![DeviceId(1)]);

    assert!(
        store
            .check_placement_consistency()
            .await
            .unwrap()
            .is_empty()
    );

    drop(blocker);
    drop(store);
    db.drop_db().await;
}

#[tokio::test]
async fn fixture_8_8_numbers_buckets_moments_move_undo_bulk() {
    let Some(db) = TestDb::create("m0008_f88").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let (store, _) = db.connect_store().await;
    let owner_sql = db.connect_owner().await;
    owner_sql.batch_execute(BASE_SQL).await.unwrap();
    assert!(
        store
            .check_placement_consistency()
            .await
            .unwrap()
            .is_empty()
    );

    let cpu = CapabilityId::extension("x.host.cpu-percent").unwrap();
    let disk_ratio = RatioSpec {
        numerator: CapabilityId::extension("x.host.disk-used").unwrap(),
        denominator: CapabilityId::extension("x.host.disk-total").unwrap(),
    };
    let temp = CapabilityId::matter(0x0402, 0x0000);

    // 24 h page window: 10:00 SGT 27 Dec (02:00Z) to 10:00 SGT 28 Dec (02:00Z), 24 hourly buckets.
    let page24_from: UnixMillis = 1_798_336_800_000;
    let page24_to: UnixMillis = 1_798_423_200_000;
    // 24 h moments: T - 24h .. T (25 instants, strictly ascending).
    let moments24: Vec<UnixMillis> = (0..=24).rev().map(|k| FIXTURE_T - k * HOUR_MS).collect();

    // 1. Living room 24h page window: 14 of 24 buckets, 156 of 279 samples; 24h moments: inside at 13 of 25.
    let lr_b = store
        .place_buckets(&PlaceBucketsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(3)),
            capabilities: vec![temp.clone()],
            ratios: vec![],
            from: page24_from,
            to: page24_to,
            buckets: 24,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    assert_eq!(lr_b.devices.len(), 1);
    assert_eq!(lr_b.devices[0].device, DeviceId(7));
    assert!(lr_b.devices[0].unknown.is_empty());
    assert_eq!(lr_b.devices[0].series.len(), 1);
    assert_eq!(lr_b.devices[0].series[0].points.len(), 14);
    assert_eq!(lr_b.devices[0].series[0].samples, 156);

    let lr_p = store
        .place_points(&PlacePointsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(3)),
            capabilities: vec![temp.clone()],
            ratios: vec![],
            at: moments24.clone(),
            max_age_ms: 900_000,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    let lr_inside = lr_p
        .moments
        .iter()
        .filter(|m| m.devices[0].inside == Some(true))
        .count();
    let lr_outside = lr_p
        .moments
        .iter()
        .filter(|m| m.devices[0].inside == Some(false))
        .count();
    assert_eq!(lr_inside, 13);
    assert_eq!(lr_outside, 12);

    // 2. Daikin CPU & disk-ratio request: 1 unsupported placeholder per inside moment, no series in bucket mode.
    let lr_cpu_b = store
        .place_buckets(&PlaceBucketsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(3)),
            capabilities: vec![cpu.clone()],
            ratios: vec![disk_ratio.clone()],
            from: page24_from,
            to: page24_to,
            buckets: 24,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    assert_eq!(lr_cpu_b.devices.len(), 1);
    assert!(lr_cpu_b.devices[0].series.is_empty());

    let lr_cpu_p = store
        .place_points(&PlacePointsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(3)),
            capabilities: vec![cpu.clone()],
            ratios: vec![disk_ratio.clone()],
            at: moments24.clone(),
            max_age_ms: 900_000,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    for m in &lr_cpu_p.moments {
        let d = &m.devices[0];
        assert_eq!(d.readings.len(), 2);
        if d.inside == Some(true) {
            assert_eq!(d.readings[0].reason, PointReadingReason::Unsupported);
            assert_eq!(d.readings[0].endpoint, None);
            assert_eq!(d.readings[0].unit, None);
            assert_eq!(d.readings[0].value, None);
            assert_eq!(d.readings[1].kind, TelemetrySeriesKind::Ratio);
            assert_eq!(d.readings[1].reason, PointReadingReason::Unsupported);
        } else {
            assert_eq!(d.readings[0].reason, PointReadingReason::Outside);
            assert_eq!(d.readings[1].reason, PointReadingReason::Outside);
        }
    }

    // 3. Home 24 h peaks & NAS disk ratio (0.67).
    let home_b = store
        .place_buckets(&PlaceBucketsQuery {
            place: PlaceFilter::Site(SiteId(1)),
            capabilities: vec![cpu.clone()],
            ratios: vec![disk_ratio.clone()],
            from: page24_from,
            to: page24_to,
            buckets: 24,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    let zspace_cpu = home_b
        .devices
        .iter()
        .find(|d| d.device == DeviceId(2))
        .unwrap()
        .series
        .iter()
        .find(|s| s.kind == TelemetrySeriesKind::Capability)
        .unwrap();
    let z_peak = zspace_cpu
        .points
        .iter()
        .max_by(|a, b| a.max.total_cmp(&b.max))
        .unwrap();
    assert!((z_peak.max - 35.6).abs() < 1e-9);
    assert_eq!(z_peak.peak_at, FIXTURE_T - 540 * MIN_MS); // 28 Dec 00:12 SGT

    let nas_dev = home_b
        .devices
        .iter()
        .find(|d| d.device == DeviceId(5))
        .unwrap();
    let nas_cpu = nas_dev
        .series
        .iter()
        .find(|s| s.kind == TelemetrySeriesKind::Capability)
        .unwrap();
    let nas_peak = nas_cpu
        .points
        .iter()
        .max_by(|a, b| a.max.total_cmp(&b.max))
        .unwrap();
    assert!((nas_peak.max - 34.1).abs() < 1e-9);
    assert_eq!(nas_peak.peak_at, FIXTURE_T - 1020 * MIN_MS); // 27 Dec 16:12 SGT

    let nas_disk = nas_dev
        .series
        .iter()
        .find(|s| s.kind == TelemetrySeriesKind::Ratio)
        .unwrap();
    assert_eq!(nas_disk.unit, None);
    assert!(nas_disk.points.iter().all(|p| (p.avg - 0.67).abs() < 1e-9));

    // 4. C1: window before known_since (25 Dec), Mac mini spans, Home site coalescing, ever_occupied.
    let pre_ks_from = FIXTURE_KNOWN_SINCE - 24 * HOUR_MS;
    let c1_mac = store
        .placement_spans(&PlacementsQuery {
            target: PlacementsTarget::Device(DeviceId(4)),
            from: Some(pre_ks_from),
            to: Some(FIXTURE_T),
            now: FIXTURE_T,
            caller: admin_all(),
        })
        .await
        .unwrap();
    assert_eq!(c1_mac.known_since, FIXTURE_KNOWN_SINCE);
    assert_eq!(c1_mac.spans.len(), 4);
    assert_eq!(c1_mac.spans[0].kind, PlacementSpanKind::Unknown);
    assert_eq!(c1_mac.spans[0].from, pre_ks_from);
    assert_eq!(c1_mac.spans[0].to, Some(FIXTURE_KNOWN_SINCE));
    assert_eq!(c1_mac.spans[1].kind, PlacementSpanKind::Unassigned);
    assert_eq!(c1_mac.spans[2].kind, PlacementSpanKind::Placed);
    assert_eq!(c1_mac.spans[2].room_id, Some(RoomId(1)));
    assert_eq!(c1_mac.spans[3].kind, PlacementSpanKind::Placed);
    assert_eq!(c1_mac.spans[3].room_id, Some(RoomId(2)));
    assert_eq!(c1_mac.spans[3].to, None);

    // Site coalescing on Home: Mac mini has 1 merged span starting 26 Dec 11:33, room_id = 2.
    let c1_home = store
        .placement_spans(&PlacementsQuery {
            target: PlacementsTarget::Place(PlaceFilter::Site(SiteId(1))),
            from: Some(FIXTURE_KNOWN_SINCE),
            to: Some(FIXTURE_T),
            now: FIXTURE_T,
            caller: admin_all(),
        })
        .await
        .unwrap();
    let mac_home_spans: Vec<_> = c1_home
        .spans
        .iter()
        .filter(|s| s.device_id == DeviceId(4))
        .collect();
    assert_eq!(mac_home_spans.len(), 1);
    assert_eq!(mac_home_spans[0].from, FIXTURE_KNOWN_SINCE + 33 * MIN_MS);
    assert_eq!(mac_home_spans[0].room_id, Some(RoomId(2)));
    assert_eq!(mac_home_spans[0].to, None);
    assert!(c1_home.place.unwrap().ever_occupied);

    let c1_bedroom = store
        .placement_spans(&PlacementsQuery {
            target: PlacementsTarget::Place(PlaceFilter::Room(SiteId(1), RoomId(4))),
            from: Some(FIXTURE_KNOWN_SINCE),
            to: Some(FIXTURE_T),
            now: FIXTURE_T,
            caller: admin_all(),
        })
        .await
        .unwrap();
    assert!(c1_bedroom.spans.is_empty());
    assert!(!c1_bedroom.place.unwrap().ever_occupied);

    // Pre-known_since instant in point mode -> non-empty Studio devices, inside: null, reason: unknown;
    // in bucket mode -> non-empty Studio devices with exact unknown[] bounds [pre_ks_from, known_since).
    let pre_pts = store
        .place_points(&PlacePointsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(2)),
            capabilities: vec![cpu.clone()],
            ratios: vec![],
            at: vec![pre_ks_from + HOUR_MS],
            max_age_ms: 900_000,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    assert_eq!(pre_pts.moments[0].devices.len(), 3);
    assert!(
        pre_pts.moments[0]
            .devices
            .iter()
            .all(|d| d.inside.is_none() && d.readings[0].reason == PointReadingReason::Unknown)
    );

    let pre_b = store
        .place_buckets(&PlaceBucketsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(2)),
            capabilities: vec![cpu.clone()],
            ratios: vec![],
            from: pre_ks_from,
            to: FIXTURE_KNOWN_SINCE + HOUR_MS,
            buckets: 25,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    assert_eq!(pre_b.devices.len(), 3);
    for d in &pre_b.devices {
        assert_eq!(d.unknown.len(), 1);
        assert_eq!(d.unknown[0].from, pre_ks_from);
        assert_eq!(d.unknown[0].to, FIXTURE_KNOWN_SINCE);
    }

    // Unassigned admits only unassigned spans (MacBook Pro all 279; Daikin 123 before 20:14).
    let unass_b = store
        .place_buckets(&PlaceBucketsQuery {
            place: PlaceFilter::Unassigned,
            capabilities: vec![cpu.clone(), temp.clone()],
            ratios: vec![],
            from: page24_from,
            to: page24_to,
            buckets: 24,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    let mbp = unass_b
        .devices
        .iter()
        .find(|d| d.device == DeviceId(3))
        .unwrap();
    assert_eq!(mbp.series[0].samples, 279);
    let daikin_unass = unass_b
        .devices
        .iter()
        .find(|d| d.device == DeviceId(7))
        .unwrap();
    assert_eq!(daikin_unass.series[0].samples, 279 - 156);

    // 5. Scenario `move-nas` at T: NAS Studio -> Study (one-entry place_many).
    let owner = Principal::User(1);
    let moved = store
        .place_many_at(
            &owner,
            12,
            &[PlaceEntry {
                device_id: DeviceId(5),
                site_id: Some(SiteId(1)),
                room_id: Some(RoomId(1)),
            }],
            PlacementClock::Fixed(FIXTURE_T),
        )
        .await
        .unwrap();
    assert_eq!(moved.revision, 13);
    assert!(moved.changed);
    assert!(
        store
            .check_placement_consistency()
            .await
            .unwrap()
            .is_empty()
    );

    let count_nas_inside = |res: &penatia_store::PlacePointsResult| -> usize {
        res.moments
            .iter()
            .filter(|m| {
                m.devices
                    .iter()
                    .any(|d| d.device == DeviceId(5) && d.inside == Some(true))
            })
            .count()
    };

    let studio_p = store
        .place_points(&PlacePointsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(2)),
            capabilities: vec![cpu.clone()],
            ratios: vec![],
            at: moments24.clone(),
            max_age_ms: 900_000,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    let study_p = store
        .place_points(&PlacePointsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(1)),
            capabilities: vec![cpu.clone()],
            ratios: vec![],
            at: moments24.clone(),
            max_age_ms: 900_000,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    let home_p = store
        .place_points(&PlacePointsQuery {
            place: PlaceFilter::Site(SiteId(1)),
            capabilities: vec![cpu.clone()],
            ratios: vec![],
            at: moments24.clone(),
            max_age_ms: 900_000,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    assert_eq!(count_nas_inside(&studio_p), 24);
    assert_eq!(count_nas_inside(&study_p), 1);
    assert_eq!(count_nas_inside(&home_p), 25);

    // Study's 1 reading for NAS at T is 6%, sample_at = T, age_ms = 0.
    let nas_study_t = study_p
        .moments
        .last()
        .unwrap()
        .devices
        .iter()
        .find(|d| d.device == DeviceId(5))
        .unwrap();
    assert_eq!(nas_study_t.inside, Some(true));
    assert_eq!(nas_study_t.readings[0].value, Some(6.0));
    assert_eq!(nas_study_t.readings[0].sample_at, Some(FIXTURE_T));
    assert_eq!(nas_study_t.readings[0].age_ms, Some(0));
    assert!(nas_study_t.readings[0].fresh);

    // Page window (279 total): Studio 278, Study 1, Home 279; 34.1% peak stays in Studio.
    let nas_samples = |res: &penatia_store::PlaceBucketsResult| -> i64 {
        res.devices
            .iter()
            .find(|d| d.device == DeviceId(5))
            .unwrap()
            .series[0]
            .samples
    };
    let studio_b = store
        .place_buckets(&PlaceBucketsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(2)),
            capabilities: vec![cpu.clone()],
            ratios: vec![],
            from: page24_from,
            to: page24_to,
            buckets: 24,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    let study_b = store
        .place_buckets(&PlaceBucketsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(1)),
            capabilities: vec![cpu.clone()],
            ratios: vec![],
            from: page24_from,
            to: page24_to,
            buckets: 24,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    let home_b2 = store
        .place_buckets(&PlaceBucketsQuery {
            place: PlaceFilter::Site(SiteId(1)),
            capabilities: vec![cpu.clone()],
            ratios: vec![],
            from: page24_from,
            to: page24_to,
            buckets: 24,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    assert_eq!(nas_samples(&studio_b), 278);
    assert_eq!(nas_samples(&study_b), 1);
    assert_eq!(nas_samples(&home_b2), 279);
    let studio_nas_peak = studio_b
        .devices
        .iter()
        .find(|d| d.device == DeviceId(5))
        .unwrap()
        .series[0]
        .points
        .iter()
        .max_by(|a, b| a.max.total_cmp(&b.max))
        .unwrap();
    assert!((studio_nas_peak.max - 34.1).abs() < 1e-9);
    assert_eq!(studio_nas_peak.peak_at, FIXTURE_T - 1020 * MIN_MS);

    // Explicit request: from = T - 24h, to = T + 5 min, 289 buckets -> Studio 288, Study 1, Home 289.
    let exp_from = FIXTURE_T - 24 * HOUR_MS;
    let exp_to = FIXTURE_T + 5 * MIN_MS;
    for (pf, expected) in [
        (PlaceFilter::Room(SiteId(1), RoomId(2)), 288),
        (PlaceFilter::Room(SiteId(1), RoomId(1)), 1),
        (PlaceFilter::Site(SiteId(1)), 289),
    ] {
        let res = store
            .place_buckets(&PlaceBucketsQuery {
                place: pf,
                capabilities: vec![cpu.clone()],
                ratios: vec![],
                from: exp_from,
                to: exp_to,
                buckets: 289,
                after_device: None,
                caller: admin_all(),
                allowed_active_caps: None,
            })
            .await
            .unwrap();
        assert_eq!(nas_samples(&res), expected, "explicit request {pf:?}");
    }

    // 6. Undo at T: revision 14, Study visit [T, T+1ms), reading at T STAYS in Study!
    let undo = store
        .place_many_at(
            &owner,
            13,
            &[PlaceEntry {
                device_id: DeviceId(5),
                site_id: moved.moved[0].from.site_id(),
                room_id: moved.moved[0].from.room_id(),
            }],
            PlacementClock::Fixed(FIXTURE_T),
        )
        .await
        .unwrap();
    assert_eq!(undo.revision, 14);
    assert_eq!(undo.effective_at, Some(FIXTURE_T + 1));
    assert!(
        store
            .check_placement_consistency()
            .await
            .unwrap()
            .is_empty()
    );

    for (pf, expected) in [
        (PlaceFilter::Room(SiteId(1), RoomId(2)), 288),
        (PlaceFilter::Room(SiteId(1), RoomId(1)), 1),
        (PlaceFilter::Site(SiteId(1)), 289),
    ] {
        let res = store
            .place_buckets(&PlaceBucketsQuery {
                place: pf,
                capabilities: vec![cpu.clone()],
                ratios: vec![],
                from: exp_from,
                to: exp_to,
                buckets: 289,
                after_device: None,
                caller: admin_all(),
                allowed_active_caps: None,
            })
            .await
            .unwrap();
        assert_eq!(nas_samples(&res), expected, "after undo {pf:?}");
    }

    drop(owner_sql);
    drop(store);
    db.drop_db().await;

    // 7. Bulk variant on fresh base: move devices 1 and 6 to Bedroom (1/4) and 3 to Home direct (1/NULL).
    let Some(db2) = TestDb::create("m0008_bulk").await else {
        return;
    };
    let (store2, _) = db2.connect_store().await;
    let owner_sql2 = db2.connect_owner().await;
    owner_sql2.batch_execute(BASE_SQL).await.unwrap();
    let bulk = store2
        .place_many_at(
            &owner,
            12,
            &[
                PlaceEntry {
                    device_id: DeviceId(6),
                    site_id: Some(SiteId(1)),
                    room_id: Some(RoomId(4)),
                },
                PlaceEntry {
                    device_id: DeviceId(3),
                    site_id: Some(SiteId(1)),
                    room_id: None,
                },
                PlaceEntry {
                    device_id: DeviceId(1),
                    site_id: Some(SiteId(1)),
                    room_id: Some(RoomId(4)),
                },
            ],
            PlacementClock::Fixed(FIXTURE_T),
        )
        .await
        .unwrap();
    assert_eq!(bulk.revision, 15);
    assert_eq!(bulk.id, 1);
    assert_eq!(
        bulk.moved.iter().map(|m| m.device_id).collect::<Vec<_>>(),
        vec![DeviceId(1), DeviceId(3), DeviceId(6)]
    );
    let recent = store2.location_audit(3).await.unwrap();
    assert_eq!(recent[0].revision, Some(15));
    assert_eq!(recent[1].revision, Some(14));
    assert_eq!(recent[2].revision, Some(13));
    assert!(recent.iter().all(|e| e.at == FIXTURE_T));

    // Repeating with revision 15 -> changed: false, revision stays 15.
    let repeat = store2
        .place_many_at(
            &owner,
            15,
            &[
                PlaceEntry {
                    device_id: DeviceId(6),
                    site_id: Some(SiteId(1)),
                    room_id: Some(RoomId(4)),
                },
                PlaceEntry {
                    device_id: DeviceId(3),
                    site_id: Some(SiteId(1)),
                    room_id: None,
                },
                PlaceEntry {
                    device_id: DeviceId(1),
                    site_id: Some(SiteId(1)),
                    room_id: Some(RoomId(4)),
                },
            ],
            PlacementClock::Fixed(FIXTURE_T),
        )
        .await
        .unwrap();
    assert!(!repeat.changed);
    assert_eq!(repeat.revision, 15);
    assert!(
        store2
            .check_placement_consistency()
            .await
            .unwrap()
            .is_empty()
    );

    drop(owner_sql2);
    drop(store2);
    db2.drop_db().await;
}

#[tokio::test]
async fn fixture_overlays_offline_nas_reader_hidden_and_same_name_audit() {
    let cpu = CapabilityId::extension("x.host.cpu-percent").unwrap();
    let page24_from: UnixMillis = 1_798_336_800_000;
    let page24_to: UnixMillis = 1_798_423_200_000;
    let moments24: Vec<UnixMillis> = (0..=24).rev().map(|k| FIXTURE_T - k * HOUR_MS).collect();
    let moments1h: Vec<UnixMillis> = (0..=12).rev().map(|k| FIXTURE_T - 5 * k * MIN_MS).collect();

    // 1. offline-nas
    let Some(db1) = TestDb::create("m0008_offnas").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let (store1, _) = db1.connect_store().await;
    let owner1 = db1.connect_owner().await;
    owner1.batch_execute(BASE_SQL).await.unwrap();
    owner1.batch_execute(OVERLAY_OFFLINE_NAS_SQL).await.unwrap();

    let b = store1
        .place_buckets(&PlaceBucketsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(2)),
            capabilities: vec![cpu.clone()],
            ratios: vec![],
            from: page24_from,
            to: page24_to,
            buckets: 24,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    let nas_b = b.devices.iter().find(|d| d.device == DeviceId(5)).unwrap();
    assert_eq!(nas_b.series[0].points.len(), 21);

    let p24 = store1
        .place_points(&PlacePointsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(2)),
            capabilities: vec![cpu.clone()],
            ratios: vec![],
            at: moments24,
            max_age_ms: 900_000,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    let fresh_24 = p24
        .moments
        .iter()
        .filter(|m| {
            let d = m.devices.iter().find(|d| d.device == DeviceId(5)).unwrap();
            d.readings[0].fresh
        })
        .count();
    assert_eq!(fresh_24, 22);
    // At k=0 (T), stale value is still returned with sample_at = T - 150 min and age_ms = 150 min.
    let nas_now = p24
        .moments
        .last()
        .unwrap()
        .devices
        .iter()
        .find(|d| d.device == DeviceId(5))
        .unwrap();
    assert_eq!(nas_now.readings[0].reason, PointReadingReason::Ok);
    assert!(!nas_now.readings[0].fresh);
    assert_eq!(nas_now.readings[0].value, Some(5.0));
    assert_eq!(
        nas_now.readings[0].sample_at,
        Some(FIXTURE_T - 150 * MIN_MS)
    );
    assert_eq!(nas_now.readings[0].age_ms, Some(150 * MIN_MS));

    let p1h = store1
        .place_points(&PlacePointsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(2)),
            capabilities: vec![cpu.clone()],
            ratios: vec![],
            at: moments1h,
            max_age_ms: 900_000,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    let fresh_1h = p1h
        .moments
        .iter()
        .filter(|m| {
            let d = m.devices.iter().find(|d| d.device == DeviceId(5)).unwrap();
            d.readings[0].fresh
        })
        .count();
    assert_eq!(fresh_1h, 0);

    drop(owner1);
    drop(store1);
    db1.drop_db().await;

    // 2. reader-hidden
    let Some(db2) = TestDb::create("m0008_reader").await else {
        return;
    };
    let (store2, _) = db2.connect_store().await;
    let owner2 = db2.connect_owner().await;
    owner2.batch_execute(BASE_SQL).await.unwrap();
    owner2
        .batch_execute(OVERLAY_READER_HIDDEN_SQL)
        .await
        .unwrap();

    let reader = PlacementCaller::Reader {
        visible_active_devices: (1..=7).map(DeviceId).collect(),
    };
    // Study (1/1) is empty -> hidden from reader -> NotFound.
    let hidden_err = store2
        .placement_spans(&PlacementsQuery {
            target: PlacementsTarget::Place(PlaceFilter::Room(SiteId(1), RoomId(1))),
            from: Some(FIXTURE_KNOWN_SINCE),
            to: Some(FIXTURE_T),
            now: FIXTURE_T,
            caller: reader.clone(),
        })
        .await;
    assert!(matches!(hidden_err, Err(LocationStoreError::NotFound(_))));

    // C1 on device 4 (Mac mini) as reader: Study visit [11:33, 18:00) is `unknown`, no revisions.
    let c1_r = store2
        .placement_spans(&PlacementsQuery {
            target: PlacementsTarget::Device(DeviceId(4)),
            from: Some(FIXTURE_KNOWN_SINCE),
            to: Some(FIXTURE_T),
            now: FIXTURE_T,
            caller: reader.clone(),
        })
        .await
        .unwrap();
    assert!(
        c1_r.spans
            .iter()
            .all(|s| s.from_revision.is_none() && s.to_revision.is_none())
    );
    assert!(c1_r.place.is_none());
    let study_from = FIXTURE_KNOWN_SINCE + 33 * MIN_MS;
    let study_to = FIXTURE_KNOWN_SINCE + 7 * HOUR_MS; // 26 Dec 18:00 SGT
    assert!(c1_r.spans.iter().any(|s| {
        s.kind == PlacementSpanKind::Unknown
            && s.site_id.is_none()
            && s.room_id.is_none()
            && s.from == study_from
            && s.to == Some(study_to)
    }));

    // C2 bucket mode on Studio as reader: Study visit appears in Mac mini's unknown[].
    let b_r = store2
        .place_buckets(&PlaceBucketsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(2)),
            capabilities: vec![cpu.clone()],
            ratios: vec![],
            from: FIXTURE_KNOWN_SINCE,
            to: FIXTURE_T,
            buckets: 48,
            after_device: None,
            caller: reader.clone(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    let mac_b = b_r
        .devices
        .iter()
        .find(|d| d.device == DeviceId(4))
        .unwrap();
    assert_eq!(mac_b.unknown.len(), 1);
    assert_eq!(mac_b.unknown[0].from, study_from);
    assert_eq!(mac_b.unknown[0].to, study_to);

    // C2 point mode on Studio as reader at 26 Dec 12:00 SGT (inside Study visit): inside=None, Unknown.
    let at_1200 = FIXTURE_KNOWN_SINCE + HOUR_MS;
    let p_r = store2
        .place_points(&PlacePointsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(2)),
            capabilities: vec![cpu.clone()],
            ratios: vec![],
            at: vec![at_1200],
            max_age_ms: 900_000,
            after_device: None,
            caller: reader,
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    let mac_p = p_r.moments[0]
        .devices
        .iter()
        .find(|d| d.device == DeviceId(4))
        .unwrap();
    assert_eq!(mac_p.inside, None);
    assert_eq!(mac_p.visit, None);
    assert_eq!(mac_p.readings[0].reason, PointReadingReason::Unknown);

    drop(owner2);
    drop(store2);
    db2.drop_db().await;

    // 3. same-name audit + C5 paging
    let Some(db3) = TestDb::create("m0008_audit").await else {
        return;
    };
    let (store3, _) = db3.connect_store().await;
    let owner3 = db3.connect_owner().await;
    owner3.batch_execute(BASE_SQL).await.unwrap();
    owner3.batch_execute(OVERLAY_SAME_NAME_SQL).await.unwrap();

    // Filter by Home > Studio (1/2) must NOT include any Office (site 2 / room 5) event or denials.
    let home_studio = store3
        .location_audit_filtered(&LocationAuditQuery {
            limit: 50,
            place: Some(PlaceFilter::Room(SiteId(1), RoomId(2))),
            before: None,
            after: Some(0),
        })
        .await
        .unwrap();
    assert!(!home_studio.events.is_empty());
    assert!(home_studio.events.iter().all(|e| e.outcome == "changed"));
    assert!(home_studio.events.iter().all(|e| {
        let touches_office = e
            .before
            .as_ref()
            .and_then(|s| s.site.as_ref())
            .is_some_and(|s| s.id == 2)
            || e.after
                .as_ref()
                .and_then(|s| s.site.as_ref())
                .is_some_and(|s| s.id == 2);
        !touches_office
    }));

    // Filter by Office > Music (2/5): survives rename from Studio -> Music, includes create + place + rename.
    let office_music = store3
        .location_audit_filtered(&LocationAuditQuery {
            limit: 50,
            place: Some(PlaceFilter::Room(SiteId(2), RoomId(5))),
            before: None,
            after: Some(0),
        })
        .await
        .unwrap();
    assert_eq!(office_music.events.len(), 3);

    // place=unassigned matches only placement events touching unassigned, never denials.
    let unass_audit = store3
        .location_audit_filtered(&LocationAuditQuery {
            limit: 50,
            place: Some(PlaceFilter::Unassigned),
            before: None,
            after: Some(0),
        })
        .await
        .unwrap();
    assert!(
        unass_audit
            .events
            .iter()
            .all(|e| e.outcome == "changed" && e.op == "place")
    );
    assert_eq!(unass_audit.events.len(), 7); // devs 1,2,4,5,6,7 + dev 3 in overlay

    // Exclusive paging with limit=4, after=0, walking next_before to the end without repeating any seq.
    let mut all_seqs = Vec::new();
    let mut before = None;
    loop {
        let page = store3
            .location_audit_filtered(&LocationAuditQuery {
                limit: 4,
                place: None,
                before,
                after: Some(0),
            })
            .await
            .unwrap();
        for ev in &page.events {
            all_seqs.push(ev.seq);
        }
        match page.next_before {
            Some(nb) => {
                assert_eq!(nb, page.events.last().unwrap().seq);
                before = Some(nb);
            }
            None => break,
        }
    }
    let unique: BTreeSet<i64> = all_seqs.iter().copied().collect();
    assert_eq!(all_seqs.len(), unique.len());
    assert_eq!(all_seqs.len(), 17); // 13 base + 4 overlay

    drop(owner3);
    drop(store3);
    db3.drop_db().await;
}

#[tokio::test]
async fn edge_cases_two_visits_ties_ratio_capacity_multi_endpoint_mixed_units_and_c3() {
    let Some(db) = TestDb::create("m0008_edge").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let (store, _) = db.connect_store().await;
    let owner_sql = db.connect_owner().await;

    // Seed 2 hosts (device 1 with CPU + disk + TWO climate endpoints in °C;
    // device 2 with climate endpoint in °F + disk with mismatched units)
    owner_sql
        .batch_execute(
            "BEGIN;
             SET LOCAL ROLE penatia_telemetry;
             SELECT telemetry.ensure_partition(DATE '2026-12-28');
             RESET ROLE;
             SET LOCAL ROLE penatia_app;
             INSERT INTO app.plugins (id, version, sha256, manifest)
             VALUES ('p1', '0.1.0', repeat('a', 64), '{}');
             INSERT INTO app.sites (id, name) OVERRIDING SYSTEM VALUE VALUES (1, 'Home');
             INSERT INTO app.rooms (id, site_id, name) OVERRIDING SYSTEM VALUE VALUES (1, 1, 'Lab'), (2, 1, 'Annex');
             INSERT INTO app.devices (id, plugin_id, key, name, lifecycle, created_at, site_id, room_id)
             OVERRIDING SYSTEM VALUE VALUES
                 (1, 'p1', 'd1', 'Host 1', 'ready', timestamptz '2026-12-20T00:00:00Z', 1, 1),
                 (2, 'p1', 'd2', 'Host 2', 'ready', timestamptz '2026-12-20T00:00:00Z', 1, 1),
                 (3, 'p1', 'd3', 'Silent Host', 'ready', timestamptz '2026-12-20T00:00:00Z', 1, 1);
             INSERT INTO app.endpoints (device_id, number, label) VALUES
                 (1, 1, 'Main'), (1, 2, 'Sensor B'), (2, 1, 'Main'), (3, 1, 'Main');
             INSERT INTO app.capabilities
                 (id, device_id, endpoint, cluster, attribute, extension, value_type, readable, unit, fidelity)
             OVERRIDING SYSTEM VALUE VALUES
                 (101, 1, 1, NULL, NULL, 'x.host.cpu-percent', 'float', true, '%', 'reported'),
                 (102, 1, 1, NULL, NULL, 'x.host.disk-used', 'int', true, 'B', 'reported'),
                 (103, 1, 1, NULL, NULL, 'x.host.disk-total', 'int', true, 'B', 'reported'),
                 (104, 1, 1, 1026, 0, NULL, 'float', true, '°C', 'reported'),
                 (105, 1, 2, 1026, 0, NULL, 'float', true, '°C', 'reported'),
                 (204, 2, 1, 1026, 0, NULL, 'float', true, '°F', 'reported'),
                 (202, 2, 1, NULL, NULL, 'x.host.disk-used', 'int', true, 'KB', 'reported'),
                 (203, 2, 1, NULL, NULL, 'x.host.disk-total', 'int', true, 'B', 'reported'),
                 (301, 3, 1, NULL, NULL, 'x.host.cpu-percent', 'float', true, '%', 'reported');
             UPDATE app.placement_history_start
             SET known_since = timestamptz '2026-12-26T00:00:00Z',
                 cutover_at = timestamptz '2026-12-26T00:00:00Z',
                 known_since_source = 'migration_record'
             WHERE id = true;
             -- Device 1 has TWO separate visits to Lab inside one 1-hour bucket [01:00Z, 02:00Z):
             -- Visit 1: [01:05Z, 01:20Z), out to Annex [01:20Z, 01:35Z), Visit 2: [01:35Z, NULL)
             INSERT INTO app.device_placements
                 (device_id, site_id, room_id, from_at, to_at, from_revision, to_revision, provenance)
             VALUES
                 (1, 1, 1, timestamptz '2026-12-28T01:05:00Z', timestamptz '2026-12-28T01:20:00Z', 1, 2, 'live'),
                 (1, 1, 2, timestamptz '2026-12-28T01:20:00Z', timestamptz '2026-12-28T01:35:00Z', 2, 3, 'live'),
                 (1, 1, 1, timestamptz '2026-12-28T01:35:00Z', NULL, 3, NULL, 'live'),
                 (2, 1, 1, timestamptz '2026-12-28T01:00:00Z', NULL, 4, NULL, 'live'),
                 (3, 1, 1, timestamptz '2026-12-28T01:00:00Z', NULL, 5, NULL, 'live');
             RESET ROLE;
             SET LOCAL ROLE penatia_telemetry;
             -- CPU for device 1:
             --   01:02Z = 99 (before visit 1 -> excluded)
             --   01:10Z = 40 (in visit 1)
             --   01:25Z = 88 (in Annex -> excluded from Lab!)
             --   01:40Z = 40 (in visit 2 -> ties 40, LATER timestamp must win peak_at!)
             -- Disk for device 1 (capacity doubles mid-bucket):
             --   01:10Z: used=90, total=100 -> ratio 0.90
             --   01:40Z: used=100, total=200 -> ratio 0.50
             --   01:45Z: used=50, total=0 -> zero denominator skipped!
             --   (max(used)/avg(total) would be 100/150 = 0.667, NOT 0.90!)
             -- Climate on two endpoints of device 1 and °F on device 2:
             --   01:10Z: d1 ep1 = 22.5 °C, d1 ep2 = 25.0 °C, d2 ep1 = 77.0 °F
             -- Disk on device 2 has mismatched units (KB vs B) -> skipped!
             INSERT INTO telemetry.telemetry (ts, device_id, metric_id, value) VALUES
                 (timestamptz '2026-12-28T01:02:00Z', 1, 101, 99.0),
                 (timestamptz '2026-12-28T01:10:00Z', 1, 101, 40.0),
                 (timestamptz '2026-12-28T01:25:00Z', 1, 101, 88.0),
                 (timestamptz '2026-12-28T01:40:00Z', 1, 101, 40.0),
                 (timestamptz '2026-12-28T01:10:00Z', 1, 102, 90.0),
                 (timestamptz '2026-12-28T01:10:00Z', 1, 103, 100.0),
                 (timestamptz '2026-12-28T01:40:00Z', 1, 102, 100.0),
                 (timestamptz '2026-12-28T01:40:00Z', 1, 103, 200.0),
                 (timestamptz '2026-12-28T01:45:00Z', 1, 102, 50.0),
                 (timestamptz '2026-12-28T01:45:00Z', 1, 103, 0.0),
                 (timestamptz '2026-12-28T01:10:00Z', 1, 104, 22.5),
                 (timestamptz '2026-12-28T01:10:00Z', 1, 105, 25.0),
                 (timestamptz '2026-12-28T01:10:00Z', 2, 204, 77.0),
                 (timestamptz '2026-12-28T01:10:00Z', 2, 202, 50.0),
                 (timestamptz '2026-12-28T01:10:00Z', 2, 203, 100.0);
             RESET ROLE;
             COMMIT;",
        )
        .await
        .unwrap();

    let h_from: UnixMillis = 1_798_419_600_000; // 2026-12-28T01:00:00Z
    let h_to: UnixMillis = h_from + HOUR_MS; // 2026-12-28T02:00:00Z
    let t_0110 = h_from + 10 * MIN_MS;
    let t_0136 = h_from + 36 * MIN_MS;
    let t_0140 = h_from + 40 * MIN_MS;

    let cpu = CapabilityId::extension("x.host.cpu-percent").unwrap();
    let temp = CapabilityId::matter(0x0402, 0x0000);
    let disk_ratio = RatioSpec {
        numerator: CapabilityId::extension("x.host.disk-used").unwrap(),
        denominator: CapabilityId::extension("x.host.disk-total").unwrap(),
    };

    // Bucket mode over [01:00Z, 02:00Z) in 1 bucket:
    let b = store
        .place_buckets(&PlaceBucketsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(1)),
            capabilities: vec![cpu.clone(), temp.clone()],
            ratios: vec![disk_ratio.clone()],
            from: h_from,
            to: h_to,
            buckets: 1,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();

    let d1 = b.devices.iter().find(|d| d.device == DeviceId(1)).unwrap();
    assert_eq!(d1.visits.len(), 2);
    // CPU: only 01:10 (40) and 01:40 (40) admitted -> n=2, avg=40, max=40, peak_at = 01:40 (later tie!)
    let d1_cpu = d1
        .series
        .iter()
        .find(|s| s.capability == "x.host.cpu-percent")
        .unwrap();
    assert_eq!(d1_cpu.samples, 2);
    assert_eq!(d1_cpu.points[0].n, 2);
    assert!((d1_cpu.points[0].max - 40.0).abs() < 1e-9);
    assert_eq!(d1_cpu.points[0].peak_at, t_0140);

    // Disk ratio: 0.90 at 01:10 and 0.50 at 01:40 (01:45 zero-den skipped!) -> max = 0.90, avg = 0.70!
    let d1_disk = d1
        .series
        .iter()
        .find(|s| s.kind == TelemetrySeriesKind::Ratio)
        .unwrap();
    assert_eq!(d1_disk.samples, 2);
    assert!((d1_disk.points[0].max - 0.90).abs() < 1e-9);
    assert!((d1_disk.points[0].avg - 0.70).abs() < 1e-9);
    assert_eq!(d1_disk.points[0].peak_at, t_0110);

    // Two climate endpoints on device 1 listed as TWO separate series (ep 1 and ep 2)!
    let d1_temps: Vec<_> = d1
        .series
        .iter()
        .filter(|s| s.capability == "0x0402/0x0000")
        .collect();
    assert_eq!(d1_temps.len(), 2);
    assert_eq!(d1_temps[0].endpoint, 1);
    assert_eq!(d1_temps[0].unit.as_deref(), Some("°C"));
    assert_eq!(d1_temps[1].endpoint, 2);
    assert_eq!(d1_temps[1].unit.as_deref(), Some("°C"));

    // Device 2: temperature returned in °F untouched (never converted); mismatched-unit disk ratio skipped!
    let d2 = b.devices.iter().find(|d| d.device == DeviceId(2)).unwrap();
    assert_eq!(d2.series.len(), 1);
    assert_eq!(d2.series[0].unit.as_deref(), Some("°F"));
    assert!((d2.series[0].points[0].avg - 77.0).abs() < 1e-9);

    // Point mode at 01:36Z (1 min after Visit 2 began at 01:35Z, BEFORE the 01:40Z sample!):
    // Must NOT return the 01:10Z sample from Visit 1 or the 01:25Z sample from Annex or the future 01:40Z sample!
    let p = store
        .place_points(&PlacePointsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(1)),
            capabilities: vec![cpu.clone(), temp.clone()],
            ratios: vec![],
            at: vec![t_0136],
            max_age_ms: 900_000,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    let d1_p = p.moments[0]
        .devices
        .iter()
        .find(|d| d.device == DeviceId(1))
        .unwrap();
    assert_eq!(d1_p.inside, Some(true));
    // CPU missing in Visit 2 at 01:36Z, and both climate endpoints missing in Visit 2!
    assert_eq!(d1_p.readings.len(), 3); // 1 cpu + 2 temp endpoints
    assert!(
        d1_p.readings
            .iter()
            .all(|r| r.reason == PointReadingReason::Missing)
    );
    // Silent Host (device 3) is inside with CPU capability and no reading -> Missing.
    let d3_p = p.moments[0]
        .devices
        .iter()
        .find(|d| d.device == DeviceId(3))
        .unwrap();
    assert_eq!(d3_p.readings[0].reason, PointReadingReason::Missing);

    // C3 device_measurement_stats counts ALL reported samples of device 1 regardless of placement (4 CPU samples).
    let stats = store
        .device_measurement_stats(DeviceId(1), &[SeriesId(101), SeriesId(104)], h_from, h_to)
        .await
        .unwrap();
    assert_eq!(stats[0].series, SeriesId(101));
    assert_eq!(stats[0].samples, 4);
    assert_eq!(stats[0].first_at, Some(h_from + 2 * MIN_MS));
    assert_eq!(stats[0].last_at, Some(t_0140));
    assert_eq!(stats[1].series, SeriesId(104));
    assert_eq!(stats[1].samples, 1);

    drop(owner_sql);
    drop(store);
    db.drop_db().await;
}

#[tokio::test]
async fn retired_device_with_audit_after_mismatch_records_audit_removal() {
    let Some(db) = TestDb::create("m0008_ret_mism").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    apply_migrations_through_0006(&db, true, Some("2026-12-26T03:00:00Z")).await;
    let owner = db.connect_owner().await;
    owner
        .batch_execute(PRE0008_MISMATCH_REMOVED_WITH_RETIRED_SQL)
        .await
        .unwrap();

    let (store, applied) = db.connect_store().await;
    assert_eq!(applied, migrations_after("0006_agent_updates.sql"));
    assert!(
        store
            .check_placement_consistency()
            .await
            .unwrap()
            .is_empty()
    );

    let app = db.connect_app().await;
    let expected_retired_at: UnixMillis = 1_798_264_800_000; // 2026-12-26T06:00:00Z
    let rem_row = app
        .query_one(
            "SELECT (extract(epoch FROM removed_at) * 1000)::bigint, provenance
             FROM app.device_removals WHERE device_id = 5",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(rem_row.get::<_, String>(1), "audit");
    assert_eq!(rem_row.get::<_, Option<i64>>(0), Some(expected_retired_at));

    // Reconciliation gap must end at removed_at (06:00Z), NOT at cutover.
    let unk_rows = app
        .query(
            "SELECT (extract(epoch FROM from_at) * 1000)::bigint,
                    (extract(epoch FROM to_at) * 1000)::bigint
             FROM app.placement_unknown WHERE device_id = 5 ORDER BY from_at",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(unk_rows.len(), 1);
    assert_eq!(unk_rows[0].get::<_, i64>(0), FIXTURE_KNOWN_SINCE);
    assert_eq!(unk_rows[0].get::<_, i64>(1), expected_retired_at);

    // C1 timeline ends at removed_at (06:00Z).
    let c1 = store
        .placement_spans(&PlacementsQuery {
            target: PlacementsTarget::Device(DeviceId(5)),
            from: Some(FIXTURE_KNOWN_SINCE),
            to: Some(expected_retired_at + 24 * HOUR_MS),
            now: expected_retired_at + 24 * HOUR_MS,
            caller: admin_all(),
        })
        .await
        .unwrap();
    assert_eq!(c1.spans.len(), 1);
    assert!(c1.spans[0].retired);
    assert_eq!(c1.spans[0].kind, PlacementSpanKind::Unknown);
    assert_eq!(c1.spans[0].from, FIXTURE_KNOWN_SINCE);
    assert_eq!(c1.spans[0].to, Some(expected_retired_at));

    drop(app);
    drop(owner);
    drop(store);
    db.drop_db().await;
}

/// Work PostgreSQL did on `telemetry.telemetry`, from its statistics counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TelemetryWork {
    idx_scans: i64,
    /// Index entries read, one per sample.
    idx_tuples: i64,
    /// Table rows visited because an index entry alone was not enough.
    heap_fetches: i64,
    seq_rows: i64,
}

impl TelemetryWork {
    async fn read(c: &tokio_postgres::Client) -> Self {
        c.batch_execute("SELECT pg_stat_force_next_flush(); SELECT pg_stat_clear_snapshot();")
            .await
            .unwrap();
        let row = c
            .query_one(
                "SELECT (SELECT COALESCE(sum(idx_scan), 0)::bigint
                         FROM pg_stat_user_indexes WHERE schemaname = 'telemetry'),
                        (SELECT COALESCE(sum(idx_tup_read), 0)::bigint
                         FROM pg_stat_user_indexes WHERE schemaname = 'telemetry'),
                        COALESCE(sum(idx_tup_fetch), 0)::bigint,
                        COALESCE(sum(seq_tup_read), 0)::bigint
                 FROM pg_stat_user_tables WHERE schemaname = 'telemetry'",
                &[],
            )
            .await
            .unwrap();
        Self {
            idx_scans: row.get(0),
            idx_tuples: row.get(1),
            heap_fetches: row.get(2),
            seq_rows: row.get(3),
        }
    }

    fn since(self, before: Self) -> Self {
        Self {
            idx_scans: self.idx_scans - before.idx_scans,
            idx_tuples: self.idx_tuples - before.idx_tuples,
            heap_fetches: self.heap_fetches - before.heap_fetches,
            seq_rows: self.seq_rows - before.seq_rows,
        }
    }
}

/// Seven days of host telemetry in one room, `hosts` hosts with five metrics each, one
/// sample every `cadence_s` seconds up to 2026-12-28T01:00:00Z, over 120 day partitions.
async fn seed_dense_hosts(owner: &tokio_postgres::Client, hosts: i32, cadence_s: i32) {
    owner
        .batch_execute(&format!(
            "BEGIN;
             SET LOCAL ROLE penatia_telemetry;
             SELECT telemetry.ensure_partition(d::date)
             FROM generate_series(DATE '2026-08-31', DATE '2026-12-28', interval '1 day') AS d;
             RESET ROLE;
             SET LOCAL ROLE penatia_app;
             INSERT INTO app.plugins (id, version, sha256, manifest)
             VALUES ('p1', '0.1.0', repeat('a', 64), '{{}}');
             INSERT INTO app.sites (id, name) OVERRIDING SYSTEM VALUE VALUES (1, 'Home');
             INSERT INTO app.rooms (id, site_id, name) OVERRIDING SYSTEM VALUE VALUES
                 (1, 1, 'Study'), (2, 1, 'Studio');
             UPDATE app.placement_history_start
             SET known_since = timestamptz '2026-08-30T00:00:00Z',
                 cutover_at = timestamptz '2026-08-30T00:00:00Z',
                 known_since_source = 'migration_record';
             INSERT INTO app.devices (id, plugin_id, key, name, lifecycle, created_at, site_id, room_id)
             OVERRIDING SYSTEM VALUE
             SELECT g, 'p1', 'h' || g, 'Host ' || g, 'ready', timestamptz '2026-08-30T00:00:00Z', 1, 2
             FROM generate_series(1, {hosts}) AS g;
             INSERT INTO app.endpoints (device_id, number, label)
             SELECT id, 1, 'Host' FROM app.devices;
             INSERT INTO app.capabilities
                 (id, device_id, endpoint, extension, value_type, readable, unit, fidelity)
             OVERRIDING SYSTEM VALUE
             SELECT g * 10 + c.ord, g, 1, c.ext, 'float', true, c.unit, 'reported'
             FROM generate_series(1, {hosts}) AS g
             CROSS JOIN (VALUES
                 (1, 'x.host.cpu-percent', '%'), (2, 'x.host.mem-percent', '%'),
                 (3, 'x.host.load-1m', NULL),
                 (4, 'x.host.disk-used', 'B'), (5, 'x.host.disk-total', 'B')
             ) AS c(ord, ext, unit);
             RESET ROLE;
             SET LOCAL ROLE penatia_telemetry;
             INSERT INTO telemetry.telemetry (ts, device_id, metric_id, value)
             SELECT timestamptz '2026-12-28T01:00:00Z' - s * interval '{cadence_s} seconds',
                    g,
                    g * 10 + c,
                    CASE c WHEN 4 THEN 60.0 + g + (s % 7) WHEN 5 THEN 100.0 + (s % 3)
                           ELSE (g * 10 + c + (s % 5))::float8 END
             FROM generate_series(0, 7 * 86400 / {cadence_s} - 1) AS s
             CROSS JOIN generate_series(1, {hosts}) AS g
             CROSS JOIN generate_series(1, 5) AS c;
             COMMIT;"
        ))
        .await
        .unwrap();
}

fn host_cap(name: &str) -> CapabilityId {
    CapabilityId::extension(&format!("x.host.{name}")).unwrap()
}

fn disk_ratio() -> RatioSpec {
    RatioSpec {
        numerator: host_cap("disk-used"),
        denominator: host_cap("disk-total"),
    }
}

fn studio_buckets(
    capabilities: Vec<CapabilityId>,
    ratios: Vec<RatioSpec>,
    from: UnixMillis,
    to: UnixMillis,
    buckets: u32,
) -> PlaceBucketsQuery {
    PlaceBucketsQuery {
        place: PlaceFilter::Room(SiteId(1), RoomId(2)),
        capabilities,
        ratios,
        from,
        to,
        buckets,
        after_device: None,
        caller: admin_all(),
        allowed_active_caps: None,
    }
}

/// Every point of `result` must equal a plain per-sample computation over the visits, with
/// the bucket index in integer milliseconds and the peak by sorting. Returns the points.
async fn assert_buckets_match_reference(
    owner: &tokio_postgres::Client,
    query: &PlaceBucketsQuery,
    result: &penatia_store::PlaceBucketsResult,
) -> usize {
    let mut checked = 0;
    for device in &result.devices {
        let from: Vec<i64> = device.visits.iter().map(|v| v.from).collect();
        let to: Vec<i64> = device
            .visits
            .iter()
            .map(|v| v.to.unwrap_or(query.to))
            .collect();
        for series in &device.series {
            let (num, den) = match series.capability.split_once(':') {
                Some((num, den)) => (num, Some(den)),
                None => (series.capability.as_str(), None),
            };
            let rows = owner
                .query(
                    "WITH v AS MATERIALIZED (
                         SELECT (extract(epoch FROM n.ts) * 1000)::bigint AS ms,
                                CASE WHEN $3::text IS NULL THEN n.value ELSE n.value / d.value END AS val
                         FROM telemetry.telemetry n
                         JOIN app.capabilities cn ON cn.id = n.metric_id AND cn.extension = $2
                         LEFT JOIN app.capabilities cd ON cd.device_id = $1 AND cd.extension = $3
                         LEFT JOIN telemetry.telemetry d
                             ON d.device_id = $1 AND d.metric_id = cd.id AND d.ts = n.ts AND d.value > 0
                         WHERE n.device_id = $1
                           AND n.ts >= to_timestamp($6::bigint / 1000.0) AND n.ts < to_timestamp($7::bigint / 1000.0)
                           AND ($3::text IS NULL OR d.value IS NOT NULL)
                     )
                     SELECT ((ms - $6) * $8::bigint / ($7::bigint - $6))::int4 AS idx,
                            avg(val), min(val), max(val), count(*),
                            (array_agg(ms ORDER BY val DESC, ms DESC))[1]
                     FROM v
                     WHERE EXISTS (SELECT 1 FROM unnest($4::int8[], $5::int8[]) AS w(f, t)
                                   WHERE ms >= w.f AND ms < w.t)
                     GROUP BY 1 ORDER BY 1",
                    &[
                        &device.device.0,
                        &num,
                        &den,
                        &from,
                        &to,
                        &query.from,
                        &query.to,
                        &i64::from(query.buckets),
                    ],
                )
                .await
                .unwrap();
            let label = format!("device {} {}", device.device.0, series.capability);
            assert_eq!(series.points.len(), rows.len(), "{label}");
            for (point, row) in series.points.iter().zip(&rows) {
                let at = format!("{label} bucket {}", point.index);
                assert_eq!(
                    i64::from(point.index),
                    i64::from(row.get::<_, i32>(0)),
                    "{at}"
                );
                let avg: f64 = row.get(1);
                assert!((point.avg - avg).abs() <= 1e-9 * avg.abs().max(1.0), "{at}");
                assert_eq!(point.min, row.get::<_, f64>(2), "{at}");
                assert_eq!(point.max, row.get::<_, f64>(3), "{at}");
                assert_eq!(point.n, row.get::<_, i64>(4), "{at}");
                assert_eq!(point.peak_at, row.get::<_, i64>(5), "{at}");
                checked += 1;
            }
            let samples: i64 = series.points.iter().map(|p| p.n).sum();
            assert_eq!(series.samples, samples, "{label}");
        }
    }
    checked
}

#[tokio::test]
async fn dense_bucket_windows_read_only_their_own_samples() {
    // Six hosts, five metrics, one sample every 6 seconds (docs/host-monitoring.md) for
    // seven days: 3,024,000 rows. Three capabilities and one ratio in 289 buckets, a stride
    // that is not a whole number of milliseconds.
    let Some(db) = TestDb::create("m0008_dense_buckets").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let (store, _) = db.connect_store().await;
    let owner = db.connect_owner().await;
    seed_dense_hosts(&owner, 6, 6).await;
    owner
        .batch_execute(
            "INSERT INTO app.device_placements
                 (device_id, site_id, room_id, from_at, from_revision, provenance)
             SELECT id, 1, 2, timestamptz '2026-08-31T00:00:00Z', id, 'live' FROM app.devices",
        )
        .await
        .unwrap();
    // As autovacuum does in production, see `point_mode_long_stay_stays_fast_and_exact`.
    owner
        .batch_execute("VACUUM (ANALYZE) telemetry.telemetry")
        .await
        .unwrap();
    drop(store);

    let to: UnixMillis = 1_798_419_606_000; // One tick after the last sample.
    for (window, days, limit) in [
        ("24h", 1, Duration::from_millis(1_500)),
        ("7d", 7, Duration::from_secs(3)),
    ] {
        let query = studio_buckets(
            vec![
                host_cap("cpu-percent"),
                host_cap("mem-percent"),
                host_cap("load-1m"),
            ],
            vec![disk_ratio()],
            to - days * 24 * HOUR_MS,
            to,
            289,
        );
        let before = TelemetryWork::read(&owner).await;
        let (store, _) = db.connect_store().await;
        let mut times = Vec::new();
        let mut last = None;
        for _ in 0..3 {
            let started = std::time::Instant::now();
            last = Some(store.place_buckets(&query).await.unwrap());
            times.push(started.elapsed());
        }
        // Dropping the pool makes its backends flush their statistics.
        drop(store);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let work = TelemetryWork::read(&owner).await.since(before);
        eprintln!("dense_buckets {window} 289 buckets: {times:?}, {work:?}");

        // Independent of machine load: exactly the samples of the requested series, three
        // capabilities and both sides of the ratio, answered from the index alone.
        let samples = days * 24 * 600;
        assert_eq!(work.idx_tuples, 3 * 6 * 5 * samples, "{window}: {work:?}");
        assert_eq!(work.seq_rows, 0, "{window}: {work:?}");
        assert_eq!(work.heap_fetches, 0, "{window}: {work:?}");
        // The best of three, so that a busy moment does not fail it and a slow query does.
        let best = times.iter().min().unwrap();
        assert!(*best < limit, "{window} took {times:?}, limit {limit:?}");

        let mut result = last.unwrap();
        assert_eq!(result.devices.len(), 6);
        for device in &result.devices {
            assert_eq!(device.series.len(), 4);
            assert!(device.series.iter().all(|s| s.samples == samples));
            assert!(device.series.iter().all(|s| s.last_at == Some(to - 6_000)));
        }
        // One host, because the reference is slow. The test below compares every shape.
        result.devices.truncate(1);
        let checked = assert_buckets_match_reference(&owner, &query, &result).await;
        assert_eq!(checked, 4 * 289);
    }

    drop(owner);
    db.drop_db().await;
}

#[tokio::test]
async fn buckets_match_a_reference_for_uneven_strides_shared_buckets_and_short_visits() {
    let Some(db) = TestDb::create("m0008_bucket_exact").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let (store, _) = db.connect_store().await;
    let owner = db.connect_owner().await;
    // One sample a minute: 10,080 per series, 252,000 rows.
    seed_dense_hosts(&owner, 5, 60).await;
    owner
        .batch_execute(
            "-- Host 1 stays. Host 2 leaves for five minutes, so that both visits share a
             -- bucket. Host 3 is there for one hour. Hosts 4 and 5 are never there.
             INSERT INTO app.device_placements
                 (device_id, site_id, room_id, from_at, to_at, from_revision, to_revision, provenance)
             VALUES
                 (1, 1, 2, '2026-08-31T00:00:00Z', NULL, 1, NULL, 'live'),
                 (2, 1, 2, '2026-08-31T00:00:00Z', '2026-12-25T10:03:00Z', 2, 6, 'live'),
                 (2, 1, 1, '2026-12-25T10:03:00Z', '2026-12-25T10:08:00Z', 6, 7, 'live'),
                 (2, 1, 2, '2026-12-25T10:08:00Z', NULL, 7, NULL, 'live'),
                 (3, 1, 1, '2026-08-31T00:00:00Z', '2026-12-24T12:00:00Z', 3, 8, 'live'),
                 (3, 1, 2, '2026-12-24T12:00:00Z', '2026-12-24T13:00:00Z', 8, 9, 'live'),
                 (3, 1, 1, '2026-12-24T13:00:00Z', NULL, 9, NULL, 'live'),
                 (4, 1, 1, '2026-08-31T00:00:00Z', NULL, 4, NULL, 'live'),
                 (5, 1, 1, '2026-08-31T00:00:00Z', NULL, 5, NULL, 'live');
             UPDATE app.devices SET room_id = 1 WHERE id >= 3;",
        )
        .await
        .unwrap();
    owner
        .batch_execute("VACUUM (ANALYZE) telemetry.telemetry")
        .await
        .unwrap();
    drop(store);

    let to: UnixMillis = 1_798_419_660_000;
    let from = to - 7 * 24 * HOUR_MS;
    // 604,800,000 ms divide evenly by 7 and 288, and by none of the others.
    for buckets in [1_u32, 7, 11, 288, 289, 499] {
        let query = studio_buckets(
            vec![host_cap("cpu-percent")],
            vec![disk_ratio()],
            from,
            to,
            buckets,
        );
        let before = TelemetryWork::read(&owner).await;
        let (store, _) = db.connect_store().await;
        let result = store.place_buckets(&query).await.unwrap();
        drop(store);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let work = TelemetryWork::read(&owner).await.since(before);

        let samples: Vec<(i64, i64)> = result
            .devices
            .iter()
            .map(|d| (d.device.0, d.series[0].samples))
            .collect();
        assert_eq!(samples, [(1, 10_080), (2, 10_075), (3, 60)], "{buckets}");
        // Host 3's hour costs an hour, not its week: the visits' samples and nothing else.
        assert_eq!(
            work.idx_tuples,
            3 * (10_080 + 10_075 + 60),
            "{buckets}: {work:?}"
        );
        assert_eq!(work.seq_rows, 0, "{buckets}: {work:?}");

        let checked = assert_buckets_match_reference(&owner, &query, &result).await;
        assert!(checked >= 2 * 3, "{buckets}: {checked}");
    }

    drop(owner);
    db.drop_db().await;
}

#[tokio::test]
async fn ratio_points_with_a_rare_denominator_do_not_scan_the_numerator() {
    // Disk-used every minute, disk-total only every third day, 25 hourly moments.
    let Some(db) = TestDb::create("m0008_rare_den").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let (store, _) = db.connect_store().await;
    let owner = db.connect_owner().await;
    seed_dense_hosts(&owner, 2, 60).await;
    owner
        .batch_execute(
            "INSERT INTO app.device_placements
                 (device_id, site_id, room_id, from_at, from_revision, provenance)
             SELECT id, 1, 2, timestamptz '2026-08-31T00:00:00Z', id, 'live' FROM app.devices;
             DELETE FROM telemetry.telemetry
             WHERE metric_id % 10 = 5
               AND ts NOT IN ('2026-12-22T00:00:00Z', '2026-12-25T00:00:00Z');
             UPDATE telemetry.telemetry SET value = 200.0 WHERE metric_id % 10 = 5;",
        )
        .await
        .unwrap();
    owner
        .batch_execute("VACUUM (ANALYZE) telemetry.telemetry")
        .await
        .unwrap();
    drop(store);

    let t_end: UnixMillis = 1_798_419_600_000;
    let pair_at: UnixMillis = 1_798_156_800_000; // 2026-12-25T00:00:00Z
    let query = PlacePointsQuery {
        place: PlaceFilter::Room(SiteId(1), RoomId(2)),
        capabilities: vec![],
        ratios: vec![disk_ratio()],
        at: (0..25).rev().map(|h| t_end - h * HOUR_MS).collect(),
        max_age_ms: 900_000,
        after_device: None,
        caller: admin_all(),
        allowed_active_caps: None,
    };
    for unpaired in [false, true] {
        if unpaired {
            // A newer disk-total between two disk-used samples pairs with nothing.
            owner
                .batch_execute(
                    "INSERT INTO telemetry.telemetry VALUES
                         ('2026-12-26T00:00:30Z', 1, 15, 200.0),
                         ('2026-12-26T00:00:30Z', 2, 25, 200.0)",
                )
                .await
                .unwrap();
        }
        let before = TelemetryWork::read(&owner).await;
        let (store, _) = db.connect_store().await;
        let result = store.place_points(&query).await.unwrap();
        drop(store);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let work = TelemetryWork::read(&owner).await.since(before);
        eprintln!("rare denominator, unpaired sample {unpaired}: {work:?}");

        for moment in &result.moments {
            assert_eq!(moment.devices.len(), 2);
            for (device, host_offset) in moment.devices.iter().zip([1.0, 2.0]) {
                let reading = &device.readings[0];
                assert_eq!(reading.sample_at, Some(pair_at), "{:?}", device.device);
                // 4,380 minutes before t_end, and 4,380 % 7 = 5.
                let expected = (60.0 + host_offset + 5.0) / 200.0;
                assert!((reading.value.unwrap() - expected).abs() < 1e-12);
            }
        }
        // A few seeks per moment. The three days before the moments hold 4,380 disk-used
        // samples per host. Only an unpaired disk-total may make those be joined.
        if !unpaired {
            assert!(work.idx_tuples < 500, "{work:?}");
        }
    }

    drop(owner);
    db.drop_db().await;
}

#[tokio::test]
async fn point_mode_long_stay_stays_fast_and_exact() {
    // Astra #8 & Fable R2-1: Dense real-world reporting cadence across 120 day partitions:
    //   - Hosts 1..=6: 5 metrics every 6 seconds over 7 days (3,024,000 rows, matching
    //     docs/host-monitoring.md:245)
    //   - Host 7 (remote): every 15 seconds over 7 days + orphan numerator at t_end,
    //     zero denominator at t_end - 15s, valid pair 0.55 at t_end - 30s, plus a ratio
    //     whose denominator has zero stored samples (absent-denominator edge case)
    //   - Host 8: stale 90 days ago (tests backward fallback)
    //   - Host 9: never reported (tests missing + empty fallback)
    // Verifies exact answers, bounded index scans & idx_tup_read, well-under-4s latency
    // for ratio probes, full point mode, and 7-day 25-bucket mode, plus EXPLAIN plans on
    // the actual production SQL. `dense_bucket_windows_read_only_their_own_samples` holds
    // the bucket speed limit.
    let Some(db) = TestDb::create("m0008_dense6s").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let (store, _) = db.connect_store().await;
    let owner = db.connect_owner().await;

    owner
        .batch_execute(
            "BEGIN;
             SET LOCAL ROLE penatia_telemetry;
             SELECT telemetry.ensure_partition(d::date)
             FROM generate_series(DATE '2026-08-31', DATE '2026-12-28', interval '1 day') AS d;
             RESET ROLE;
             SET LOCAL ROLE penatia_app;
             INSERT INTO app.plugins (id, version, sha256, manifest)
             VALUES ('p1', '0.1.0', repeat('a', 64), '{}');
             INSERT INTO app.sites (id, name) OVERRIDING SYSTEM VALUE VALUES (1, 'Home');
             INSERT INTO app.rooms (id, site_id, name) OVERRIDING SYSTEM VALUE VALUES (2, 1, 'Studio');
             UPDATE app.placement_history_start
             SET known_since = timestamptz '2026-08-30T00:00:00Z',
                 cutover_at = timestamptz '2026-08-30T00:00:00Z',
                 known_since_source = 'migration_record'
             WHERE id = true;
             INSERT INTO app.devices (id, plugin_id, key, name, lifecycle, created_at, site_id, room_id)
             OVERRIDING SYSTEM VALUE
             SELECT g, 'p1', 'h' || g, 'Host ' || g, 'ready', timestamptz '2026-08-30T00:00:00Z', 1, 2
             FROM generate_series(1, 9) AS g;
             INSERT INTO app.endpoints (device_id, number, label)
             SELECT g, 1, 'Host' FROM generate_series(1, 9) AS g;
             INSERT INTO app.capabilities
                 (id, device_id, endpoint, extension, value_type, readable, unit, fidelity)
             OVERRIDING SYSTEM VALUE
             SELECT g * 10 + c.ord, g, 1, c.ext, 'float', true, c.unit, 'reported'
             FROM generate_series(1, 9) AS g
             CROSS JOIN (VALUES
                 (1, 'x.host.cpu-percent', '%'),
                 (2, 'x.host.mem-percent', '%'),
                 (3, 'x.host.load-1m', NULL),
                 (4, 'x.host.disk-used', 'B'),
                 (5, 'x.host.disk-total', 'B')
             ) AS c(ord, ext, unit);
             -- Host 7 also declares an absent-denominator ratio pair (mem-used / mem-absent).
             INSERT INTO app.capabilities
                 (id, device_id, endpoint, extension, value_type, readable, unit, fidelity)
             OVERRIDING SYSTEM VALUE VALUES
                 (76, 7, 1, 'x.host.mem-used', 'float', true, 'B', 'reported'),
                 (77, 7, 1, 'x.host.mem-absent', 'float', true, 'B', 'reported');
             INSERT INTO app.device_placements
                 (device_id, site_id, room_id, from_at, to_at, from_revision, to_revision, provenance)
             SELECT g, 1, 2, timestamptz '2026-08-31T00:00:00Z', NULL, g, NULL, 'live'
             FROM generate_series(1, 9) AS g;
             RESET ROLE;
             SET LOCAL ROLE penatia_telemetry;
             -- Hosts 1..=6: 6-second cadence over 7 days ending 2026-12-28T01:00:00Z (3,024,000 rows).
             -- Values repeat every 5 ticks so ties occur in every bucket and latest tied peak wins.
             INSERT INTO telemetry.telemetry (ts, device_id, metric_id, value)
             SELECT timestamptz '2026-12-28T01:00:00Z' - (s * interval '6 seconds'),
                    g,
                    g * 10 + c.ord,
                    CASE c.ord
                        WHEN 4 THEN 60.0 + g
                        WHEN 5 THEN 100.0
                        ELSE (g * 10 + c.ord + (s % 5))::double precision
                    END
             FROM generate_series(1, 6) AS g
             CROSS JOIN generate_series(0, 7 * 24 * 600 - 1) AS s
             CROSS JOIN (VALUES (1), (2), (3), (4), (5)) AS c(ord);
             -- Host 7 (remote 15s cadence over 7 days, s = 2..40319 aligned, plus at s=2 -> 0.55,
             -- s=1 (t_end - 15s) -> zero denominator, s=0 (t_end) -> orphan numerator only).
             INSERT INTO telemetry.telemetry (ts, device_id, metric_id, value)
             SELECT timestamptz '2026-12-28T01:00:00Z' - (s * interval '15 seconds'),
                    7,
                    70 + c.ord,
                    CASE
                        WHEN c.ord = 4 AND s = 2 THEN 55.0
                        WHEN c.ord = 4 THEN 50.0
                        WHEN c.ord = 5 AND s = 1 THEN 0.0
                        WHEN c.ord = 5 THEN 100.0
                        ELSE (70 + c.ord)::double precision
                    END
             FROM generate_series(0, 7 * 24 * 240 - 1) AS s
             CROSS JOIN (VALUES (1), (2), (3), (4), (5)) AS c(ord)
             WHERE NOT (c.ord = 5 AND s = 0);
             -- Host 7 mem-used (numerator only, mem-absent has 0 rows).
             INSERT INTO telemetry.telemetry (ts, device_id, metric_id, value)
             SELECT timestamptz '2026-12-28T01:00:00Z' - (s * interval '15 seconds'),
                    7,
                    76,
                    42.0
             FROM generate_series(0, 240) AS s;
             -- Host 8: one stale sample 90 days before 2026-12-28T01:00:00Z (= 2026-09-29T01:00:00Z).
             INSERT INTO telemetry.telemetry (ts, device_id, metric_id, value)
             SELECT timestamptz '2026-09-29T01:00:00Z',
                    8,
                    80 + c.ord,
                    CASE c.ord
                        WHEN 4 THEN 77.0
                        WHEN 5 THEN 100.0
                        ELSE (80 + c.ord)::double precision
                    END
             FROM (VALUES (1), (2), (3), (4), (5)) AS c(ord);
             RESET ROLE;
             COMMIT;",
        )
        .await
        .unwrap();
    // In production autovacuum does this to every day partition as it fills (it runs again
    // after each 20% of inserts). It lets the index answer without visiting the rows.
    owner
        .batch_execute("VACUUM (ANALYZE) telemetry.telemetry")
        .await
        .unwrap();

    let t_end: UnixMillis = 1_798_419_600_000; // 2026-12-28T01:00:00Z
    let t_stale: UnixMillis = t_end - 90 * 24 * HOUR_MS; // 2026-09-29T01:00:00Z
    let moments: Vec<UnixMillis> = (0..=24).rev().map(|k| t_end - k * HOUR_MS).collect();
    let caps = vec![
        CapabilityId::extension("x.host.cpu-percent").unwrap(),
        CapabilityId::extension("x.host.mem-percent").unwrap(),
        CapabilityId::extension("x.host.load-1m").unwrap(),
        CapabilityId::extension("x.host.disk-used").unwrap(),
        CapabilityId::extension("x.host.disk-total").unwrap(),
    ];
    let disk_ratio = RatioSpec {
        numerator: CapabilityId::extension("x.host.disk-used").unwrap(),
        denominator: CapabilityId::extension("x.host.disk-total").unwrap(),
    };
    let absent_ratio = RatioSpec {
        numerator: CapabilityId::extension("x.host.mem-used").unwrap(),
        denominator: CapabilityId::extension("x.host.mem-absent").unwrap(),
    };

    let work_0 = TelemetryWork::read(&owner).await;

    // 1. Ratio-only point mode (9 hosts x 25 moments = 225 ratio probes, including dense 6s,
    //    15s remote with orphan+zero-den at tail, 90d stale, and empty).
    let ratio_started = std::time::Instant::now();
    let ratio_res = store
        .place_points(&PlacePointsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(2)),
            capabilities: vec![],
            ratios: vec![disk_ratio.clone()],
            at: moments.clone(),
            max_age_ms: 900_000,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    let ratio_elapsed = ratio_started.elapsed();
    assert_eq!(ratio_res.moments.len(), 25);
    let r_last = ratio_res.moments.last().unwrap();
    let r_h7 = r_last
        .devices
        .iter()
        .find(|d| d.device == DeviceId(7))
        .unwrap();
    assert_eq!(r_h7.readings[0].reason, PointReadingReason::Ok);
    assert!((r_h7.readings[0].value.unwrap() - 0.55).abs() < 1e-9);
    assert_eq!(r_h7.readings[0].sample_at, Some(t_end - 30_000));

    // 2. Full point mode (9 hosts x 5 caps + 2 ratios x 25 moments, including absent-den ratio).
    let pt_started = std::time::Instant::now();
    let res = store
        .place_points(&PlacePointsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(2)),
            capabilities: caps,
            ratios: vec![disk_ratio.clone(), absent_ratio],
            at: moments.clone(),
            max_age_ms: 900_000,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    let pt_elapsed = pt_started.elapsed();

    assert_eq!(res.moments.len(), 25);
    let last_m = res.moments.last().unwrap();
    let h1 = last_m
        .devices
        .iter()
        .find(|d| d.device == DeviceId(1))
        .unwrap();
    assert_eq!(h1.inside, Some(true));
    assert_eq!(h1.readings.len(), 7);
    assert_eq!(h1.readings[0].reason, PointReadingReason::Ok);
    assert_eq!(h1.readings[0].value, Some(11.0));
    assert_eq!(h1.readings[0].sample_at, Some(t_end));
    assert!(h1.readings[0].fresh);
    assert_eq!(h1.readings[5].kind, TelemetrySeriesKind::Ratio);
    assert_eq!(h1.readings[5].reason, PointReadingReason::Ok);
    assert!((h1.readings[5].value.unwrap() - 0.61).abs() < 1e-9);
    assert_eq!(h1.readings[5].sample_at, Some(t_end));
    assert_eq!(h1.readings[6].reason, PointReadingReason::Unsupported);

    // Host 7 at t_end: disk ratio skips orphan at t_end & zero-den at t_end - 15s -> 0.55 at t_end - 30s;
    // absent-den ratio returns Missing (never times out!).
    let h7 = last_m
        .devices
        .iter()
        .find(|d| d.device == DeviceId(7))
        .unwrap();
    assert_eq!(h7.readings[5].reason, PointReadingReason::Ok);
    assert!((h7.readings[5].value.unwrap() - 0.55).abs() < 1e-9);
    assert_eq!(h7.readings[5].sample_at, Some(t_end - 30_000));
    assert_eq!(h7.readings[6].reason, PointReadingReason::Missing);

    // Host 8 at every moment: stale 90-day-old reading + ratio 0.77 with fresh: false.
    for m in &res.moments {
        let h8 = m.devices.iter().find(|d| d.device == DeviceId(8)).unwrap();
        assert_eq!(h8.readings[0].reason, PointReadingReason::Ok);
        assert_eq!(h8.readings[0].value, Some(81.0));
        assert_eq!(h8.readings[0].sample_at, Some(t_stale));
        assert_eq!(h8.readings[0].age_ms, Some(m.at - t_stale));
        assert!(!h8.readings[0].fresh);
        assert_eq!(h8.readings[5].reason, PointReadingReason::Ok);
        assert!((h8.readings[5].value.unwrap() - 0.77).abs() < 1e-9);
        assert_eq!(h8.readings[5].sample_at, Some(t_stale));
        assert!(!h8.readings[5].fresh);
    }
    // Host 9 at every moment: Missing for every declared cap & disk ratio.
    for m in &res.moments {
        let h9 = m.devices.iter().find(|d| d.device == DeviceId(9)).unwrap();
        assert!(
            h9.readings[..6]
                .iter()
                .all(|r| r.reason == PointReadingReason::Missing)
        );
    }

    // Counters of the point requests. Dropping the store flushes its backends' statistics.
    drop(store);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let point_work = TelemetryWork::read(&owner).await.since(work_0);
    let (store, _) = db.connect_store().await;

    // 3. Bucket mode over ALL 7 dense days (25 buckets, ending 1 tick past t_end):
    //    604,800 capability rows (6s hosts) + 40,320 remote rows + 645,118 ratio pairs!
    let b_started = std::time::Instant::now();
    let b_res = store
        .place_buckets(&PlaceBucketsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(2)),
            capabilities: vec![CapabilityId::extension("x.host.cpu-percent").unwrap()],
            ratios: vec![disk_ratio],
            from: t_end - 7 * 24 * HOUR_MS,
            to: t_end + 6_000,
            buckets: 25,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    let b_elapsed = b_started.elapsed();

    assert_eq!(b_res.devices.len(), 9);
    let b_h1 = b_res
        .devices
        .iter()
        .find(|d| d.device == DeviceId(1))
        .unwrap();
    assert_eq!(b_h1.series.len(), 2);
    assert_eq!(b_h1.series[0].samples, 7 * 24 * 600);
    assert_eq!(b_h1.series[0].points.len(), 25);
    assert_eq!(b_h1.series[1].samples, 7 * 24 * 600);
    assert_eq!(b_h1.series[1].points.len(), 25);
    // Latest tied maximum in the last bucket of Host 1: cpu = 11 + (s % 5) reaches max 15
    // at s = 4 (t_end - 24s), latest equal max in bucket 24!
    let last_pt = b_h1.series[0].points.last().unwrap();
    assert_eq!(last_pt.max, 15.0);
    assert_eq!(last_pt.peak_at, t_end - 24_000);
    // Ratio on Host 1 is constant 0.61 -> latest equal max in bucket 24 is t_end itself!
    let last_rat_pt = b_h1.series[1].points.last().unwrap();
    assert!((last_rat_pt.max - 0.61).abs() < 1e-9);
    assert_eq!(last_rat_pt.peak_at, t_end);
    // Host 7 remote 15s cadence: 40,320 cpu samples, and 40,318 valid disk ratio pairs
    // (s=0 orphan and s=1 zero-den excluded!).
    let b_h7 = b_res
        .devices
        .iter()
        .find(|d| d.device == DeviceId(7))
        .unwrap();
    assert_eq!(b_h7.series[0].samples, 7 * 24 * 240);
    assert_eq!(b_h7.series[1].samples, 7 * 24 * 240 - 2);

    let (total_idx_scans, total_idx_tups) = (point_work.idx_scans, point_work.idx_tuples);
    eprintln!(
        "dense_6s_benchmark (3.22M rows, 120 day partitions): ratio_225_probes={ratio_elapsed:?}, point_full={pt_elapsed:?}, bucket_7d_25={b_elapsed:?}, idx_scans={total_idx_scans}, idx_tup_read={total_idx_tups}"
    );

    // Deterministic work bounds (Fable R2-1 & R2-4):
    // Old wide 48h ratio join read > 4,000,000 index tuples for 200 probes; two-LATERAL O(1)
    // seeks read O(probes) tuples (< 200,000 even across ratio-only + full + unaligned fallback).
    assert!(
        total_idx_scans > 0 && total_idx_scans < 20_000,
        "unexpected partition idx_scan count {total_idx_scans}"
    );
    assert!(
        total_idx_tups > 0 && total_idx_tups < 200_000,
        "ratio/point probes read too many index tuples ({total_idx_tups}); expected O(probes) index seeks"
    );
    // Budget assertions (Astra #8): every mode must stay well inside the 4 s HTTP timeout.
    assert!(
        ratio_elapsed < Duration::from_secs(4),
        "dense ratio probes took {ratio_elapsed:?}, expected < 4s"
    );
    assert!(
        pt_elapsed < Duration::from_secs(4),
        "dense point mode took {pt_elapsed:?}, expected < 4s"
    );
    assert!(
        b_elapsed < Duration::from_secs(4),
        "dense 7-day bucket mode took {b_elapsed:?}, expected < 4s"
    );

    // 4. Astra #8: Inspect EXPLAIN plans of the ACTUAL production SQL constants as penatia_app!
    let mut app_c = db.connect_app().await;
    let explain_tx = app_c.transaction().await.unwrap();
    explain_tx
        .batch_execute("SET LOCAL jit = off;")
        .await
        .unwrap();
    let probe_idx: Vec<i32> = vec![0, 1];
    let probe_dev: Vec<i64> = vec![1, 2];
    let probe_met: Vec<i64> = vec![11, 21];
    let probe_num: Vec<i64> = vec![14, 24];
    let probe_den: Vec<i64> = vec![15, 25];
    let t_48h_ago = std::time::UNIX_EPOCH + Duration::from_millis((t_end - 48 * HOUR_MS) as u64);
    let t_end_st = std::time::UNIX_EPOCH + Duration::from_millis(t_end as u64);
    let t_7d_ago = std::time::UNIX_EPOCH + Duration::from_millis((t_end - 7 * 24 * HOUR_MS) as u64);
    let t_end_plus = std::time::UNIX_EPOCH + Duration::from_millis((t_end + 6_000) as u64);

    // 4a. Production point-mode capability fast SQL plan: Index Only Scan + <= 4 day partitions.
    let cap_pt_plan: Vec<String> = explain_tx
        .query(
            &format!(
                "EXPLAIN (COSTS OFF) {}",
                penatia_store::locations::SQL_PLACE_POINTS_CAP_FAST
            ),
            &[
                &probe_idx,
                &probe_dev,
                &probe_met,
                &vec![t_48h_ago, t_48h_ago],
                &vec![t_end_st, t_end_st],
                &t_48h_ago,
                &t_end_st,
            ],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.get(0))
        .collect();
    let cap_pt_text = cap_pt_plan.join("\n");
    let cap_pt_parts = cap_pt_plan
        .iter()
        .filter(|l| l.contains("telemetry_2026"))
        .count();
    assert!(
        cap_pt_text.contains("Index Only Scan"),
        "expected Index Only Scan in point cap plan:\n{cap_pt_text}"
    );
    assert!(
        (1..=4).contains(&cap_pt_parts),
        "expected 1..=4 day partitions in 48h point cap plan, got {cap_pt_parts}:\n{cap_pt_text}"
    );

    // 4b. Production point-mode ratio fast SQL plan: two Index Only Scans + <= 8 day partition refs,
    //     ZERO Hash Join / Sort!
    let rat_pt_plan: Vec<String> = explain_tx
        .query(
            &format!(
                "EXPLAIN (COSTS OFF) {}",
                penatia_store::locations::SQL_PLACE_POINTS_RATIO_FAST
            ),
            &[
                &probe_idx,
                &probe_dev,
                &probe_num,
                &probe_den,
                &vec![t_48h_ago, t_48h_ago],
                &vec![t_end_st, t_end_st],
                &t_48h_ago,
                &t_end_st,
            ],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.get(0))
        .collect();
    let rat_pt_text = rat_pt_plan.join("\n");
    assert!(
        rat_pt_text.contains("Index Only Scan Backward") && !rat_pt_text.contains("Hash Join"),
        "expected index-seek ratio point plan with no Hash Join:\n{rat_pt_text}"
    );
    let rat_pt_parts = rat_pt_plan
        .iter()
        .filter(|l| l.contains("telemetry_2026"))
        .count();
    assert!(
        (2..=8).contains(&rat_pt_parts),
        "expected 2..=8 day partition refs in 48h two-LATERAL ratio plan, got {rat_pt_parts}:\n{rat_pt_text}"
    );

    // 4c. The production bucket statement under the production planner settings: whole
    //     visits are handed to parallel workers, and nothing is sorted.
    explain_tx
        .batch_execute(penatia_store::locations::SQL_PLACE_BUCKETS_SETTINGS)
        .await
        .unwrap();
    let bucket_plan = explain_tx
        .query(
            &format!(
                "EXPLAIN (COSTS OFF) {}",
                penatia_store::locations::SQL_PLACE_BUCKETS.as_str()
            ),
            &[
                &probe_dev,
                &probe_num,
                &vec![None, Some(25_i64)],
                &vec![t_7d_ago, t_7d_ago],
                &vec![t_end_plus, t_end_plus],
                &vec![t_7d_ago],
            ],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.get::<_, String>(0))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        bucket_plan.contains("Parallel Append")
            && bucket_plan.contains("Function Scan on place_series_buckets")
            && !bucket_plan.contains("Sort"),
        "expected visits spread over parallel workers:\n{bucket_plan}"
    );

    explain_tx.rollback().await.unwrap();
    drop(app_c);
    drop(owner);
    db.drop_db().await;
}

#[tokio::test]
async fn point_mode_distinct_visits_48h_boundary_chunk_doubling_and_batch_cursor() {
    // Covers:
    // 1. Astra Minor #2: Point-mode moments across two distinct visits AND straddling the
    //    exact 48-hour fast-pass boundary for BOTH capabilities and ratios (no cross-visit
    //    bleeding; exact Stage 1 vs Stage 2 fallback handoff).
    // 2. Fable R2-2: Sparse series with 32 moments 3 days apart over a 120-day stay stays
    //    chunked via exponential chunk doubling instead of re-scanning all 120 partitions
    //    after every partial hit.
    // 3. Astra #8: Bounded candidate-batch history loading on `unassigned` across > 128
    //    devices, with a last page that needs a second candidate batch.
    let Some(db) = TestDb::create("m0008_vis48_chunk").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let (store, _) = db.connect_store().await;
    let owner = db.connect_owner().await;

    owner
        .batch_execute(
            "BEGIN;
             SET LOCAL ROLE penatia_telemetry;
             SELECT telemetry.ensure_partition(d::date)
             FROM generate_series(DATE '2026-08-31', DATE '2026-12-28', interval '1 day') AS d;
             RESET ROLE;
             SET LOCAL ROLE penatia_app;
             INSERT INTO app.plugins (id, version, sha256, manifest)
             VALUES ('p1', '0.1.0', repeat('a', 64), '{}');
             INSERT INTO app.sites (id, name) OVERRIDING SYSTEM VALUE VALUES (1, 'Home');
             INSERT INTO app.rooms (id, site_id, name) OVERRIDING SYSTEM VALUE VALUES
                 (1, 1, 'Study'),
                 (2, 1, 'Studio');
             UPDATE app.placement_history_start
             SET known_since = timestamptz '2026-08-30T00:00:00Z',
                 cutover_at = timestamptz '2026-08-30T00:00:00Z',
                 known_since_source = 'migration_record'
             WHERE id = true;
             INSERT INTO app.devices (id, plugin_id, key, name, lifecycle, created_at, site_id, room_id)
             OVERRIDING SYSTEM VALUE VALUES
                 (1, 'p1', 'd1', 'Two Visits', 'ready', timestamptz '2026-08-30T00:00:00Z', 1, 2),
                 (2, 'p1', 'd2', 'Sparse 120d', 'ready', timestamptz '2026-08-30T00:00:00Z', 1, 2);
             INSERT INTO app.devices (id, plugin_id, key, name, lifecycle, created_at, site_id, room_id)
             OVERRIDING SYSTEM VALUE
             SELECT g, 'p1', 'u' || g, 'Unassigned ' || g, 'ready', timestamptz '2026-12-20T00:00:00Z', NULL, NULL
             FROM generate_series(10, 144) AS g;
             -- 200 devices that always were in Study, then ten more unassigned ones: no
             -- request can fill its last page from one batch of 128 candidates.
             INSERT INTO app.devices (id, plugin_id, key, name, lifecycle, created_at, site_id, room_id)
             OVERRIDING SYSTEM VALUE
             SELECT g, 'p1', 'a' || g, 'Assigned ' || g, 'ready', timestamptz '2026-12-20T00:00:00Z', 1, 1
             FROM generate_series(145, 344) AS g;
             INSERT INTO app.device_placements
                 (device_id, site_id, room_id, from_at, from_revision, provenance)
             SELECT g, 1, 1, timestamptz '2026-12-20T00:00:00Z', g, 'live'
             FROM generate_series(145, 344) AS g;
             INSERT INTO app.devices (id, plugin_id, key, name, lifecycle, created_at, site_id, room_id)
             OVERRIDING SYSTEM VALUE
             SELECT g, 'p1', 'u' || g, 'Unassigned ' || g, 'ready', timestamptz '2026-12-20T00:00:00Z', NULL, NULL
             FROM generate_series(345, 354) AS g;
             INSERT INTO app.endpoints (device_id, number, label)
             SELECT id, 1, 'Main' FROM app.devices;
             INSERT INTO app.capabilities
                 (id, device_id, endpoint, extension, value_type, readable, unit, fidelity)
             OVERRIDING SYSTEM VALUE VALUES
                 (11, 1, 1, 'x.host.cpu-percent', 'float', true, '%', 'reported'),
                 (14, 1, 1, 'x.host.disk-used', 'float', true, 'B', 'reported'),
                 (15, 1, 1, 'x.host.disk-total', 'float', true, 'B', 'reported'),
                 (21, 2, 1, 'x.host.cpu-percent', 'float', true, '%', 'reported'),
                 (24, 2, 1, 'x.host.disk-used', 'float', true, 'B', 'reported'),
                 (25, 2, 1, 'x.host.disk-total', 'float', true, 'B', 'reported');
             INSERT INTO app.device_placements
                 (device_id, site_id, room_id, from_at, to_at, from_revision, to_revision, provenance)
             VALUES
                 (1, 1, 2, timestamptz '2026-11-10T00:00:00Z', timestamptz '2026-11-20T00:00:00Z', 1, 2, 'live'),
                 (1, 1, 1, timestamptz '2026-11-20T00:00:00Z', timestamptz '2026-12-24T00:00:00Z', 2, 3, 'live'),
                 (1, 1, 2, timestamptz '2026-12-24T00:00:00Z', NULL, 3, NULL, 'live'),
                 (2, 1, 2, timestamptz '2026-08-31T00:00:00Z', NULL, 4, NULL, 'live');
             RESET ROLE;
             SET LOCAL ROLE penatia_telemetry;
             INSERT INTO telemetry.telemetry (ts, device_id, metric_id, value) VALUES
                 (timestamptz '2026-11-11T00:00:00Z', 1, 11, 11.0),
                 (timestamptz '2026-11-11T00:00:00Z', 1, 14, 11.0),
                 (timestamptz '2026-11-11T00:00:00Z', 1, 15, 100.0),
                 (timestamptz '2026-12-23T12:00:00Z', 1, 11, 99.0),
                 (timestamptz '2026-12-23T12:00:00Z', 1, 14, 99.0),
                 (timestamptz '2026-12-23T12:00:00Z', 1, 15, 100.0),
                 (timestamptz '2026-12-25T00:00:00Z', 1, 11, 25.0),
                 (timestamptz '2026-12-25T00:00:00Z', 1, 14, 25.0),
                 (timestamptz '2026-12-25T00:00:00Z', 1, 15, 100.0);
             INSERT INTO telemetry.telemetry (ts, device_id, metric_id, value)
             SELECT timestamptz '2026-12-28T00:00:00Z' - (k * interval '3 days'),
                    2,
                    m.mid,
                    CASE m.mid WHEN 25 THEN 100.0 ELSE (10.0 + k)::double precision END
             FROM generate_series(1, 32) AS k
             CROSS JOIN (VALUES (21), (24), (25)) AS m(mid);
             RESET ROLE;
             COMMIT;
             ANALYZE telemetry.telemetry;",
        )
        .await
        .unwrap();

    let cpu = CapabilityId::extension("x.host.cpu-percent").unwrap();
    let disk_ratio = RatioSpec {
        numerator: CapabilityId::extension("x.host.disk-used").unwrap(),
        denominator: CapabilityId::extension("x.host.disk-total").unwrap(),
    };

    // 1. Device 1 across distinct visits + straddling 48h boundary:
    //    m0: 2026-11-15T00:00Z (Visit 1, 4d after 11-11 sample -> Stage 2 fallback -> 11.0 / 0.11)
    //    m1: 2026-12-24T12:00Z (Visit 2, before 12-25 sample -> Missing! Away 99.0 must NOT bleed!)
    //    m2: 2026-12-26T23:59Z (Visit 2, 47h59m after 12-25 sample -> Stage 1 hit -> 25.0 / 0.25)
    //    m3: 2026-12-27T00:01Z (Visit 2, 48h01m after 12-25 sample -> Stage 2 fallback -> 25.0 / 0.25)
    let m0: UnixMillis = 1_794_700_800_000; // 2026-11-15T00:00:00Z
    let m1: UnixMillis = 1_798_113_600_000; // 2026-12-24T12:00:00Z
    let m2: UnixMillis = 1_798_329_540_000; // 2026-12-26T23:59:00Z
    let m3: UnixMillis = 1_798_329_660_000; // 2026-12-27T00:01:00Z
    let t_v1_sample: UnixMillis = 1_794_355_200_000; // 2026-11-11T00:00:00Z
    let t_v2_sample: UnixMillis = 1_798_156_800_000; // 2026-12-25T00:00:00Z

    let res = store
        .place_points(&PlacePointsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(2)),
            capabilities: vec![cpu.clone()],
            ratios: vec![disk_ratio.clone()],
            at: vec![m0, m1, m2, m3],
            max_age_ms: 900_000,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    let d1_at = |mi: usize| {
        res.moments[mi]
            .devices
            .iter()
            .find(|d| d.device == DeviceId(1))
            .unwrap()
    };
    assert_eq!(d1_at(0).readings[0].value, Some(11.0));
    assert_eq!(d1_at(0).readings[0].sample_at, Some(t_v1_sample));
    assert!((d1_at(0).readings[1].value.unwrap() - 0.11).abs() < 1e-9);
    assert_eq!(d1_at(0).readings[1].sample_at, Some(t_v1_sample));
    assert_eq!(d1_at(1).readings[0].reason, PointReadingReason::Missing);
    assert_eq!(d1_at(1).readings[1].reason, PointReadingReason::Missing);
    assert_eq!(d1_at(2).readings[0].value, Some(25.0));
    assert_eq!(d1_at(2).readings[0].sample_at, Some(t_v2_sample));
    assert!((d1_at(2).readings[1].value.unwrap() - 0.25).abs() < 1e-9);
    assert_eq!(d1_at(3).readings[0].value, Some(25.0));
    assert_eq!(d1_at(3).readings[0].sample_at, Some(t_v2_sample));
    assert!((d1_at(3).readings[1].value.unwrap() - 0.25).abs() < 1e-9);

    // 2. Fable R2-2: 32 moments spaced 3 days apart on Device 2 over 120-day stay.
    //    Each moment sits 2d 18h (> 48h) after sample k (at t_base - k*3d) and 6h before
    //    sample k-1, so EVERY moment misses Stage 1 and enters Stage 2 fallback.
    //    With chunk doubling (resetting to 14d after each hit rather than scanning the
    //    entire remaining stay), total partition index scans stay tightly bounded!
    let t_base: UnixMillis = 1_798_416_000_000; // 2026-12-28T00:00:00Z
    let sparse_moments: Vec<UnixMillis> = (1..=32)
        .rev()
        .map(|k| t_base - (k - 1) * 3 * 24 * HOUR_MS - 6 * HOUR_MS)
        .collect();
    let res_sparse = store
        .place_points(&PlacePointsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(2)),
            capabilities: vec![cpu.clone()],
            ratios: vec![disk_ratio],
            at: sparse_moments,
            max_age_ms: 900_000,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    for (idx, m) in res_sparse.moments.iter().enumerate() {
        let k = (32 - idx) as f64;
        let d2 = m.devices.iter().find(|d| d.device == DeviceId(2)).unwrap();
        assert_eq!(d2.readings[0].reason, PointReadingReason::Ok);
        assert_eq!(d2.readings[0].value, Some(10.0 + k));
        assert_eq!(d2.readings[1].reason, PointReadingReason::Ok);
        assert!((d2.readings[1].value.unwrap() - (10.0 + k) / 100.0).abs() < 1e-9);
    }

    // 3. Astra #8: Bounded candidate-batch pagination on `unassigned` across 145 devices.
    //    Page 1 -> 10..=73, page 2 -> 74..=137, page 3 -> 138..=144 and, past the 200
    //    assigned devices 145..=344 (more than one candidate batch), 345..=354 (next=None).
    let unassigned: Vec<i64> = (10..=144).chain(345..=354).collect();
    let mut seen_bucket_ids = Vec::new();
    let mut cursor = None;
    let mut pages = 0;
    loop {
        let page = store
            .place_buckets(&PlaceBucketsQuery {
                place: PlaceFilter::Unassigned,
                capabilities: vec![cpu.clone()],
                ratios: vec![],
                from: t_base - HOUR_MS,
                to: t_base + HOUR_MS,
                buckets: 2,
                after_device: cursor,
                caller: admin_all(),
                allowed_active_caps: None,
            })
            .await
            .unwrap();
        seen_bucket_ids.extend(page.devices.iter().map(|d| d.device.0));
        pages += 1;
        cursor = page.next_after_device;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(seen_bucket_ids, unassigned);

    let mut seen_point_ids = Vec::new();
    let mut p_cursor = None;
    let mut p_pages = 0;
    loop {
        let page = store
            .place_points(&PlacePointsQuery {
                place: PlaceFilter::Unassigned,
                capabilities: vec![cpu.clone()],
                ratios: vec![],
                at: vec![t_base],
                max_age_ms: 900_000,
                after_device: p_cursor,
                caller: admin_all(),
                allowed_active_caps: None,
            })
            .await
            .unwrap();
        seen_point_ids.extend(page.moments[0].devices.iter().map(|d| d.device.0));
        p_pages += 1;
        p_cursor = page.next_after_device;
        if p_cursor.is_none() {
            break;
        }
    }
    assert_eq!(p_pages, 3);
    assert_eq!(seen_point_ids, unassigned);

    drop(owner);
    drop(store);
    db.drop_db().await;
}

#[tokio::test]
async fn retired_placed_device_after_0008_c1_c2_and_place_many() {
    let Some(db) = TestDb::create("m0008_ret_prod").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let (store, _) = db.connect_store().await;
    let owner_sql = db.connect_owner().await;

    seed_plugin(&store, "host-ret").await;
    seed_plugin(&store, "host-act").await;
    store
        .save_device(&sample_device(
            1,
            "host-ret",
            "Retired Sensor",
            Lifecycle::Ready,
        ))
        .await
        .unwrap();
    store
        .save_device(&sample_device(
            2,
            "host-act",
            "Active Sensor",
            Lifecycle::Ready,
        ))
        .await
        .unwrap();

    let owner = Principal::User(1);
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
    let r1 = store
        .apply_location_change(
            &owner,
            s1.revision,
            &LocationChange::CreateRoom {
                site_id: SiteId(s1.id),
                name: "Study".into(),
            },
        )
        .await
        .unwrap();
    // Place both devices in Study via wall clock.
    let placed = store
        .place_many(
            &owner,
            r1.revision,
            &[
                PlaceEntry {
                    device_id: DeviceId(1),
                    site_id: Some(SiteId(s1.id)),
                    room_id: Some(RoomId(r1.id)),
                },
                PlaceEntry {
                    device_id: DeviceId(2),
                    site_id: Some(SiteId(s1.id)),
                    room_id: Some(RoomId(r1.id)),
                },
            ],
        )
        .await
        .unwrap();
    let place_at = placed.effective_at.unwrap();

    // Seed a temperature reading for device 1 at place_at + 10ms, then wait 30ms and retire
    // device 1 via PRODUCTION `Store::retire`!
    let sample_ts = place_at + 10;
    tokio::time::sleep(Duration::from_millis(40)).await;

    let p1 = Pairing {
        enrollment: "a".repeat(32),
        instance: "host-ret".into(),
        name: "Retired Sensor".into(),
        credential: Some("b".repeat(64)),
        delivery: None,
        release: None,
    };
    store.approve(&p1).await.unwrap();
    store.retire(&p1, &"c".repeat(64), &owner).await.unwrap();
    assert!(
        store
            .check_placement_consistency()
            .await
            .unwrap()
            .is_empty()
    );

    let app = db.connect_app().await;
    let (removed_at, prov): (Option<i64>, String) = {
        let r = app
            .query_one(
                "SELECT (extract(epoch FROM removed_at) * 1000)::bigint, provenance
                 FROM app.device_removals WHERE device_id = 1",
                &[],
            )
            .await
            .unwrap();
        (r.get(0), r.get(1))
    };
    let removed_at = removed_at.expect("recorded removed_at");
    assert_eq!(prov, "recorded");
    assert!(removed_at > sample_ts);

    // Seed one sample inside the stay (sample_ts) and one after retirement (removed_at + 5000).
    owner_sql
        .execute(
            "SELECT telemetry.ensure_partition((timestamptz 'epoch' + ($1::bigint * interval '1 millisecond'))::date)",
            &[&sample_ts],
        )
        .await
        .unwrap();
    owner_sql
        .execute(
            "SELECT telemetry.ensure_partition((timestamptz 'epoch' + ($1::bigint * interval '1 millisecond'))::date)",
            &[&(removed_at + 5_000)],
        )
        .await
        .unwrap();
    owner_sql
        .execute(
            "INSERT INTO telemetry.telemetry (ts, device_id, metric_id, value) VALUES
                 (timestamptz 'epoch' + ($1::bigint * interval '1 millisecond'), 1, 11, 23.5),
                 (timestamptz 'epoch' + ($2::bigint * interval '1 millisecond'), 1, 11, 99.9)",
            &[&sample_ts, &(removed_at + 5_000)],
        )
        .await
        .unwrap();

    // 1. C1 on retired device 1 (Admin): closed Study visit [place_at, removed_at), retired: true.
    let c1 = store
        .placement_spans(&PlacementsQuery {
            target: PlacementsTarget::Device(DeviceId(1)),
            from: Some(place_at),
            to: Some(removed_at + 60_000),
            now: removed_at + 60_000,
            caller: admin_all(),
        })
        .await
        .unwrap();
    assert_eq!(c1.spans.len(), 1);
    assert!(c1.spans[0].retired);
    assert_eq!(c1.spans[0].kind, PlacementSpanKind::Placed);
    assert_eq!(c1.spans[0].from, place_at);
    assert_eq!(c1.spans[0].to, Some(removed_at));

    // 2. C2 bucket mode (Admin): retired device 1 present with retired: true, current: false,
    //    only the in-stay 23.5 sample counted (post-retirement 99.9 excluded).
    let temp = CapabilityId::matter(0x0402, 0x0000);
    let b_admin = store
        .place_buckets(&PlaceBucketsQuery {
            place: PlaceFilter::Room(SiteId(s1.id), RoomId(r1.id)),
            capabilities: vec![temp.clone()],
            ratios: vec![],
            from: place_at - 1_000,
            to: removed_at + 10_000,
            buckets: 1,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    let d1_b = b_admin
        .devices
        .iter()
        .find(|d| d.device == DeviceId(1))
        .expect("Admin sees retired device 1 in C2 buckets");
    assert!(d1_b.retired);
    assert!(!d1_b.current);
    assert_eq!(d1_b.series.len(), 1);
    assert_eq!(d1_b.series[0].samples, 1);
    assert!((d1_b.series[0].points[0].avg - 23.5).abs() < 1e-9);

    // 3. C2 point mode (Admin): inside at sample_ts -> value 23.5, retired: true;
    //    after removed_at -> inside: Some(false), reason: Outside.
    let p_admin = store
        .place_points(&PlacePointsQuery {
            place: PlaceFilter::Room(SiteId(s1.id), RoomId(r1.id)),
            capabilities: vec![temp.clone()],
            ratios: vec![],
            at: vec![sample_ts, removed_at + 5_000],
            max_age_ms: 900_000,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    let d1_m0 = p_admin.moments[0]
        .devices
        .iter()
        .find(|d| d.device == DeviceId(1))
        .unwrap();
    assert!(d1_m0.retired);
    assert_eq!(d1_m0.inside, Some(true));
    assert_eq!(d1_m0.readings[0].reason, PointReadingReason::Ok);
    assert_eq!(d1_m0.readings[0].value, Some(23.5));

    let d1_m1 = p_admin.moments[1]
        .devices
        .iter()
        .find(|d| d.device == DeviceId(1))
        .unwrap();
    assert!(d1_m1.retired);
    assert_eq!(d1_m1.inside, Some(false));
    assert_eq!(d1_m1.readings[0].reason, PointReadingReason::Outside);

    // 4. C2 Reader omits retired device 1 in both bucket and point modes.
    let reader = PlacementCaller::Reader {
        visible_active_devices: [DeviceId(2)].into_iter().collect(),
    };
    let b_reader = store
        .place_buckets(&PlaceBucketsQuery {
            place: PlaceFilter::Room(SiteId(s1.id), RoomId(r1.id)),
            capabilities: vec![temp.clone()],
            ratios: vec![],
            from: place_at - 1_000,
            to: removed_at + 10_000,
            buckets: 1,
            after_device: None,
            caller: reader.clone(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    assert!(b_reader.devices.iter().all(|d| d.device != DeviceId(1)));
    let p_reader = store
        .place_points(&PlacePointsQuery {
            place: PlaceFilter::Room(SiteId(s1.id), RoomId(r1.id)),
            capabilities: vec![temp],
            ratios: vec![],
            at: vec![sample_ts],
            max_age_ms: 900_000,
            after_device: None,
            caller: reader,
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    assert!(
        p_reader.moments[0]
            .devices
            .iter()
            .all(|d| d.device != DeviceId(1))
    );

    // 4b. Fable: Reader C1 on retired device 1 returns NotFound for device_id=1 and omits
    //     device 1 from place=1/1.
    let c1_reader_dev = store
        .placement_spans(&PlacementsQuery {
            target: PlacementsTarget::Device(DeviceId(1)),
            from: Some(place_at),
            to: Some(removed_at + 60_000),
            now: removed_at + 60_000,
            caller: PlacementCaller::Reader {
                visible_active_devices: [DeviceId(2)].into_iter().collect(),
            },
        })
        .await;
    assert!(matches!(
        c1_reader_dev,
        Err(LocationStoreError::NotFound(_))
    ));
    let c1_reader_place = store
        .placement_spans(&PlacementsQuery {
            target: PlacementsTarget::Place(PlaceFilter::Room(SiteId(s1.id), RoomId(r1.id))),
            from: Some(place_at),
            to: Some(removed_at + 60_000),
            now: removed_at + 60_000,
            caller: PlacementCaller::Reader {
                visible_active_devices: [DeviceId(2)].into_iter().collect(),
            },
        })
        .await
        .unwrap();
    assert!(
        c1_reader_place
            .spans
            .iter()
            .all(|s| s.device_id != DeviceId(1))
    );

    // 5. place_many targeting removed device 1 returns NotFound and writes zero placement
    //    or audit rows.
    let snap_before = store.locations_snapshot().await.unwrap();
    let audit_before = store.location_audit(50).await.unwrap();
    type PlacementShortRow = (i64, i64, i64, Option<i64>, i64, Option<i64>);
    let pl_rows_before: Vec<PlacementShortRow> = owner_sql
        .query(
            "SELECT id, device_id, site_id, room_id,
                    (extract(epoch FROM from_at) * 1000)::bigint,
                    (extract(epoch FROM to_at) * 1000)::bigint
             FROM app.device_placements ORDER BY id",
            &[],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4), r.get(5)))
        .collect();
    let err_ret = store
        .place_many(
            &owner,
            snap_before.revision,
            &[
                PlaceEntry {
                    device_id: DeviceId(2),
                    site_id: None,
                    room_id: None,
                },
                PlaceEntry {
                    device_id: DeviceId(1),
                    site_id: Some(SiteId(s1.id)),
                    room_id: Some(RoomId(r1.id)),
                },
            ],
        )
        .await;
    assert!(matches!(err_ret, Err(LocationStoreError::NotFound(_))));
    assert_eq!(store.locations_snapshot().await.unwrap(), snap_before);
    assert_eq!(store.location_audit(50).await.unwrap(), audit_before);
    let pl_rows_after: Vec<PlacementShortRow> = owner_sql
        .query(
            "SELECT id, device_id, site_id, room_id,
                    (extract(epoch FROM from_at) * 1000)::bigint,
                    (extract(epoch FROM to_at) * 1000)::bigint
             FROM app.device_placements ORDER BY id",
            &[],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4), r.get(5)))
        .collect();
    assert_eq!(pl_rows_before, pl_rows_after);

    drop(app);
    drop(owner_sql);
    drop(store);
    db.drop_db().await;
}

#[tokio::test]
async fn place_telemetry_store_pagination_over_64_devices() {
    let Some(db) = TestDb::create("m0008_page65").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let (store, _) = db.connect_store().await;
    let owner = db.connect_owner().await;

    owner
        .batch_execute(
            "BEGIN;
             SET LOCAL ROLE penatia_telemetry;
             SELECT telemetry.ensure_partition(DATE '2026-12-28');
             RESET ROLE;
             SET LOCAL ROLE penatia_app;
             INSERT INTO app.plugins (id, version, sha256, manifest)
             VALUES ('p1', '0.1.0', repeat('a', 64), '{}');
             INSERT INTO app.sites (id, name) OVERRIDING SYSTEM VALUE VALUES (1, 'Home');
             INSERT INTO app.rooms (id, site_id, name) OVERRIDING SYSTEM VALUE VALUES (1, 1, 'Lab');
             UPDATE app.placement_history_start
             SET known_since = timestamptz '2026-12-26T00:00:00Z',
                 cutover_at = timestamptz '2026-12-26T00:00:00Z',
                 known_since_source = 'migration_record'
             WHERE id = true;
             INSERT INTO app.devices (id, plugin_id, key, name, lifecycle, created_at, site_id, room_id)
             OVERRIDING SYSTEM VALUE
             SELECT g, 'p1', 'd' || g, 'Dev ' || g, 'ready', timestamptz '2026-12-20T00:00:00Z', 1, 1
             FROM generate_series(1, 65) AS g;
             INSERT INTO app.endpoints (device_id, number, label)
             SELECT g, 1, 'Main' FROM generate_series(1, 65) AS g;
             INSERT INTO app.capabilities
                 (id, device_id, endpoint, extension, value_type, readable, unit, fidelity)
             OVERRIDING SYSTEM VALUE
             SELECT g * 10 + 1, g, 1, 'x.host.cpu-percent', 'float', true, '%', 'reported'
             FROM generate_series(1, 65) AS g;
             INSERT INTO app.device_placements
                 (device_id, site_id, room_id, from_at, to_at, from_revision, to_revision, provenance)
             SELECT g, 1, 1, timestamptz '2026-12-27T00:00:00Z', NULL, g, NULL, 'live'
             FROM generate_series(1, 65) AS g;
             RESET ROLE;
             SET LOCAL ROLE penatia_telemetry;
             INSERT INTO telemetry.telemetry (ts, device_id, metric_id, value)
             SELECT timestamptz '2026-12-28T01:00:00Z', g, g * 10 + 1, g::double precision
             FROM generate_series(1, 65) AS g;
             RESET ROLE;
             COMMIT;",
        )
        .await
        .unwrap();

    let t_at: UnixMillis = 1_798_419_600_000; // 2026-12-28T01:00:00Z
    let cpu = CapabilityId::extension("x.host.cpu-percent").unwrap();

    // Bucket mode page 1 -> devices 1..=64, next_after_device = Some(64); page 2 -> device 65, None.
    let b1 = store
        .place_buckets(&PlaceBucketsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(1)),
            capabilities: vec![cpu.clone()],
            ratios: vec![],
            from: t_at - HOUR_MS,
            to: t_at + HOUR_MS,
            buckets: 2,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    assert_eq!(b1.devices.len(), 64);
    assert_eq!(b1.devices.first().unwrap().device, DeviceId(1));
    assert_eq!(b1.devices.last().unwrap().device, DeviceId(64));
    assert_eq!(b1.next_after_device, Some(DeviceId(64)));

    let b2 = store
        .place_buckets(&PlaceBucketsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(1)),
            capabilities: vec![cpu.clone()],
            ratios: vec![],
            from: t_at - HOUR_MS,
            to: t_at + HOUR_MS,
            buckets: 2,
            after_device: b1.next_after_device,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    assert_eq!(b2.devices.len(), 1);
    assert_eq!(b2.devices[0].device, DeviceId(65));
    assert_eq!(b2.next_after_device, None);
    assert!((b2.devices[0].series[0].points[0].avg - 65.0).abs() < 1e-9);

    // Point mode page 1 -> devices 1..=64, next_after_device = Some(64); page 2 -> device 65, None.
    let p1 = store
        .place_points(&PlacePointsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(1)),
            capabilities: vec![cpu.clone()],
            ratios: vec![],
            at: vec![t_at],
            max_age_ms: 900_000,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    assert_eq!(p1.moments[0].devices.len(), 64);
    assert_eq!(p1.moments[0].devices.first().unwrap().device, DeviceId(1));
    assert_eq!(p1.moments[0].devices.last().unwrap().device, DeviceId(64));
    assert_eq!(p1.next_after_device, Some(DeviceId(64)));

    let p2 = store
        .place_points(&PlacePointsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(1)),
            capabilities: vec![cpu],
            ratios: vec![],
            at: vec![t_at],
            max_age_ms: 900_000,
            after_device: p1.next_after_device,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    assert_eq!(p2.moments[0].devices.len(), 1);
    assert_eq!(p2.moments[0].devices[0].device, DeviceId(65));
    assert_eq!(p2.next_after_device, None);
    assert_eq!(p2.moments[0].devices[0].readings[0].value, Some(65.0));

    drop(owner);
    drop(store);
    db.drop_db().await;
}

#[tokio::test]
async fn unreadable_capabilities_omitted_in_buckets_and_all_point_states() {
    let Some(db) = TestDb::create("m0008_unread").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let (store, _) = db.connect_store().await;
    let owner = db.connect_owner().await;

    owner
        .batch_execute(
            "BEGIN;
             SET LOCAL ROLE penatia_telemetry;
             SELECT telemetry.ensure_partition(DATE '2026-12-28');
             RESET ROLE;
             SET LOCAL ROLE penatia_app;
             INSERT INTO app.plugins (id, version, sha256, manifest)
             VALUES ('p1', '0.1.0', repeat('a', 64), '{}');
             INSERT INTO app.sites (id, name) OVERRIDING SYSTEM VALUE VALUES (1, 'Home');
             INSERT INTO app.rooms (id, site_id, name) OVERRIDING SYSTEM VALUE VALUES (1, 1, 'Lab');
             UPDATE app.placement_history_start
             SET known_since = timestamptz '2026-12-26T00:00:00Z',
                 cutover_at = timestamptz '2026-12-26T00:00:00Z',
                 known_since_source = 'migration_record'
             WHERE id = true;
             INSERT INTO app.devices (id, plugin_id, key, name, lifecycle, created_at, site_id, room_id)
             OVERRIDING SYSTEM VALUE VALUES
                 (1, 'p1', 'd1', 'Dev 1', 'ready', timestamptz '2026-12-20T00:00:00Z', 1, 1);
             INSERT INTO app.endpoints (device_id, number, label) VALUES (1, 1, 'Main');
             -- cpu: readable=true & granted (has sample -> Ok);
             -- load: readable=true & granted (no samples -> Missing);
             -- mem: readable=true but NOT in allowed_active_caps (-> omitted);
             -- secret: readable=false in DB (-> omitted);
             -- undeclared cap `x.host.not-present` (-> Unsupported when inside).
             INSERT INTO app.capabilities
                 (id, device_id, endpoint, extension, value_type, readable, unit, fidelity)
             OVERRIDING SYSTEM VALUE VALUES
                 (11, 1, 1, 'x.host.cpu-percent', 'float', true, '%', 'reported'),
                 (12, 1, 1, 'x.host.mem-percent', 'float', true, '%', 'reported'),
                 (13, 1, 1, 'x.host.secret', 'float', false, '%', 'reported'),
                 (14, 1, 1, 'x.host.load-1m', 'float', true, NULL, 'reported');
             INSERT INTO app.device_placements
                 (device_id, site_id, room_id, from_at, to_at, from_revision, to_revision, provenance)
             VALUES
                 (1, 1, 1, timestamptz '2026-12-28T00:00:00Z', NULL, 1, NULL, 'live');
             RESET ROLE;
             SET LOCAL ROLE penatia_telemetry;
             INSERT INTO telemetry.telemetry (ts, device_id, metric_id, value) VALUES
                 (timestamptz '2026-12-28T01:00:00Z', 1, 11, 10.0),
                 (timestamptz '2026-12-28T01:00:00Z', 1, 12, 20.0),
                 (timestamptz '2026-12-28T01:00:00Z', 1, 13, 30.0);
             RESET ROLE;
             COMMIT;",
        )
        .await
        .unwrap();

    let cpu = CapabilityId::extension("x.host.cpu-percent").unwrap();
    let load = CapabilityId::extension("x.host.load-1m").unwrap();
    let undeclared = CapabilityId::extension("x.host.not-present").unwrap();
    let mem = CapabilityId::extension("x.host.mem-percent").unwrap();
    let secret = CapabilityId::extension("x.host.secret").unwrap();
    let ratio_mem_cpu = RatioSpec {
        numerator: mem.clone(),
        denominator: cpu.clone(),
    };
    let ratio_sec_cpu = RatioSpec {
        numerator: secret.clone(),
        denominator: cpu.clone(),
    };

    let mut allowed = std::collections::BTreeMap::new();
    allowed.insert(
        DeviceId(1),
        [
            (1u16, "x.host.cpu-percent".to_owned()),
            (1u16, "x.host.load-1m".to_owned()),
        ]
        .into_iter()
        .collect::<BTreeSet<_>>(),
    );

    let t_unk: UnixMillis = 1_798_200_000_000; // 2026-12-25T12:00:00Z (before known_since -> Unknown)
    let t_out: UnixMillis = 1_798_330_000_000; // 2026-12-27T00:06:40Z (unassigned -> Outside)
    let t_in: UnixMillis = 1_798_419_600_000; // 2026-12-28T01:00:00Z (inside Lab)

    // Bucket mode: ONLY cpu appears; load (no samples), undeclared, mem (not in
    // allowed_active_caps), secret (readable=false), and both ratios are completely omitted.
    let b = store
        .place_buckets(&PlaceBucketsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(1)),
            capabilities: vec![
                cpu.clone(),
                load.clone(),
                undeclared.clone(),
                mem.clone(),
                secret.clone(),
            ],
            ratios: vec![ratio_mem_cpu.clone(), ratio_sec_cpu.clone()],
            from: t_in - HOUR_MS,
            to: t_in + HOUR_MS,
            buckets: 2,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: Some(allowed.clone()),
        })
        .await
        .unwrap();
    assert_eq!(b.devices.len(), 1);
    assert_eq!(b.devices[0].series.len(), 1);
    assert_eq!(b.devices[0].series[0].capability, "x.host.cpu-percent");

    // Point mode across ALL FIVE reading states (Unknown, Outside, Ok, Missing, Unsupported):
    // mem, secret, and both ratios have NO ENTRY AT ALL in readings!
    let p = store
        .place_points(&PlacePointsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(1)),
            capabilities: vec![cpu, load, undeclared, mem, secret],
            ratios: vec![ratio_mem_cpu, ratio_sec_cpu],
            at: vec![t_unk, t_out, t_in],
            max_age_ms: 900_000,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: Some(allowed),
        })
        .await
        .unwrap();
    // By name, in request order: the ungranted memory metric, the unreadable secret and both
    // ratios must be absent, not merely outnumbered.
    let names = |m: &penatia_store::PointMoment| -> Vec<String> {
        m.devices[0]
            .readings
            .iter()
            .map(|r| r.capability.clone())
            .collect()
    };
    let allowed_names = ["x.host.cpu-percent", "x.host.load-1m", "x.host.not-present"];
    assert_eq!(p.moments[0].devices[0].inside, None);
    assert_eq!(names(&p.moments[0]), allowed_names);
    assert!(
        p.moments[0].devices[0]
            .readings
            .iter()
            .all(|r| r.reason == PointReadingReason::Unknown)
    );

    assert_eq!(p.moments[1].devices[0].inside, Some(false));
    assert_eq!(names(&p.moments[1]), allowed_names);
    assert!(
        p.moments[1].devices[0]
            .readings
            .iter()
            .all(|r| r.reason == PointReadingReason::Outside)
    );

    assert_eq!(p.moments[2].devices[0].inside, Some(true));
    assert_eq!(names(&p.moments[2]), allowed_names);
    assert_eq!(
        p.moments[2].devices[0].readings[0].capability,
        "x.host.cpu-percent"
    );
    assert_eq!(
        p.moments[2].devices[0].readings[0].reason,
        PointReadingReason::Ok
    );
    assert_eq!(p.moments[2].devices[0].readings[0].value, Some(10.0));
    assert_eq!(
        p.moments[2].devices[0].readings[1].capability,
        "x.host.load-1m"
    );
    assert_eq!(
        p.moments[2].devices[0].readings[1].reason,
        PointReadingReason::Missing
    );
    assert_eq!(p.moments[2].devices[0].readings[1].endpoint, Some(1));
    assert_eq!(
        p.moments[2].devices[0].readings[2].capability,
        "x.host.not-present"
    );
    assert_eq!(
        p.moments[2].devices[0].readings[2].reason,
        PointReadingReason::Unsupported
    );
    assert_eq!(p.moments[2].devices[0].readings[2].endpoint, None);

    drop(owner);
    drop(store);
    db.drop_db().await;
}

#[tokio::test]
async fn astra_migration_direct_retire_microseconds_and_late_save() {
    // 1. Astra #2: Direct psql path preserves earlier retirement audit time, ends C1 there,
    //    and excludes post-removal telemetry samples!
    let Some(db1) = TestDb::create("astra_direct_ret").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    apply_migrations_through_0006(&db1, false, None).await;
    let owner1 = db1.connect_owner().await;
    owner1
        .batch_execute(PRE0008_MISMATCH_REMOVED_WITH_RETIRED_SQL)
        .await
        .unwrap();
    // Seed a capability and a post-removal sample at 06:15Z (15 min AFTER 06:00Z retirement).
    owner1
        .batch_execute(
            "BEGIN;
             SET LOCAL ROLE penatia_app;
             INSERT INTO app.endpoints (device_id, number, label) VALUES (5, 1, 'Host');
             INSERT INTO app.capabilities (id, device_id, endpoint, extension, value_type, readable, unit, fidelity)
             OVERRIDING SYSTEM VALUE VALUES (51, 5, 1, 'x.host.cpu-percent', 'float', true, '%', 'reported');
             RESET ROLE;
             SET LOCAL ROLE penatia_telemetry;
             SELECT telemetry.ensure_partition(DATE '2026-12-26');
             INSERT INTO telemetry.telemetry (ts, device_id, metric_id, value)
             VALUES (timestamptz '2026-12-26T06:15:00Z', 5, 51, 88.0);
             RESET ROLE;
             COMMIT;",
        )
        .await
        .unwrap();
    owner1
        .batch_execute(migration_sql("0008_placement_history.sql"))
        .await
        .unwrap();
    // Mark all migrations applied in public.penatia_migrations AFTER the direct-psql 0008 apply
    // so Store::connect can open a Store pool against this direct-migrated database.
    owner1
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS public.penatia_migrations (
                 name text PRIMARY KEY,
                 applied_at timestamptz NOT NULL DEFAULT now())",
        )
        .await
        .unwrap();
    for (name, _) in MIGRATIONS {
        owner1
            .execute(
                "INSERT INTO public.penatia_migrations (name) VALUES ($1) ON CONFLICT DO NOTHING",
                &[&name],
            )
            .await
            .unwrap();
    }
    let (store1, _) = db1.connect_store().await;
    assert!(
        store1
            .check_placement_consistency()
            .await
            .unwrap()
            .is_empty()
    );
    let app1 = db1.connect_app().await;
    let expected_retired_at: UnixMillis = 1_798_264_800_000; // 2026-12-26T06:00:00Z
    let (rem_ms, prov): (Option<i64>, String) = {
        let r = app1
            .query_one(
                "SELECT (extract(epoch FROM removed_at) * 1000)::bigint, provenance
                 FROM app.device_removals WHERE device_id = 5",
                &[],
            )
            .await
            .unwrap();
        (r.get(0), r.get(1))
    };
    assert_eq!(
        prov, "audit",
        "direct psql must preserve retirement audit row"
    );
    assert_eq!(rem_ms, Some(expected_retired_at));

    let c1_direct = store1
        .placement_spans(&PlacementsQuery {
            target: PlacementsTarget::Device(DeviceId(5)),
            from: Some(1_798_200_000_000),
            to: Some(expected_retired_at + HOUR_MS),
            now: expected_retired_at + HOUR_MS,
            caller: admin_all(),
        })
        .await
        .unwrap();
    assert_eq!(c1_direct.spans.len(), 1);
    assert!(c1_direct.spans[0].retired);
    assert_eq!(c1_direct.spans[0].kind, PlacementSpanKind::Unknown);
    assert_eq!(c1_direct.spans[0].to, Some(expected_retired_at));

    // Post-removal sample at 06:15Z must NOT be admitted anywhere.
    let post_ts = expected_retired_at + 15 * MIN_MS;
    let cpu = CapabilityId::extension("x.host.cpu-percent").unwrap();
    let b_post = store1
        .place_buckets(&PlaceBucketsQuery {
            place: PlaceFilter::Unassigned,
            capabilities: vec![cpu],
            ratios: vec![],
            from: expected_retired_at,
            to: expected_retired_at + HOUR_MS,
            buckets: 1,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    assert!(
        b_post.devices.iter().all(|d| d.device != DeviceId(5)),
        "retired device must not appear after removal at {post_ts}"
    );
    drop(app1);
    drop(owner1);
    drop(store1);
    db1.drop_db().await;

    // 2. Astra #4: Fractional microsecond applied_at on 0005_locations.sql is preserved
    //    with exact SQL equality in app.placement_history_start.known_since!
    let Some(db2) = TestDb::create("astra_micro_ks").await else {
        return;
    };
    apply_migrations_through_0006(&db2, true, Some("2026-12-26T03:00:00.123456Z")).await;
    let (store2, applied2) = db2.connect_store().await;
    assert_eq!(applied2, migrations_after("0006_agent_updates.sql"));
    let owner2 = db2.connect_owner().await;
    let exact_eq: bool = owner2
        .query_one(
            "SELECT (SELECT known_since FROM app.placement_history_start WHERE id = true)
                  = (SELECT applied_at FROM public.penatia_migrations WHERE name = '0005_locations.sql')",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(
        exact_eq,
        "known_since must equal public.penatia_migrations.applied_at with full microsecond precision"
    );

    // 3. Astra #5: Late first declaration (save_device for brand-new device ID 6 AFTER
    //    Store::retire already retired the pairing) atomically records app.device_removals
    //    without altering existing retired device 5's removal row, and keeps consistency clean!
    seed_plugin(&store2, "late-plug").await;
    store2
        .save_device(&sample_device(
            5,
            "late-plug",
            "Early Dev 5",
            Lifecycle::Ready,
        ))
        .await
        .unwrap();
    let p_late = Pairing {
        enrollment: "e".repeat(32),
        instance: "late-plug".into(),
        name: "Late Plugin".into(),
        credential: Some("f".repeat(64)),
        delivery: None,
        release: None,
    };
    store2.approve(&p_late).await.unwrap();
    store2
        .retire(&p_late, &"9".repeat(64), &Principal::User(1))
        .await
        .unwrap();
    let app2 = db2.connect_app().await;
    let d5_rem_before: (Option<i64>, String) = {
        let r = app2
            .query_one(
                "SELECT (extract(epoch FROM removed_at) * 1000)::bigint, provenance
                 FROM app.device_removals WHERE device_id = 5",
                &[],
            )
            .await
            .unwrap();
        (r.get(0), r.get(1))
    };
    assert_eq!(d5_rem_before.1, "recorded");
    assert!(d5_rem_before.0.is_some());

    // Now simulate a late first declaration of brand-new ID 6 AND a re-declaration of ID 5!
    tokio::time::sleep(Duration::from_millis(25)).await;
    store2
        .save_device(&sample_device(
            5,
            "late-plug",
            "Early Dev 5",
            Lifecycle::Ready,
        ))
        .await
        .unwrap();
    store2
        .save_device(&sample_device(
            6,
            "late-plug",
            "Late Dev 6",
            Lifecycle::Ready,
        ))
        .await
        .unwrap();

    // Consistency check MUST pass (no removed device missing device_removals)!
    assert!(
        store2
            .check_placement_consistency()
            .await
            .unwrap()
            .is_empty()
    );
    // Existing device 5's removal row was NOT overwritten.
    let d5_rem_after: (Option<i64>, String) = {
        let r = app2
            .query_one(
                "SELECT (extract(epoch FROM removed_at) * 1000)::bigint, provenance
                 FROM app.device_removals WHERE device_id = 5",
                &[],
            )
            .await
            .unwrap();
        (r.get(0), r.get(1))
    };
    assert_eq!(d5_rem_before, d5_rem_after);
    // New late device 6 got a recorded removal row atomically on INSERT.
    let d6_rem: (Option<i64>, String) = {
        let r = app2
            .query_one(
                "SELECT (extract(epoch FROM removed_at) * 1000)::bigint, provenance
                 FROM app.device_removals WHERE device_id = 6",
                &[],
            )
            .await
            .unwrap();
        (r.get(0), r.get(1))
    };
    assert_eq!(d6_rem.1, "recorded");
    assert!(d6_rem.0.is_some());

    drop(app2);
    drop(owner2);
    drop(store2);
    db2.drop_db().await;
}

#[tokio::test]
async fn astra_c1_window_validation_unassigned_occupancy_and_deleted_room() {
    // 1. Astra #6: One-sided inverted C1 windows fail with InvalidQuery; unassigned ever_occupied
    //    reflects proven lifetime unassigned spans independent of the requested window and never
    //    counts a legacy removed device whose entire past is unknown.
    let Some(db1) = TestDb::create("astra_c1_win").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    apply_migrations_through_0006(&db1, true, Some("2026-12-26T03:00:00Z")).await;
    let owner1 = db1.connect_owner().await;
    // Counterexample 2: ONLY a pre-0008 legacy removed device (site_id IS NULL, entire past unknown).
    owner1
        .batch_execute(
            "BEGIN;
             SET LOCAL ROLE penatia_app;
             INSERT INTO app.plugins (id, version, sha256, manifest)
             VALUES ('p1', '0.1.0', repeat('a', 64), '{}');
             INSERT INTO app.devices (id, plugin_id, key, name, lifecycle, created_at, site_id, room_id)
             OVERRIDING SYSTEM VALUE VALUES
                 (1, 'p1', 'd1', 'Legacy Removed', 'removed', timestamptz '2026-12-20T00:00:00Z', NULL, NULL);
             RESET ROLE;
             COMMIT;",
        )
        .await
        .unwrap();
    let (store1, _) = db1.connect_store().await;
    let cutover_ms: UnixMillis = owner1
        .query_one(
            "SELECT (extract(epoch FROM date_trunc('milliseconds', cutover_at)) * 1000)::bigint
             FROM app.placement_history_start WHERE id = true",
            &[],
        )
        .await
        .unwrap()
        .get(0);

    // One-sided future `from` -> InvalidQuery.
    let err_future_from = store1
        .placement_spans(&PlacementsQuery {
            target: PlacementsTarget::Device(DeviceId(1)),
            from: Some(cutover_ms + HOUR_MS),
            to: None,
            now: cutover_ms,
            caller: admin_all(),
        })
        .await;
    assert!(matches!(
        err_future_from,
        Err(LocationStoreError::InvalidQuery(_))
    ));

    // One-sided `to <= known_since` -> InvalidQuery.
    let err_early_to = store1
        .placement_spans(&PlacementsQuery {
            target: PlacementsTarget::Device(DeviceId(1)),
            from: None,
            to: Some(FIXTURE_KNOWN_SINCE),
            now: cutover_ms + HOUR_MS,
            caller: admin_all(),
        })
        .await;
    assert!(matches!(
        err_early_to,
        Err(LocationStoreError::InvalidQuery(_))
    ));

    // Legacy removed device has ONLY unknown history -> unassigned ever_occupied MUST be false!
    let c1_unass_legacy = store1
        .placement_spans(&PlacementsQuery {
            target: PlacementsTarget::Place(PlaceFilter::Unassigned),
            from: Some(FIXTURE_KNOWN_SINCE),
            to: Some(cutover_ms + HOUR_MS),
            now: cutover_ms + HOUR_MS,
            caller: admin_all(),
        })
        .await
        .unwrap();
    assert!(!c1_unass_legacy.place.unwrap().ever_occupied);

    // Counterexample 1: Add active device 2 created at known_since, placed at t_place = known_since + 1h.
    // Querying [t_place, t_place + 1h) returns 0 unassigned spans YET ever_occupied MUST be true!
    let t_place = FIXTURE_KNOWN_SINCE + HOUR_MS;
    owner1
        .batch_execute(
            "BEGIN;
             SET LOCAL ROLE penatia_app;
             INSERT INTO app.devices (id, plugin_id, key, name, lifecycle, created_at)
             OVERRIDING SYSTEM VALUE VALUES
                 (2, 'p1', 'd2', 'Active Dev 2', 'ready', timestamptz '2026-12-26T03:00:00Z');
             RESET ROLE;
             COMMIT;",
        )
        .await
        .unwrap();
    let owner = Principal::User(1);
    let s1 = store1
        .apply_location_change(
            &owner,
            0,
            &LocationChange::CreateSite {
                name: "Home".into(),
            },
        )
        .await
        .unwrap();
    let r1 = store1
        .apply_location_change(
            &owner,
            s1.revision,
            &LocationChange::CreateRoom {
                site_id: SiteId(s1.id),
                name: "Old Room".into(),
            },
        )
        .await
        .unwrap();
    let r2 = store1
        .apply_location_change(
            &owner,
            r1.revision,
            &LocationChange::CreateRoom {
                site_id: SiteId(s1.id),
                name: "New Room".into(),
            },
        )
        .await
        .unwrap();
    let m1 = store1
        .place_many_at(
            &owner,
            r2.revision,
            &[PlaceEntry {
                device_id: DeviceId(2),
                site_id: Some(SiteId(s1.id)),
                room_id: Some(RoomId(r1.id)),
            }],
            PlacementClock::Fixed(t_place),
        )
        .await
        .unwrap();
    let c1_unass_later = store1
        .placement_spans(&PlacementsQuery {
            target: PlacementsTarget::Place(PlaceFilter::Unassigned),
            from: Some(t_place),
            to: Some(t_place + HOUR_MS),
            now: t_place + HOUR_MS,
            caller: admin_all(),
        })
        .await
        .unwrap();
    assert!(c1_unass_later.spans.is_empty());
    assert!(
        c1_unass_later.place.unwrap().ever_occupied,
        "unassigned ever_occupied must reflect earlier lifetime unassigned span outside window"
    );

    // 2. Astra #10: Delete a previously occupied room after moving device 2 out ->
    //    device 2 keeps its historical closed interval in Old Room intact!
    let t_move2 = t_place + 30 * MIN_MS;
    let m2 = store1
        .place_many_at(
            &owner,
            m1.revision,
            &[PlaceEntry {
                device_id: DeviceId(2),
                site_id: Some(SiteId(s1.id)),
                room_id: Some(RoomId(r2.id)),
            }],
            PlacementClock::Fixed(t_move2),
        )
        .await
        .unwrap();
    store1
        .apply_location_change(
            &owner,
            m2.revision,
            &LocationChange::DeleteRoom {
                room_id: RoomId(r1.id),
            },
        )
        .await
        .unwrap();
    assert!(
        store1
            .check_placement_consistency()
            .await
            .unwrap()
            .is_empty()
    );
    let c1_d2 = store1
        .placement_spans(&PlacementsQuery {
            target: PlacementsTarget::Device(DeviceId(2)),
            from: Some(FIXTURE_KNOWN_SINCE),
            to: Some(t_move2 + HOUR_MS),
            now: t_move2 + HOUR_MS,
            caller: admin_all(),
        })
        .await
        .unwrap();
    assert!(c1_d2.spans.iter().any(|s| {
        s.kind == PlacementSpanKind::Placed
            && s.site_id == Some(SiteId(s1.id))
            && s.room_id == Some(RoomId(r1.id))
            && s.from == t_place
            && s.to == Some(t_move2)
    }));

    drop(owner1);
    drop(store1);
    db1.drop_db().await;
}

#[tokio::test]
async fn astra_point_ratio_invalid_pair_unassigned_c3_extrema_and_bulk_rollback() {
    let Some(db) = TestDb::create("astra_ratio_rb").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let (store, _) = db.connect_store().await;
    let owner_sql = db.connect_owner().await;

    owner_sql
        .batch_execute(
            "BEGIN;
             SET LOCAL ROLE penatia_telemetry;
             SELECT telemetry.ensure_partition(DATE '2026-12-27');
             SELECT telemetry.ensure_partition(DATE '2026-12-28');
             RESET ROLE;
             SET LOCAL ROLE penatia_app;
             INSERT INTO app.plugins (id, version, sha256, manifest)
             VALUES ('p1', '0.1.0', repeat('a', 64), '{}');
             INSERT INTO app.sites (id, name) OVERRIDING SYSTEM VALUE VALUES (1, 'Home');
             INSERT INTO app.rooms (id, site_id, name) OVERRIDING SYSTEM VALUE VALUES (1, 1, 'Lab');
             UPDATE app.placement_history_start
             SET known_since = timestamptz '2026-12-26T00:00:00Z',
                 cutover_at = timestamptz '2026-12-26T00:00:00Z',
                 known_since_source = 'migration_record'
             WHERE id = true;
             INSERT INTO app.devices (id, plugin_id, key, name, lifecycle, created_at, site_id, room_id)
             OVERRIDING SYSTEM VALUE VALUES
                 (1, 'p1', 'd1', 'Dev 1', 'ready', timestamptz '2026-12-20T00:00:00Z', 1, 1),
                 (2, 'p1', 'd2', 'Unassigned Dev 2', 'ready', timestamptz '2026-12-20T00:00:00Z', NULL, NULL);
             INSERT INTO app.endpoints (device_id, number, label) VALUES (1, 1, 'Main'), (2, 1, 'Main');
             INSERT INTO app.capabilities
                 (id, device_id, endpoint, extension, value_type, readable, unit, fidelity)
             OVERRIDING SYSTEM VALUE VALUES
                 (101, 1, 1, 'x.host.disk-used', 'int', true, 'B', 'reported'),
                 (102, 1, 1, 'x.host.disk-total', 'int', true, 'B', 'reported'),
                 (201, 2, 1, 'x.host.cpu-percent', 'float', true, '%', 'reported');
             INSERT INTO app.device_placements
                 (device_id, site_id, room_id, from_at, to_at, from_revision, to_revision, provenance)
             VALUES (1, 1, 1, timestamptz '2026-12-27T00:00:00Z', NULL, 1, NULL, 'live');
             UPDATE app.location_revision SET revision = 1 WHERE singleton = 1;
             RESET ROLE;
             SET LOCAL ROLE penatia_telemetry;
             -- Device 1 disk ratio:
             --   12-28 00:30Z: valid pair 45 / 100 = 0.45
             --   12-28 00:40Z: INVALID zero denominator (50 / 0)
             --   12-28 00:50Z: INVALID orphan numerator (60, no denominator)
             -- Device 2 CPU (unassigned):
             --   12-27 12:00Z = 12.0 (before narrow C3 window)
             --   12-28 00:30Z = 22.0 (inside narrow C3 window & point query)
             --   12-28 02:00Z = 32.0 (after narrow C3 window)
             INSERT INTO telemetry.telemetry (ts, device_id, metric_id, value) VALUES
                 (timestamptz '2026-12-28T00:30:00Z', 1, 101, 45.0),
                 (timestamptz '2026-12-28T00:30:00Z', 1, 102, 100.0),
                 (timestamptz '2026-12-28T00:40:00Z', 1, 101, 50.0),
                 (timestamptz '2026-12-28T00:40:00Z', 1, 102, 0.0),
                 (timestamptz '2026-12-28T00:50:00Z', 1, 101, 60.0),
                 (timestamptz '2026-12-27T12:00:00Z', 2, 201, 12.0),
                 (timestamptz '2026-12-28T00:30:00Z', 2, 201, 22.0),
                 (timestamptz '2026-12-28T02:00:00Z', 2, 201, 32.0);
             RESET ROLE;
             COMMIT;",
        )
        .await
        .unwrap();

    let t_0030: UnixMillis = 1_798_417_800_000; // 2026-12-28T00:30:00Z
    let t_0055: UnixMillis = t_0030 + 25 * MIN_MS; // 2026-12-28T00:55:00Z
    let t_first: UnixMillis = 1_798_372_800_000; // 2026-12-27T12:00:00Z
    let t_last: UnixMillis = 1_798_423_200_000; // 2026-12-28T02:00:00Z

    // 1. Astra #9: Point-mode ratio skips later zero-den and orphan-num pairs and returns
    //    the earlier valid pair (0.45 at 00:30Z, age = 25 min, endpoint = 1)!
    let disk_ratio = RatioSpec {
        numerator: CapabilityId::extension("x.host.disk-used").unwrap(),
        denominator: CapabilityId::extension("x.host.disk-total").unwrap(),
    };
    let p_ratio = store
        .place_points(&PlacePointsQuery {
            place: PlaceFilter::Room(SiteId(1), RoomId(1)),
            capabilities: vec![],
            ratios: vec![disk_ratio],
            at: vec![t_0055],
            max_age_ms: 900_000,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    let r1 = &p_ratio.moments[0].devices[0].readings[0];
    assert_eq!(r1.kind, TelemetrySeriesKind::Ratio);
    assert_eq!(r1.endpoint, Some(1));
    assert_eq!(r1.reason, PointReadingReason::Ok);
    assert!((r1.value.unwrap() - 0.45).abs() < 1e-9);
    assert_eq!(r1.sample_at, Some(t_0030));
    assert_eq!(r1.age_ms, Some(25 * MIN_MS));
    assert!(!r1.fresh);

    // 2. Astra #9: Positive unassigned point-mode query returns inside: true, value = 22.0.
    let cpu = CapabilityId::extension("x.host.cpu-percent").unwrap();
    let p_unass = store
        .place_points(&PlacePointsQuery {
            place: PlaceFilter::Unassigned,
            capabilities: vec![cpu],
            ratios: vec![],
            at: vec![t_0030 + 5 * MIN_MS],
            max_age_ms: 900_000,
            after_device: None,
            caller: admin_all(),
            allowed_active_caps: None,
        })
        .await
        .unwrap();
    let d2_p = p_unass.moments[0]
        .devices
        .iter()
        .find(|d| d.device == DeviceId(2))
        .expect("unassigned device 2 present");
    assert_eq!(d2_p.inside, Some(true));
    assert_eq!(d2_p.readings[0].reason, PointReadingReason::Ok);
    assert_eq!(d2_p.readings[0].value, Some(22.0));
    assert_eq!(d2_p.readings[0].sample_at, Some(t_0030));
    assert_eq!(d2_p.readings[0].age_ms, Some(5 * MIN_MS));
    assert!(d2_p.readings[0].fresh);

    // 3. Astra #9: C3 lifetime first_at/last_at outside narrower count window [00:00Z, 01:00Z).
    let stats = store
        .device_measurement_stats(
            DeviceId(2),
            &[SeriesId(201)],
            t_0030 - 30 * MIN_MS,
            t_0030 + 30 * MIN_MS,
        )
        .await
        .unwrap();
    assert_eq!(stats.len(), 1);
    assert_eq!(stats[0].samples, 1);
    assert_eq!(stats[0].first_at, Some(t_first));
    assert_eq!(stats[0].last_at, Some(t_last));

    // 4. Astra #10: Real mid-batch DB failure AFTER the 1st device write rolls back the entire
    //    place_many transaction atomically (revision, placements, intervals, and audit unchanged)!
    owner_sql
        .batch_execute(
            "CREATE OR REPLACE FUNCTION app._test_fail_dev2() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 IF NEW.id = 2 THEN
                     RAISE EXCEPTION 'injected mid-batch failure on device 2';
                 END IF;
                 RETURN NEW;
             END;
             $$;
             CREATE TRIGGER _test_trg_fail_dev2
             BEFORE UPDATE ON app.devices
             FOR EACH ROW EXECUTE FUNCTION app._test_fail_dev2();",
        )
        .await
        .unwrap();

    let snap_before = store.locations_snapshot().await.unwrap();
    let audit_before = store.location_audit(50).await.unwrap();
    type PlacementFullRow = (
        i64,
        i64,
        i64,
        Option<i64>,
        i64,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        String,
    );
    let pl_rows_before: Vec<PlacementFullRow> = owner_sql
        .query(
            "SELECT id, device_id, site_id, room_id,
                        (extract(epoch FROM from_at) * 1000)::bigint,
                        (extract(epoch FROM to_at) * 1000)::bigint,
                        from_revision, to_revision, provenance
                 FROM app.device_placements ORDER BY id",
            &[],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|r| {
            (
                r.get(0),
                r.get(1),
                r.get(2),
                r.get(3),
                r.get(4),
                r.get(5),
                r.get(6),
                r.get(7),
                r.get(8),
            )
        })
        .collect();

    let err_rb = store
        .place_many(
            &Principal::User(1),
            snap_before.revision,
            &[
                PlaceEntry {
                    device_id: DeviceId(1),
                    site_id: None,
                    room_id: None,
                },
                PlaceEntry {
                    device_id: DeviceId(2),
                    site_id: Some(SiteId(1)),
                    room_id: Some(RoomId(1)),
                },
            ],
        )
        .await;
    assert!(matches!(err_rb, Err(LocationStoreError::Unavailable(_))));
    assert_eq!(store.locations_snapshot().await.unwrap(), snap_before);
    assert_eq!(store.location_audit(50).await.unwrap(), audit_before);
    let pl_rows_after: Vec<PlacementFullRow> = owner_sql
        .query(
            "SELECT id, device_id, site_id, room_id,
                        (extract(epoch FROM from_at) * 1000)::bigint,
                        (extract(epoch FROM to_at) * 1000)::bigint,
                        from_revision, to_revision, provenance
                 FROM app.device_placements ORDER BY id",
            &[],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|r| {
            (
                r.get(0),
                r.get(1),
                r.get(2),
                r.get(3),
                r.get(4),
                r.get(5),
                r.get(6),
                r.get(7),
                r.get(8),
            )
        })
        .collect();
    assert_eq!(
        pl_rows_before, pl_rows_after,
        "mid-batch rollback must leave every app.device_placements row identical"
    );
    assert!(
        store
            .check_placement_consistency()
            .await
            .unwrap()
            .is_empty()
    );

    drop(owner_sql);
    drop(store);
    db.drop_db().await;
}
